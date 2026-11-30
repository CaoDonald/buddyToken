#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{collections::HashMap, env, fs, io, path::PathBuf};

use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

mod account;
mod cloud;
mod limits;
mod official;
mod scan;

const DATA_FILE: &str = "token-usage-data.js";
const DATA_MARKER: &str = "window.__TOKEN_DATA__=";

fn history_json(text: &str) -> Result<&str, &'static str> {
    let mut text = text.trim_start_matches('\u{feff}').trim_start();
    while let Some(comment) = text.strip_prefix("/*") {
        text = comment
            .split_once("*/")
            .ok_or("历史数据文件注释不完整")?
            .1
            .trim_start();
    }
    let json = text
        .strip_prefix(DATA_MARKER)
        .ok_or("历史数据文件格式无效")?
        .trim();
    let json = json.strip_suffix(';').unwrap_or(json).trim_end();
    let raw: &RawValue = serde_json::from_str(json).map_err(|_| "历史数据 JSON 无效")?;
    if !raw.get().starts_with('{') {
        return Err("历史数据必须是 JSON 对象");
    }
    Ok(raw.get())
}

fn project_root() -> PathBuf {
    if PathBuf::from("workbuddy-token.html").is_file() {
        return PathBuf::from(".");
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(root) = exe
            .ancestors()
            .skip(1)
            .find(|dir| dir.join("workbuddy-token.html").is_file())
        {
            return root.to_path_buf();
        }
    }
    PathBuf::from(".")
}

struct Context {
    root: PathBuf,
    data_file: PathBuf,
}

impl Context {
    fn new() -> Self {
        let root = project_root();
        let data_file = env::args_os()
            .nth(1)
            .map_or_else(|| root.join(DATA_FILE), PathBuf::from);
        Self { root, data_file }
    }
}

