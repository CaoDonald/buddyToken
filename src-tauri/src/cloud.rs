//! 多端云同步（Supabase PostgREST）与只增不减合并。
//!
//! 与 cloud-sync.js 的 plan* 系列等价：缺失才加、更优才覆盖，绝无删除路径。
//! 关键：远端账单 uid 是文本，必须翻译成本机下标；余额历史合并要回写；
//! login 字段永远保留本机值。

use std::{collections::HashMap, time::Duration};

use serde_json::{json, Map, Value};

const PAGE_SIZE: usize = 1000;

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub url: String,
    pub anon_key: String,
    pub proxy: String,
    pub machine_name: String,
    pub interval_minutes: i64,
    pub resync_window_days: i64,
    pub batch_size: usize,
    pub timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            anon_key: String::new(),
            proxy: String::new(),
            machine_name: String::new(),
            interval_minutes: 30,
            resync_window_days: 7,
            batch_size: 500,
            timeout_ms: 60000,
        }
    }
}

pub fn load_config(root: &std::path::Path) -> Option<Config> {
    let text = std::fs::read_to_string(root.join("sync-config.json")).ok()?;
    let raw: Value = serde_json::from_str(&text).ok()?;
    let mut cfg = Config::default();
    cfg.enabled = raw["enabled"].as_bool().unwrap_or(false);
    cfg.url = raw["url"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    cfg.anon_key = raw["anonKey"].as_str().unwrap_or("").trim().to_string();
    cfg.proxy = raw["proxy"].as_str().unwrap_or("").trim().to_string();
    cfg.machine_name = raw["machineName"].as_str().unwrap_or("").trim().to_string();
    macro_rules! num {
        ($k:expr, $d:expr) => {
            raw[$k].as_i64().filter(|n| *n > 0).unwrap_or($d)
        };
    }
    cfg.interval_minutes = num!("intervalMinutes", 30);
    cfg.resync_window_days = num!("resyncWindowDays", 7);
    cfg.batch_size = (num!("batchSize", 500) as usize).min(1000);
    cfg.timeout_ms = num!("timeoutMs", 60000) as u64;
    Some(cfg)
}

pub fn is_enabled(root: &std::path::Path) -> bool {
    load_config(root).is_some_and(|c| c.enabled && !c.url.is_empty() && !c.anon_key.is_empty())
}

fn local_day(ts: i64) -> String {
    let secs = ts / 1000;
    let days = secs.div_euclid(86400);
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    (epoch + chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn row_to_turn(r: &Value) -> Value {
    let mut o = json!({
        "n": num(r.get("n")) as i64,
        "in": num(r.get("in_tokens")) as i64,
        "out": num(r.get("out_tokens")) as i64,
        "cr": num(r.get("cr_tokens")) as i64,
        "cc": num(r.get("cc_tokens")) as i64,
        "tot": num(r.get("tot_tokens")) as i64,
        "t0": num(r.get("t0")) as i64,
        "t1": num(r.get("t1")) as i64,
        "m": r["model"].as_str().unwrap_or(""),
        "s": r["session_id"].as_str().unwrap_or(""),
        "src": r["source"].as_str().unwrap_or(""),
        "p": r["project"].as_str().unwrap_or(""),
        "mch": r["machine_id"].as_str().unwrap_or(""),
        "lat": num(r.get("lat_sum")) as i64,
        "latn": num(r.get("lat_n")) as i64,
    });
    if let Some(steps) = r.get("steps").and_then(Value::as_array) {
        if !steps.is_empty() {
            o["d"] = json!(steps);
        }
    }
    o
}

/// 回合合并：本地已有保留本地；本地没有取远端（同键多机取 tot 最大，并列 mid 小）。
pub fn plan_turn_merge(local_t: &Map<String, Value>, remote: &[Value]) -> Value {
    let mut by_key: HashMap<String, &Value> = HashMap::new();
    for r in remote {
        let key = r["turn_key"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let tot = num(r.get("tot_tokens"));
        let mid = r["machine_id"].as_str().unwrap_or("");
        let replace = match by_key.get(&key) {
            None => true,
            Some(cur) => {
                let ct = num(cur.get("tot_tokens"));
                let cm = cur["machine_id"].as_str().unwrap_or("");
                tot > ct || (tot == ct && mid < cm)
            }
        };
        if replace {
            by_key.insert(key, r);
        }
    }
    let remote_keys = by_key.len();
    let mut added = Map::new();
    let mut kept = 0;
    for (key, row) in by_key {
        if local_t.contains_key(&key) {
            kept += 1;
        } else {
            added.insert(key, row_to_turn(row));
        }
    }
    json!({ "added": added, "keptLocal": kept, "remoteKeys": remote_keys })
}

/// 账单合并：远端 uid 文本 → 本机下标；积分取大；机器只补空。
pub fn plan_bill_merge(local_bill: &[Value], local_uids: &[Value], remote: &[Value]) -> Value {
    let mut uids: Vec<Value> = local_uids.to_vec();
    let mut idx: HashMap<String, usize> = HashMap::new();
    for (i, u) in uids.iter().enumerate() {
        if let Some(s) = u.as_str() {
            idx.entry(s.to_string()).or_insert(i);
        }
    }
    let mut map_uid = |uid: &str| -> usize {
        if let Some(&i) = idx.get(uid) {
            return i;
        }
        let i = uids.len();
        uids.push(json!(uid));
        idx.insert(uid.to_string(), i);
        i
    };

    let mut by_id: HashMap<String, Value> = HashMap::new();
    for r in local_bill {
        if let Some(id) = r.get(0).and_then(Value::as_str) {
            by_id.insert(id.to_string(), r.clone());
        }
    }
    let (mut added, mut credit_up, mut patched) = (0, 0, 0);
    for row in remote {
        let id = row["request_id"].as_str().unwrap_or("");
        if id.is_empty() {
            continue;
        }
        if let Some(existing) = by_id.get_mut(id) {
            let rc = num(row.get("credit"));
            if rc > num(existing.get(1)) {
                existing[1] = json!(rc);
                credit_up += 1;
            }
            if existing.get(6).is_none_or(Value::is_null)
                && row["machine_id"].as_str().is_some_and(|s| !s.is_empty())
            {
                existing[6] = row["machine_id"].clone();
                patched += 1;
            }
        } else {
            let uid_idx = if let Some(uid) = row["uid"].as_str().filter(|s| !s.is_empty()) {
                map_uid(uid) as i64
            } else {
                -1
            };
            by_id.insert(
                id.to_string(),
                json!([
                    id,
                    num(row.get("credit")),
                    row["model"].as_str().unwrap_or(""),
                    row["client"].as_str().unwrap_or(""),
                    num(row.get("request_time")) as i64,
                    uid_idx,
                    row["machine_id"].as_str().unwrap_or(""),
                ]),
            );
            added += 1;
        }
    }
    let mut bill: Vec<Value> = by_id.into_values().collect();
    bill.sort_by_key(|r| r.get(4).and_then(Value::as_i64).unwrap_or(0));
    json!({
        "bill": bill, "uids": uids,
        "added": added, "creditUp": credit_up, "machinePatched": patched,
    })
}

/// 余额历史合并：同账号同天保留本地。
pub fn plan_hist_merge(local: &Map<String, Value>, remote: &[Value]) -> Value {
    let mut hist: Map<String, Value> = Map::new();
    for (uid, list) in local {
        let arr = list.as_array().cloned().unwrap_or_default();
        hist.insert(uid.clone(), json!(arr));
    }
    let mut added = 0;
    for row in remote {
        let uid = row["uid"].as_str().unwrap_or("");
        if uid.is_empty() {
            continue;
        }
        let ts = num(row.get("ts")) as i64;
        let day = local_day(ts);
        let list = hist.entry(uid.to_string()).or_insert_with(|| json!([]));
        let arr = list.as_array_mut().unwrap();
        if arr
            .iter()
            .any(|p| local_day(p.get(0).and_then(Value::as_i64).unwrap_or(0)) == day)
        {
            continue;
        }
        arr.push(json!([ts, num(row.get("remaining"))]));
        added += 1;
    }
    for list in hist.values_mut() {
        if let Some(arr) = list.as_array_mut() {
            arr.sort_by_key(|p| p.get(0).and_then(Value::as_i64).unwrap_or(0));
        }
    }
    json!({ "hist": hist, "added": added })
}

/// 账号快照合并：余额取 updatedAt 大者，login 永远保留本机。
pub fn plan_acct_merge(local: &[Value], remote: &[Value]) -> Value {
    let mut by_uid: HashMap<String, Value> = HashMap::new();
    for a in local {
        if let Some(uid) = a["uid"].as_str() {
            by_uid.insert(uid.to_string(), a.clone());
        }
    }
    let (mut added, mut updated) = (0, 0);
    for row in remote {
        let uid = row["uid"].as_str().unwrap_or("");
        if uid.is_empty() {
            continue;
        }
        let theirs = num(row.get("official_updated_at")) as i64;
        match by_uid.get_mut(uid) {
            None => {
                by_uid.insert(uid.to_string(), json!({
                    "uid": uid,
                    "name": row["name"].as_str().unwrap_or(""),
                    "total": num(row.get("total")),
                    "remaining": num(row.get("remaining")),
                    "used": num(row.get("used")),
                    "packages": if row["packages"].is_null() { json!([]) } else { row["packages"].clone() },
                    "login": Value::Null,
                    "updatedAt": theirs,
                }));
                added += 1;
            }
            Some(cur) if theirs > cur["updatedAt"].as_i64().unwrap_or(0) => {
                let login = cur["login"].clone();
                cur["name"] = json!(row["name"]
                    .as_str()
                    .unwrap_or(cur["name"].as_str().unwrap_or("")));
                cur["total"] = json!(num(row.get("total")));
                cur["remaining"] = json!(num(row.get("remaining")));
                cur["used"] = json!(num(row.get("used")));
                cur["updatedAt"] = json!(theirs);
                cur["login"] = login;
                updated += 1;
            }
            _ => {}
        }
    }
    let acct: Vec<Value> = by_uid.into_values().collect();
    json!({ "acct": acct, "added": added, "updated": updated })
}

/// 会话标题合并：本地有则保留，本地空才用远端。
pub fn plan_title_merge(local: &Map<String, Value>, remote: &[Value]) -> Value {
    let mut ti = local.clone();
    let mut added = 0;
    for row in remote {
        let sid = row["session_id"].as_str().unwrap_or("");
        let title = row["title"].as_str().unwrap_or("");
        if sid.is_empty() || title.is_empty() || ti.contains_key(sid) {
            continue;
        }
        ti.insert(sid.to_string(), json!(title));
        added += 1;
    }
    json!({ "ti": ti, "added": added })
}

/// 把合并结果写回数据文件（只增不减，逐字段).
pub fn apply_merge(data: &mut Map<String, Value>, merged: &Value) {
    if let Some(bill) = merged.get("bill").and_then(Value::as_array) {
        let prev = data
            .get("bill")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if bill.len() >= prev {
            data.insert("bill".into(), json!(bill));
        }
    }
    if let Some(uids) = merged.get("uids") {
        let prev = data
            .get("uids")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if uids.as_array().is_some_and(|a| a.len() >= prev) {
            data.insert("uids".into(), uids.clone());
        }
    }
    if let Some(t) = merged.get("added").and_then(Value::as_object) {
        let turns = data.entry("t").or_insert_with(|| json!({}));
        let obj = turns.as_object_mut().unwrap();
        for (k, v) in t {
            if !obj.contains_key(k) {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(hist) = merged.get("hist") {
        let prev = data
            .get("hist")
            .and_then(Value::as_object)
            .map(|m| m.len())
            .unwrap_or(0);
        if hist.as_object().is_some_and(|m| m.len() >= prev) {
            data.insert("hist".into(), hist.clone());
        }
    }
    if let Some(acct) = merged.get("acct") {
        // 快照是「当前值」，按整体替换；条数不得少于旧值
        let prev = data
            .get("acct")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if acct.as_array().is_some_and(|a| a.len() >= prev) {
            data.insert("acct".into(), acct.clone());
        }
    }
    if let Some(ti) = merged.get("ti") {
        let obj = ti.as_object().unwrap();
        let old = data.entry("ti").or_insert_with(|| json!({}));
        let old_obj = old.as_object_mut().unwrap();
        for (k, v) in obj {
            if !old_obj.contains_key(k) {
                old_obj.insert(k.clone(), v.clone());
            }
        }
    }
}

/// PostgREST 请求。凭证只走内存。
pub async fn rest(
    cfg: &Config,
    method: &str,
    table: &str,
    query: Option<&str>,
    rows: Option<&[Value]>,
    on_conflict: Option<&str>,
) -> Result<Value, String> {
    let mut url = format!("{}/rest/v1/{}", cfg.url, table);
    let mut parts = Vec::new();
    if let Some(q) = query {
        parts.push(q.to_string());
    }
    if let Some(oc) = on_conflict {
        parts.push(format!("on_conflict={}", oc));
    }
    if !parts.is_empty() {
        url.push('?');
        url.push_str(&parts.join("&"));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_millis(cfg.timeout_ms))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = match method {
        "GET" => http.get(&url),
        "POST" => http.post(&url),
        _ => http.get(&url),
    };
    req = req
        .header("apikey", &cfg.anon_key)
        .header("Authorization", format!("Bearer {}", cfg.anon_key));
    if rows.is_some() {
        req = req
            .header("Content-Type", "application/json")
            .header("Prefer", "resolution=merge-duplicates,return=minimal");
    }
    if let Some(r) = rows {
        req = req.json(r);
    }
    let resp = req.send().await.map_err(|e| format!("请求失败：{}", e))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let text = resp.text().await.unwrap_or_default();
    if text.is_empty() {
        return Ok(json!([]));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// 增量拉整张表（Range 分页，排序需带次级键，由调用方在 query 指定）。
pub async fn select_all(cfg: &Config, table: &str, query: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    let mut offset = 0;
    loop {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .build()
            .map_err(|e| e.to_string())?;
        let url = format!("{}/rest/v1/{}?{}", cfg.url, table, query);
        let resp = http
            .get(&url)
            .header("apikey", &cfg.anon_key)
            .header("Authorization", format!("Bearer {}", cfg.anon_key))
            .header("Range", format!("{}-{}", offset, offset + PAGE_SIZE - 1))
            .header("Range-Unit", "items")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let batch: Vec<Value> = resp.json().await.map_err(|e| e.to_string())?;
        if batch.is_empty() {
            break;
        }
        out.extend(batch.iter().cloned());
        if batch.len() < PAGE_SIZE {
            break;
        }
        offset += PAGE_SIZE;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bill_merge_preserves_history_and_translates_uid() {
        let local = json!([["r1", 1, "m", "cli", 100, 0, null]]);
        let local_uids = json!(["uid-A"]);
        let remote = json!([
            {"request_id": "r1", "credit": 2, "model": "m", "client": "cli", "request_time": 100, "uid": "uid-A", "machine_id": null},
            {"request_id": "r2", "credit": 3, "model": "m", "client": "cli", "request_time": 200, "uid": "uid-B", "machine_id": "M2"}
        ]);
        let out = plan_bill_merge(
            local.as_array().unwrap(),
            local_uids.as_array().unwrap(),
            remote.as_array().unwrap(),
        );
        assert_eq!(out["bill"].as_array().unwrap().len(), 2);
        assert_eq!(out["uids"], json!(["uid-A", "uid-B"]));
        assert_eq!(num(out["bill"][0].get(1)), 2.0); // 积分取大
        assert_eq!(out["bill"][1][5].as_i64(), Some(1)); // 远端 uid 翻译成本机下标
        assert_eq!(out["added"].as_i64(), Some(1));
    }

    #[test]
    fn turn_merge_keeps_local_and_uses_max_total() {
        let local = Map::new();
        let remote = json!([
            {"turn_key": "a", "tot_tokens": 10, "machine_id": "M1"},
            {"turn_key": "a", "tot_tokens": 20, "machine_id": "M2"},
            {"turn_key": "b", "tot_tokens": 5, "machine_id": "M1"}
        ]);
        let out = plan_turn_merge(&local, remote.as_array().unwrap());
        assert_eq!(out["added"]["a"]["tot"], json!(20));
        assert_eq!(out["added"]["a"]["mch"], json!("M2"));
        assert_eq!(out["added"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn hist_merge_same_day_keeps_local() {
        let mut local = Map::new();
        local.insert("u1".into(), json!([[1000, 500]]));
        let remote = json!([
            {"uid": "u1", "ts": 2000, "remaining": 300},
            {"uid": "u1", "ts": 90000000, "remaining": 100}
        ]);
        let out = plan_hist_merge(&local, remote.as_array().unwrap());
        assert_eq!(out["added"].as_i64(), Some(1)); // 同一天保留本地，另一天追加
        assert_eq!(num(out["hist"]["u1"][1].get(1)), 100.0);
    }

    #[test]
    fn acct_merge_keeps_local_login() {
        let local =
            json!([{"uid": "u1", "remaining": 100, "updatedAt": 1000, "login": {"app": "local"}}]);
        let remote =
            json!([{"uid": "u1", "remaining": 200, "official_updated_at": 2000, "name": "N"}]);
        let out = plan_acct_merge(local.as_array().unwrap(), remote.as_array().unwrap());
        assert_eq!(num(out["acct"][0].get("remaining")), 200.0);
        assert_eq!(out["acct"][0]["login"]["app"], json!("local"));
    }
}
