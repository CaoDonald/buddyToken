//! 账号凭证发现、解密与切换。
//!
//! 与 workbuddy-api.js 等价：AUTH 目录 + switch-backups 一起扫描，按 (uid, app)
//! 去重取 mtime 最新；同时兼容明文与 `$wbEncrypted` AES-256-GCM 信封。
//! 凭证只在内存使用，绝不写入产物。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const AUTH_SUBDIR: &str = "CodeBuddyExtension/Data/Public/auth";

pub fn auth_dir(root: &Path) -> PathBuf {
    root.join(AUTH_SUBDIR)
}

fn backup_dir(root: &Path) -> PathBuf {
    root.join("switch-backups")
}

pub fn app_auth_files() -> [(&'static str, &'static str); 2] {
    [
        ("workbuddy-desktop", "workbuddy-desktop.info"),
        ("codebuddy-cli", "Tencent-Cloud.coding-copilot.info"),
    ]
}

pub fn app_from_snapshot(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("workbuddy-desktop") {
        "workbuddy-desktop"
    } else if lower.starts_with("tencent-cloud.coding-copilot")
        || lower.starts_with("codebuddy-cli-")
        || lower.starts_with("codebuddy-cli.")
    {
        "codebuddy-cli"
    } else {
        ""
    }
}

fn load_field_keys(root: &Path) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    let file = root.join("wb-field-key.json");
    let Ok(text) = fs::read_to_string(file) else {
        return out;
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    for secret in cfg
        .get("secrets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(secret) = secret.as_str() else {
            continue;
        };
        let key = Sha256::digest(secret.as_bytes()).to_vec();
        let id = hex(&Sha256::digest(&key))[..16].to_string();
        out.insert(id, key);
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

fn add_len_prefixed(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(&(value.len() as u32).to_be_bytes());
    buf.extend_from_slice(value.as_bytes());
}

/// 兼容明文字符串与 5.6.2+ 的加密信封；失败返回 None。
pub fn open_field(value: Option<&Value>, keys: &HashMap<String, Vec<u8>>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let obj = value.as_object()?;
    if obj.get("$wbEncrypted").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let envelope = obj.get("envelope")?.as_str()?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(envelope)
        .ok()?;
    let env: Value = serde_json::from_slice(&decoded).ok()?;
    if env.get("suite").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let key_id = env.get("keyId")?.as_str()?;
    let key = keys.get(key_id)?;
    let b64 = |v: Option<&Value>| -> Option<Vec<u8>> {
        base64::engine::general_purpose::STANDARD
            .decode(v?.as_str()?)
            .ok()
    };
    let nonce = b64(env.get("nonce"))?;
    let tag = b64(env.get("authTag"))?;
    let mut ct = b64(env.get("ciphertext")).unwrap_or_default();
    if nonce.len() != 12 || tag.len() != 16 {
        return None;
    }
    ct.extend_from_slice(&tag); // aes-gcm 期望 tag 附在密文末尾

    let mut aad = Vec::new();
    aad.extend_from_slice(b"WB-AAD\0");
    aad.push(1);
    add_len_prefixed(&mut aad, "WBEV1");
    add_len_prefixed(&mut aad, "sym-v1");
    aad.extend_from_slice(&1u32.to_be_bytes());
    add_len_prefixed(&mut aad, key_id);
    aad.extend_from_slice(&[2, 0, 0]);

    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ct,
                aad: &aad,
            },
        )
        .ok()?;
    String::from_utf8(plain).ok()
}

struct Snapshot {
    file: String,
    full: PathBuf,
    mtime: u128,
}

fn list_snapshots(root: &Path) -> Vec<Snapshot> {
    let mut out = Vec::new();
    for dir in [auth_dir(root), backup_dir(root)] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".info") {
                continue;
            }
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            out.push(Snapshot {
                file: name,
                full: entry.path(),
                mtime,
            });
        }
    }
    out
}