#[tauri::command]
async fn load_history(ctx: tauri::State<'_, Context>) -> Result<Option<String>, String> {
    let path = ctx.data_file.clone();
    tauri::async_runtime::spawn_blocking(move || match fs::read_to_string(path) {
        Ok(text) => history_json(&text).map(|json| Some(json.to_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("无法读取历史数据文件"),
    })
    .await
    .map_err(|_| "读取历史数据失败".to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn scan_local_tokens() -> Result<scan::Scan, String> {
    let home = dirs::home_dir().ok_or("无法定位本机用户目录")?;
    tauri::async_runtime::spawn_blocking(move || scan::scan_home(&home))
        .await
        .map_err(|_| "扫描本地会话失败".to_string())
}

#[tauri::command]
async fn discover_accounts(ctx: tauri::State<'_, Context>) -> Result<Vec<Value>, String> {
    let root = ctx.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        account::discover(&root)
            .into_iter()
            .map(|a| {
                json!({
                    "uid": a.uid, "name": a.name, "domain": a.domain,
                    "expiresAt": a.expires_at, "apps": [],
                })
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| "发现账号失败".to_string())
}

#[tauri::command]
async fn list_switchable(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let root = ctx.root.clone();
    tauri::async_runtime::spawn_blocking(move || account::list_switchable(&root))
        .await
        .map_err(|_| "读取可切换账号失败".to_string())
}

#[tauri::command]
async fn fetch_credits(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let root = ctx.root.clone();
    let accounts = tauri::async_runtime::spawn_blocking(move || account::discover(&root))
        .await
        .map_err(|_| "发现账号失败".to_string())?;
    let http = official::client();
    let mut results = Vec::new();
    for acct in &accounts {
        results.push(official::fetch_credit(&http, acct).await);
    }
    Ok(json!({ "accounts": results }))
}

/// 同步官方账单并做增量合并，返回与旧脚本一致的 official 契约。
#[tauri::command]
async fn sync_billing(
    ctx: tauri::State<'_, Context>,
    days: Option<i64>,
    uid: Option<String>,
) -> Result<Value, String> {
    let root = ctx.root.clone();
    let data_file = ctx.data_file.clone();
    let mut accounts = tauri::async_runtime::spawn_blocking(move || account::discover(&root))
        .await
        .map_err(|_| "发现账号失败".to_string())?;
    if let Some(uid) = uid {
        accounts.retain(|a| a.uid == uid);
    }
    let since = chrono::Utc::now().timestamp_millis() - days.unwrap_or(2).max(1) * 86400 * 1000;
    let http = official::client();
    let (rows, errors) = official::fetch_billing_all(&http, &accounts, since).await;

    // 账单行：[requestId, credit, model, client, 时间ms, 账号下标]
    let mut uids: Vec<String> = Vec::new();
    let mut idx: HashMap<String, usize> = HashMap::new();
    let mut bill: Vec<Value> = Vec::new();
    for row in &rows {
        let rid = row["requestId"].as_str().unwrap_or("");
        let rtime = row["requestTime"].as_str().unwrap_or("");
        let ts =
            chrono::NaiveDateTime::parse_from_str(&rtime.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S")
                .map(|d| d.and_utc().timestamp_millis() - 8 * 3600 * 1000)
                .unwrap_or(0);
        let uid = row["uid"].as_str().unwrap_or("");
        let ui: i64 = if uid.is_empty() {
            -1
        } else {
            if let Some(&i) = idx.get(uid) {
                i as i64
            } else {
                let i = uids.len();
                uids.push(uid.to_string());
                idx.insert(uid.to_string(), i);
                i as i64
            }
        };
        bill.push(json!([
            rid,
            num(row.get("credit")),
            row["model"].as_str().unwrap_or(""),
            row["client"].as_str().unwrap_or(""),
            ts,
            ui,
        ]));
    }
    bill.sort_by_key(|r| r[4].as_i64().unwrap_or(0));

    // 增量合并：旧账单按 RequestID 保留，新行覆盖；uid 下标重排
    let mut merged = bill;
    let prev = tauri::async_runtime::spawn_blocking({
        let data_file = data_file.clone();
        move || {
            fs::read_to_string(data_file).ok().and_then(|text| {
                history_json(&text)
                    .ok()
                    .and_then(|j| serde_json::from_str::<Value>(j).ok())
            })
        }
    })
    .await
    .ok()
    .flatten();
    let mut kept = 0;
    if let Some(prev) = prev.as_ref() {
        let prev_bill = prev["bill"].as_array();
        let prev_uids = prev["uids"].as_array();
        if let (Some(pb), Some(pu)) = (prev_bill, prev_uids) {
            let mut by_id: HashMap<String, Value> = HashMap::new();
            for r in &merged {
                if let Some(id) = r[0].as_str() {
                    by_id.insert(id.to_string(), r.clone());
                }
            }
            for r in pb {
                let Some(id) = r.get(0).and_then(Value::as_str) else {
                    continue;
                };
                if by_id.contains_key(id) {
                    continue;
                }
                // 老下标 → 老 uid → 新下标
                let mut row = r.clone();
                if let Some(ui) = r.get(5).and_then(Value::as_i64) {
                    if ui >= 0 {
                        if let Some(old_uid) = pu.get(ui as usize).and_then(Value::as_str) {
                            let ni = if let Some(&i) = idx.get(old_uid) {
                                i
                            } else {
                                let i = uids.len();
                                uids.push(old_uid.to_string());
                                idx.insert(old_uid.to_string(), i);
                                i
                            };
                            if let Some(arr) = row.as_array_mut() {
                                arr[5] = json!(ni);
                            }
                        }
                    }
                }
                by_id.insert(id.to_string(), row);
                kept += 1;
            }
            merged = by_id.into_values().collect();
            merged.sort_by_key(|r| r[4].as_i64().unwrap_or(0));
        }
    }

    let credit_total: f64 = merged.iter().map(|r| num(r.get(1))).sum();

    // 积分余额：以旧快照为底、本次结果覆盖；本次没刷到的账号保留旧快照（只增不减）
    let mut credits: Vec<Value> = Vec::new();
    for acct in &accounts {
        let c = official::fetch_credit(&http, acct).await;
        if c["ok"].as_bool() == Some(true) {
            credits.push(c);
        }
    }
    let mut acct_merge = cloud::plan_acct_merge(
        prev.as_ref()
            .and_then(|p| p["acct"].as_array())
            .unwrap_or(&Vec::new()),
        &credits,
    );
    let new_acct: Vec<Value> =
        serde_json::from_value(acct_merge["acct"].clone()).unwrap_or_default();

    // 写回：保留旧数据文件的所有字段，只替换官方相关字段
    let official_meta = json!({
        "billRows": merged.len(),
        "creditTotal": credit_total,
        "addedRows": rows.len(),
        "keptRows": kept,
        "accountCount": accounts.len(),
        "errors": errors,
    });
    let write_result = {
        let data_file = data_file.clone();
        let header = fs::read_to_string(&data_file)
            .ok()
            .and_then(|t| t.find(DATA_MARKER).map(|i| t[..i].to_string()))
            .unwrap_or_default();
        let mut data: Map<String, Value> = prev
            .as_ref()
            .and_then(|p| p.as_object())
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("t".into(), json!({}));
                m.insert("ti".into(), json!({}));
                m
            });
        data.insert("bill".into(), json!(merged));
        data.insert("uids".into(), json!(uids));
        data.insert("acct".into(), json!(new_acct));
        data.insert("official".into(), official_meta.clone());
        let payload = serde_json::to_string(&Value::Object(data)).unwrap_or_default();
        fs::write(
            &data_file,
            format!("{}{}{};\n", header, DATA_MARKER, payload),
        )
        .map(|_| true)
        .map_err(|e| e.to_string())
    };

    Ok(json!({
        "ok": write_result.unwrap_or(false),
        "bill": merged,
        "uids": uids,
        "acct": new_acct,
        "meta": official_meta,
    }))
}

#[tauri::command]
async fn checkin_status_cmd(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let root = ctx.root.clone();
    let accounts = tauri::async_runtime::spawn_blocking(move || account::discover(&root))
        .await
        .map_err(|_| "发现账号失败".to_string())?;
    let http = official::client();
    let mut out = Vec::new();
    for acct in &accounts {
        out.push(official::checkin_status(&http, acct).await);
    }
    Ok(json!({ "accounts": out }))
}

async fn find_account(root: &PathBuf, uid: &str) -> Result<account::Account, String> {
    let root = root.clone();
    let accounts = tauri::async_runtime::spawn_blocking(move || account::discover(&root))
        .await
        .map_err(|_| "发现账号失败".to_string())?;
    accounts
        .into_iter()
        .find(|a| a.uid == uid)
        .ok_or_else(|| "未找到该账号的登录凭证".to_string())
}

#[tauri::command]
async fn checkin_cmd(ctx: tauri::State<'_, Context>, uid: String) -> Result<Value, String> {
    let acct = find_account(&ctx.root, &uid).await?;
    Ok(official::checkin(&official::client(), &acct).await)
}

#[tauri::command]
async fn travel_cmd(ctx: tauri::State<'_, Context>, uid: String) -> Result<Value, String> {
    let acct = find_account(&ctx.root, &uid).await?;
    Ok(official::travel(&official::client(), &acct).await)
}

#[tauri::command]
async fn get_limits(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let home = dirs::home_dir().ok_or("无法定位用户目录")?;
    let data_file = ctx.data_file.clone();
    // 429 归因权威层：账单 RequestID（= conversationRequestId/sessionId）→ uid。
    tauri::async_runtime::spawn_blocking(move || {
        let mut by_request: HashMap<String, String> = HashMap::new();
        if let Ok(text) = fs::read_to_string(&data_file) {
            if let Ok(value) = history_json(&text)
                .and_then(|j| serde_json::from_str::<Value>(j).map_err(|_| "无效"))
            {
                if let (Some(bill), Some(uids)) =
                    (value["bill"].as_array(), value["uids"].as_array())
                {
                    for row in bill {
                        let rid = row.get(0).and_then(Value::as_str).unwrap_or("");
                        let idx = row.get(5).and_then(Value::as_i64).unwrap_or(-1);
                        if rid.is_empty() || idx < 0 {
                            continue;
                        }
                        if let Some(uid) = uids.get(idx as usize).and_then(Value::as_str) {
                            by_request.insert(rid.to_ascii_lowercase(), uid.to_string());
                        }
                    }
                }
            }
        }
        limits::scan(&home, |sid, rid, _ts| {
            // 优先用行尾 requestId，其次用 sessionId（账单 RequestID 同源）。
            for key in [rid.unwrap_or(""), sid] {
                if key.is_empty() {
                    continue;
                }
                if let Some(uid) = by_request.get(&key.to_ascii_lowercase()) {
                    return Some(uid.clone());
                }
            }
            None
        })
    })
    .await
    .map_err(|_| "扫描限流日志失败".to_string())
}

#[tauri::command]
async fn cloud_status(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let cfg = cloud::load_config(&ctx.root);
    Ok(json!({
        "enabled": cloud::is_enabled(&ctx.root),
        "machineName": cfg.as_ref().map(|c| c.machine_name.clone()).unwrap_or_default(),
        "intervalMinutes": cfg.as_ref().map(|c| c.interval_minutes).unwrap_or(30),
    }))
}

/// 云同步：从各表拉取并做只增不减合并；网络失败只返回错误，不改本地数据。
#[tauri::command]
async fn cloud_sync(ctx: tauri::State<'_, Context>) -> Result<Value, String> {
    let cfg = cloud::load_config(&ctx.root).ok_or("云同步未配置")?;
    if !cfg.enabled || cfg.url.is_empty() || cfg.anon_key.is_empty() {
        return Err("云同步未启用".to_string());
    }
    let data_file = ctx.data_file.clone();

    let prev = tauri::async_runtime::spawn_blocking({
        let f = data_file.clone();
        move || {
            fs::read_to_string(f).ok().and_then(|text| {
                history_json(&text)
                    .ok()
                    .and_then(|j| serde_json::from_str::<Value>(j).ok())
            })
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or("无法读取本地数据")?;

    let mut data = prev.as_object().cloned().ok_or("数据格式无效")?;

    let machine_id = data["machines"]
        .as_object()
        .and_then(|m| m.keys().next().cloned())
        .unwrap_or_default();

    let mut stats = json!({});
    // 拉取各表（游标为空 → 全量）。排序带次级键，分页边界稳定。
    let turns_q = format!(
        "select=*&machine_id=neq.{}&order=t1.asc,turn_key.asc",
        machine_id
    );
    let turns = cloud::select_all(&cfg, "bt_turns", &turns_q).await?;
    let turn_plan = cloud::plan_turn_merge(
        data.get("t")
            .and_then(Value::as_object)
            .unwrap_or(&Map::new()),
        &turns,
    );
    cloud::apply_merge(&mut data, &turn_plan);
    stats["turnsAdded"] = json!(turn_plan["added"].as_object().map(|m| m.len()).unwrap_or(0));

    let bills = cloud::select_all(
        &cfg,
        "bt_bills",
        "select=*&order=request_time.asc,request_id.asc",
    )
    .await?;
    let bill_plan = cloud::plan_bill_merge(
        data.get("bill")
            .and_then(Value::as_array)
            .unwrap_or(&Vec::new()),
        data.get("uids")
            .and_then(Value::as_array)
            .unwrap_or(&Vec::new()),
        &bills,
    );
    cloud::apply_merge(&mut data, &bill_plan);
    stats["billsAdded"] = bill_plan["added"].clone();

    let hist = cloud::select_all(&cfg, "bt_credit_history", "select=*&order=ts.asc").await?;
    let hist_plan = cloud::plan_hist_merge(
        data.get("hist")
            .and_then(Value::as_object)
            .unwrap_or(&Map::new()),
        &hist,
    );
    cloud::apply_merge(&mut data, &hist_plan);
    stats["histAdded"] = hist_plan["added"].clone();

    let acct = cloud::select_all(&cfg, "bt_accounts", "select=*&order=updated_at.asc").await?;
    let acct_plan = cloud::plan_acct_merge(
        data.get("acct")
            .and_then(Value::as_array)
            .unwrap_or(&Vec::new()),
        &acct,
    );
    cloud::apply_merge(&mut data, &acct_plan);
    stats["acctAdded"] = acct_plan["added"].clone();
    stats["acctUpdated"] = acct_plan["updated"].clone();

    let titles = cloud::select_all(&cfg, "bt_titles", "select=*&order=session_id.asc").await?;
    let title_plan = cloud::plan_title_merge(
        data.get("ti")
            .and_then(Value::as_object)
            .unwrap_or(&Map::new()),
        &titles,
    );
    cloud::apply_merge(&mut data, &title_plan);
    stats["titlesAdded"] = title_plan["added"].clone();

    // 写回：保留原 header，只替换数据部分
    let header = fs::read_to_string(&data_file)
        .ok()
        .and_then(|t| t.find(DATA_MARKER).map(|i| t[..i].to_string()))
        .unwrap_or_default();
    let payload = serde_json::to_string(&Value::Object(data)).map_err(|e| e.to_string())?;
    fs::write(
        &data_file,
        format!("{}{}{};\n", header, DATA_MARKER, payload),
    )
    .map_err(|e| format!("写回数据失败：{}", e))?;

    Ok(json!({ "ok": true, "stats": stats }))
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn main() {
    tauri::Builder::default()
        .manage(Context::new())
        .invoke_handler(tauri::generate_handler![
            load_history,
            scan_local_tokens,
            discover_accounts,
            list_switchable,
            fetch_credits,
            sync_billing,
            checkin_status_cmd,
            checkin_cmd,
            travel_cmd,
            get_limits,
            cloud_status,
            cloud_sync,
        ])
        .run(tauri::generate_context!())
        .expect("无法启动 buddyToken 桌面看板");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_only_dashboard_assets() {
        let context: tauri::Context<tauri::Wry> = tauri::generate_context!();
        let mut paths: Vec<_> = context
            .assets()
            .iter()
            .map(|(path, _)| path.into_owned())
            .collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "/index.html",
                "/vendor/chart.umd.js",
                "/vendor/xlsx.full.min.js",
            ]
        );
        let index = "index.html".into();
        assert!(context.assets().csp_hashes(&index).count() >= 3);
    }

    #[test]
    fn preserves_old_and_new_fields() {
        let json = r#"{"t":{"a":{"d":[[1,"bash",2,3,0]]},"b":{"mch":"pc","d":[[1,"bash",2,3,0,5]]}},"bill":[["a",1,"m","cli",1,0],["b",2,"m","cli",2,0,"pc"]]}"#;
        let source =
            format!("\u{feff}/* 生成说明 */\r\n/* 第二行 */\r\nwindow.__TOKEN_DATA__={json};\r\n");
        assert_eq!(history_json(&source), Ok(json));
        assert_eq!(history_json("window.__TOKEN_DATA__={};"), Ok("{}"));
    }

    #[test]
    fn rejects_non_data_and_incomplete_content() {
        for text in [
            "",
            "/* 不完整",
            "window.__TOKEN_DATA__=[];",
            "window.__TOKEN_DATA__={",
            "window.__TOKEN_DATA__={}; other = {};",
        ] {
            assert!(history_json(text).is_err(), "意外接受了 {text:?}");
        }
    }

    #[test]
    fn matches_legacy_history_when_supplied() {
        let Some(path) = std::env::var_os("BUDDYTOKEN_TEST_HISTORY") else {
            return;
        };
        let text = std::fs::read_to_string(path).expect("读取对账样本失败");
        let start = text.find(DATA_MARKER).unwrap() + DATA_MARKER.len();
        let end = text.rfind('}').unwrap() + 1;
        assert!(
            history_json(&text).unwrap() == &text[start..end],
            "历史数据内容不一致"
        );
    }
}
