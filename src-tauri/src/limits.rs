//! 429 限流台账：从本机客户端日志还原「哪个账号的哪个模型被限流、恢复时刻」。
//! 等价移植 rate-limits.js 的日志通路（不设回调层，账号归因靠 pid/文件/当前登录）。

use std::{collections::HashMap, fs, path::Path, time::UNIX_EPOCH};

use chrono::TimeZone;
use regex::Regex;
use serde_json::{json, Value};

const WINDOW_DAYS: i64 = 2;

#[derive(Default)]
struct Event {
    reset_at: i64,
    source: String,
    app: String,
    hits: usize,
    pid: Option<String>,
    ts: i64,
    file: String,
    models: Vec<String>,
    refs: Vec<(String, Option<String>)>,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn parse_line_ts(line: &str, re: &Regex) -> i64 {
    let Some(c) = re.captures(line) else { return 0 };
    let n = |i: usize| {
        c.get(i)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0)
    };
    chrono::Local
        .with_ymd_and_hms(
            n(1) as i32,
            n(2) as u32,
            n(3) as u32,
            n(4) as u32,
            n(5) as u32,
            n(6) as u32,
        )
        .single()
        .map(|d| d.timestamp_millis() + n(7))
        .unwrap_or(0)
}

fn parse_reset(c: &regex::Captures) -> i64 {
    let n = |i: usize| {
        c.get(i)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(1)
    };
    chrono::FixedOffset::east_opt(8 * 3600)
        .and_then(|tz| {
            tz.with_ymd_and_hms(
                n(1) as i32,
                n(2) as u32,
                n(3) as u32,
                n(4) as u32,
                n(5) as u32,
                n(6) as u32,
            )
            .single()
        })
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn collect_log_files(root: &Path, cutoff_ms: i64) -> Vec<String> {
    let mut dirs = Vec::new();
    let re = regex(r"^\d{4}-\d{2}-\d{2}$");
    if let Ok(entries) = fs::read_dir(root) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if re.is_match(&name) {
                dirs.push(name);
            }
        }
    }
    dirs.sort();
    dirs.reverse();
    let mut out = Vec::new();
    let now = chrono::Utc::now().timestamp_millis();
    for dir in dirs.into_iter().take(3) {
        let path = root.join(&dir);
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".log") {
                continue;
            }
            let mt = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            // 双保险：目录名收窗 + 文件 mtime 未过期（日志会写到次日凌晨）
            if mt >= cutoff_ms || mt > now + 86400000 {
                out.push(e.path().to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// 扫描本机日志，返回 {scannedAt, windowDays, accounts:[{uid, limits:[...]}]}。
/// resolve_uid 由调用方注入（账单/时刻回放），此处负责日志解析与事件合并。
pub fn scan<F>(_root: &Path, resolve_uid: F) -> Value
where
    F: Fn(&str, Option<&str>, i64) -> Option<String>,
{
    let now = chrono::Utc::now().timestamp_millis();
    let cutoff = now - WINDOW_DAYS * 86400 * 1000;

    let quota_re = regex(r"超出频率限制|usage exceeds frequency limit");
    let reset_re = regex(
        r"(?:将在|will reset at)\s*(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})\s*UTC\+8",
    );
    let session_ref_re = regex(r"\(([0-9a-f]{8,})/([0-9a-f-]{36})\)\s*\.?$");
    let model_re = regex(r"sessionId=([0-9a-f][0-9a-f-]{35}),\s*resolved model=([\w.\-]+)");
    let probe_re =
        regex(r"\[pid=(\d+)\][^\n]*?\[AuthDoInitProbe\][^\n]*?uid=([0-9a-f][0-9a-f-]{35})");
    let pid_re = regex(r"\[pid=(\d+)\]");
    let line_ts_re = regex(r"^\[(\d{4})/(\d{2})/(\d{2}) (\d{2}):(\d{2}):(\d{2})\.(\d{3})\]");

    let sources = [
        ("WorkBuddy", "workbuddy-desktop", ".workbuddy"),
        ("CodeBuddyCLI", "codebuddy-cli", ".codebuddy"),
    ];

    let mut groups: Vec<Event> = Vec::new();
    let mut pid_uid: HashMap<String, String> = HashMap::new();
    let mut file_uid: HashMap<String, String> = HashMap::new();
    let home = dirs::home_dir().unwrap_or_else(|| Path::new(".").to_path_buf());

    for (source, app, dir) in sources {
        for file in collect_log_files(&home.join(dir).join("logs"), cutoff) {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            let mut session_model = HashMap::new();
            let mut local_events: Vec<Event> = Vec::new();
            let mut last_uid = String::new();
            for line in text.lines() {
                if let Some(c) = probe_re.captures(line) {
                    pid_uid
                        .entry(c[1].to_string())
                        .or_insert_with(|| c[2].to_string());
                    last_uid = c[2].to_string();
                }
                if let Some(c) = model_re.captures(line) {
                    session_model.insert(c[1].to_string(), c[2].to_string());
                }
                if !quota_re.is_match(line) {
                    continue;
                }
                let reset = reset_re
                    .captures(line)
                    .map(|c| parse_reset(&c))
                    .unwrap_or(0);
                if reset <= 0 {
                    continue;
                }
                let ts = parse_line_ts(line, &line_ts_re);
                let pid = pid_re.captures(line).map(|c| c[1].to_string());
                let mut refs = Vec::new();
                if let Some(c) = session_ref_re.captures(line) {
                    refs.push((c[2].to_string(), Some(c[1].to_string())));
                }
                let mut models = Vec::new();
                for (sid, _) in &refs {
                    if let Some(m) = session_model.get(sid) {
                        models.push(m.clone());
                    }
                }
                local_events.push(Event {
                    reset_at: reset,
                    source: source.to_string(),
                    app: app.to_string(),
                    hits: 1,
                    pid,
                    ts,
                    file: file.clone(),
                    models,
                    refs,
                });
            }
            file_uid.insert(file.clone(), last_uid);
            groups.extend(local_events);
        }
    }

    // 按 (app, resetAt±1s) 合并成官方限流事件
    let mut pools: Vec<Event> = Vec::new();
    groups.sort_by_key(|g| g.reset_at);
    for g in groups {
        if let Some(pool) = pools
            .iter_mut()
            .find(|p| p.app == g.app && (p.reset_at - g.reset_at).abs() < 1000)
        {
            pool.hits += g.hits;
            for r in g.refs {
                if !pool.refs.contains(&r) {
                    pool.refs.push(r);
                }
            }
            for m in g.models {
                if !pool.models.contains(&m) {
                    pool.models.push(m);
                }
            }
            if g.ts > 0 && (pool.ts == 0 || g.ts < pool.ts) {
                pool.ts = g.ts;
            }
            if let Some(p) = g.pid {
                if !pool.pid.is_some() {
                    pool.pid = Some(p);
                }
            }
        } else {
            pools.push(g);
        }
    }

    let mut by_uid: HashMap<String, Vec<Value>> = HashMap::new();
    for g in pools {
        if g.reset_at <= now {
            continue;
        }
        let mut uid: Option<String> = None;
        for (sid, rid) in &g.refs {
            if let Some(u) = resolve_uid(sid, rid.as_deref(), g.ts) {
                uid = Some(u);
                break;
            }
        }
        if uid.is_none() {
            if let Some(p) = &g.pid {
                uid = pid_uid.get(p).cloned();
            }
        }
        if uid.is_none() {
            uid = file_uid.get(&g.file).cloned();
        }
        let Some(uid) = uid else { continue };
        let list = by_uid.entry(uid).or_default();
        let models = if g.models.is_empty() {
            vec![String::new()]
        } else {
            g.models
        };
        for m in models {
            if let Some(existing) = list.iter_mut().find(|l: &&mut Value| {
                l["model"].as_str() == Some(&m)
                    && (l["resetAt"].as_i64().unwrap_or(0) - g.reset_at).abs() < 1000
            }) {
                existing["hits"] = json!(existing["hits"].as_i64().unwrap_or(0) + g.hits as i64);
            } else {
                list.push(json!({
                    "model": m, "resetAt": g.reset_at, "source": g.source, "hits": g.hits,
                }));
            }
        }
    }

    let accounts: Vec<Value> = by_uid
        .into_iter()
        .map(|(uid, mut limits)| {
            limits.sort_by_key(|l| l["resetAt"].as_i64().unwrap_or(0));
            json!({"uid": uid, "limits": limits})
        })
        .collect();

    json!({"scannedAt": now, "windowDays": WINDOW_DAYS, "accounts": accounts})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reset_and_line_time() {
        let reset_re = regex(
            r"(?:将在|will reset at)\s*(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})\s*UTC\+8",
        );
        let c = reset_re
            .captures("将在 2026-09-21 15:02:16 UTC+8 重置")
            .unwrap();
        assert!(parse_reset(&c) > 0);
        let ts_re = regex(r"^\[(\d{4})/(\d{2})/(\d{2}) (\d{2}):(\d{2}):(\d{2})\.(\d{3})\]");
        assert!(parse_line_ts("[2026/10/15 19:01:47.976] 超出频率限制", &ts_re) > 0);
    }
}