fn num(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[derive(Clone, Serialize)]
pub struct Account {
    pub uid: String,
    pub name: String,
    pub access_token: String,
    pub refresh_token: String,
    pub domain: String,
    pub expires_at: i64,
    pub mtime: u128,
}

/// 按 uid 去重取最新快照，返回凭证可用（有 token）的账号。
pub fn discover(root: &Path) -> Vec<Account> {
    let keys = load_field_keys(root);
    let mut by_key: HashMap<String, Account> = HashMap::new();
    for snap in list_snapshots(root) {
        let app = app_from_snapshot(&snap.file);
        if app.is_empty() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&snap.full) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let account = raw.get("account");
        let auth = raw.get("auth");
        let uid = account
            .and_then(|a| a.get("uid"))
            .or_else(|| raw.get("uid"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let token = open_field(
            auth.and_then(|a| a.get("accessToken"))
                .or_else(|| account.and_then(|a| a.get("accessToken")))
                .or_else(|| raw.get("accessToken")),
            &keys,
        )
        .unwrap_or_default();
        if uid.is_empty() || token.is_empty() {
            continue;
        }
        let key = format!("{}|{}", uid, app);
        if let Some(prev) = by_key.get(&key) {
            if prev.mtime >= snap.mtime {
                continue;
            }
        }
        let nickname =
            open_field(account.and_then(|a| a.get("nickname")), &keys).unwrap_or_default();
        let name = if nickname.trim().is_empty() {
            uid.chars().take(8).collect()
        } else {
            nickname
        };
        by_key.insert(
            key,
            Account {
                uid: uid.clone(),
                name,
                access_token: token,
                refresh_token: open_field(auth.and_then(|a| a.get("refreshToken")), &keys)
                    .unwrap_or_default(),
                domain: auth
                    .and_then(|a| a.get("domain"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                expires_at: num(auth.and_then(|a| a.get("expiresAt"))) as i64,
                mtime: snap.mtime,
            },
        );
    }

    let mut by_uid: HashMap<String, Account> = HashMap::new();
    for acc in by_key.into_values() {
        match by_uid.get(&acc.uid) {
            Some(prev) if prev.mtime >= acc.mtime => {}
            _ => {
                by_uid.insert(acc.uid.clone(), acc);
            }
        }
    }
    let mut out: Vec<Account> = by_uid.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 看板账号卡片用：当前各 app 登录者 + 可切换账号（含快照路径，不含 token）。
pub fn list_switchable(root: &Path) -> Value {
    let keys = load_field_keys(root);
    let mut current = serde_json::Map::new();
    for (app, file) in app_auth_files() {
        let uid = fs::read_to_string(auth_dir(root).join(file))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| {
                v.get("account")
                    .and_then(|a| a.get("uid"))
                    .or_else(|| v.get("uid"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        current.insert(app.to_string(), json!(uid));
    }

    #[derive(Clone)]
    struct Rec {
        uid: String,
        app: String,
        name: String,
        expires_at: i64,
        mtime: u128,
        full: PathBuf,
    }
    let mut by_key: HashMap<String, Rec> = HashMap::new();
    for snap in list_snapshots(root) {
        let app = app_from_snapshot(&snap.file);
        if app.is_empty() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&snap.full) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let uid = raw
            .get("account")
            .and_then(|a| a.get("uid"))
            .or_else(|| raw.get("uid"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if uid.is_empty() {
            continue;
        }
        let key = format!("{}|{}", uid, app);
        if let Some(prev) = by_key.get(&key) {
            if prev.mtime >= snap.mtime {
                continue;
            }
        }
        let nickname = open_field(raw.get("account").and_then(|a| a.get("nickname")), &keys)
            .unwrap_or_default();
        let name = if nickname.trim().is_empty() {
            uid.chars().take(8).collect()
        } else {
            nickname
        };
        by_key.insert(
            key,
            Rec {
                uid: uid.clone(),
                app: app.to_string(),
                name,
                expires_at: num(raw.get("auth").and_then(|a| a.get("expiresAt"))) as i64,
                mtime: snap.mtime,
                full: snap.full,
            },
        );
    }

    let mut accounts: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for rec in by_key.into_values() {
        let pos = match index.get(&rec.uid) {
            Some(&i) => i,
            None => {
                let i = accounts.len();
                index.insert(rec.uid.clone(), i);
                accounts.push(json!({
                    "uid": rec.uid,
                    "name": rec.name,
                    "expiresAt": rec.expires_at,
                    "snapshots": {},
                    "_mtimes": {},
                    "_latest": 0,
                }));
                i
            }
        };
        {
            let entry = accounts[pos].as_object_mut().unwrap();
            let mtimes = entry["_mtimes"].as_object_mut().unwrap();
            let is_newer =
                rec.mtime > mtimes.get(&rec.app).and_then(Value::as_u64).unwrap_or(0) as u128;
            if is_newer {
                mtimes.insert(rec.app.clone(), json!(rec.mtime as u64));
                entry["snapshots"]
                    .as_object_mut()
                    .unwrap()
                    .insert(rec.app.clone(), json!(rec.full.to_string_lossy()));
                let latest = entry["_latest"].as_u64().unwrap_or(0) as u128;
                if rec.mtime >= latest {
                    entry["_latest"] = json!(rec.mtime as u64);
                    entry["name"] = json!(rec.name);
                    entry["expiresAt"] = json!(rec.expires_at);
                }
            }
        }
    }
    for entry in &mut accounts {
        let obj = entry.as_object_mut().unwrap();
        obj.remove("_mtimes");
        obj.remove("_latest");
    }
    accounts.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    json!({ "currentByApp": current, "accounts": accounts })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_app_from_snapshot_names() {
        assert_eq!(
            app_from_snapshot("workbuddy-desktop.info"),
            "workbuddy-desktop"
        );
        assert_eq!(
            app_from_snapshot("workbuddy-desktop-2026-01-01.info"),
            "workbuddy-desktop"
        );
        assert_eq!(
            app_from_snapshot("Tencent-Cloud.coding-copilot.info"),
            "codebuddy-cli"
        );
        assert_eq!(
            app_from_snapshot("codebuddy-cli-2026-01-01.info"),
            "codebuddy-cli"
        );
        assert_eq!(app_from_snapshot("unknown.info"), "");
    }

    #[test]
    fn decrypts_real_snapshot_fields_without_credentials() {
        let root = PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR")
                .unwrap()
                .to_string_lossy()
                .to_string()
                + "/..",
        );
        let keys = load_field_keys(&root);
        let file = fs::read_dir(auth_dir(&root))
            .ok()
            .and_then(|mut d| d.next())
            .and_then(|e| e.ok());
        let Some(file) = file else { return };
        let Ok(raw) = fs::read_to_string(file.path()) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let token = open_field(
            value
                .get("auth")
                .and_then(|a| a.get("accessToken"))
                .or_else(|| value.get("account").and_then(|a| a.get("accessToken")))
                .or_else(|| value.get("accessToken")),
            &keys,
        );
        assert!(token.is_some_and(|t| !t.is_empty()), "凭证字段应能解开");
    }
}
