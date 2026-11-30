//! 官方账单与积分接口，等价移植 workbuddy-api.js 的只读部分。
//!
//! 严格遵守：账单在 workbuddy.cn、活动在 codebuddy.cn；账单响应里的 `input`
//! 正文在解析时即丢弃，只保留白名单字段；窗口 >30 天返回空需切分；单页
//! 3000 条从窗口起点取需按最新时间推进。

use std::{collections::HashMap, time::Duration};

use chrono::Datelike;
use serde_json::{json, Value};

use crate::account::Account;

const BASE: &str = "https://www.workbuddy.cn";
const ACTIVITY_BASE: &str = "https://www.codebuddy.cn";
const PATH_BILLING: &str = "/billing/meter/get-user-request-usage";
const PATH_RES_SUMMARY: &str = "/billing/meter/get-user-resource-summary";
const PATH_RES_PAID: &str = "/billing/meter/get-user-resource-paid-packages";
const PATH_RES_FREE: &str = "/billing/meter/get-user-resource-free-packages";
const PATH_REFRESH: &str = "/v2/plugin/auth/token/refresh";
const PATH_CHECKIN_STATUS: &str = "/v2/billing/meter/checkin-activity-status";
const PATH_CHECKIN_DO: &str = "/v2/billing/meter/daily-checkin";
const PATH_TRAVEL_CONFIG: &str = "/activity/growth/buddy/travel/config";
const PATH_TRAVEL_STATUS: &str = "/activity/growth/buddy/travel/status";
const PATH_TRAVEL_DEPART: &str = "/activity/growth/buddy/travel/depart";
const PATH_TRAVEL_CLAIM: &str = "/activity/growth/buddy/travel/claim";

const PAGE_SIZE: u32 = 3000;
const MAX_WINDOW_DAYS: i64 = 30;
const MAX_ROUNDS: usize = 100;
const BILLING_CONCURRENCY: usize = 4;

const PAID_PACKAGES: &[&str] = &[
    "TCACA_code_002_AkiJS3ZHF5",
    "TCACA_code_023_4xbGhMrE6q",
    "TCACA_code_026_BaESVICNoi",
    "TCACA_code_027_0FCGVA6vSa",
    "TCACA_code_009_0XmEQc2xOf",
    "TCACA_code_038_OhvqZtiPKr",
    "TCACA_code_003_FAnt7lcmRT",
    "TCACA_code_036_lupO5WgNdG",
];
const FREE_PACKAGES: &[&str] = &[
    "TCACA_code_008_cfWoLwvjU4",
    "TCACA_code_007_nzdH5h4Nl0",
    "TCACA_code_028_NtpWi0jzXs",
    "TCACA_code_029_6wCGEWquYy",
    "TCACA_code_030_BjSt89qTvr",
    "TCACA_code_001_PqouKr6QWV",
    "TCACA_code_006_DbXS0lrypC",
    "TCACA_code_035_ArVxJcGDsm",
    "TCACA_code_037_WxOD3MpI2o",
    "TCACA_code_039_KRcQj7wUat",
    "TCACA_code_040_mi9rCYg46x",
];

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn is_ok(v: &Value) -> bool {
    matches!(v.get("code").and_then(Value::as_i64), Some(0) | Some(200))
}

fn is_unauthorized(v: &Value) -> bool {
    matches!(
        v.get("code").and_then(Value::as_i64),
        Some(401) | Some(403) | Some(10085)
    )
}

fn err_msg(v: &Value, fallback: &str) -> String {
    v.get("msg")
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn fmt_local(ms: i64) -> String {
    // 用 UTC+8 挂钟时间，与服务端一致（本机时区固定 UTC+8）。
    let secs = ms / 1000;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400) + 8 * 3600;
    let day2 = days + rem / 86400;
    let rem = rem % 86400;
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let d = epoch + chrono::Duration::days(day2);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        d.year(),
        d.month(),
        d.day(),
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn headers(acct: &Account, base: &str, referer: &str) -> Vec<(String, String)> {
    vec![
        (
            "Authorization".into(),
            format!("Bearer {}", acct.access_token),
        ),
        ("X-User-Id".into(), acct.uid.clone()),
        ("X-Client-Platform".into(), "web".into()),
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("Content-Type".into(), "application/json".into()),
        ("Origin".into(), base.to_string()),
        ("Referer".into(), referer.to_string()),
    ]
}

async fn post_json(
    http: &reqwest::Client,
    acct: &Account,
    base: &str,
    path: &str,
    body: Value,
    referer: &str,
    extra: &[(&str, String)],
) -> Option<Value> {
    let url = format!("{}{}", base, path);
    let mut req = http
        .post(&url)
        .header("Authorization", format!("Bearer {}", acct.access_token))
        .header("X-User-Id", &acct.uid)
        .header("X-Client-Platform", "web")
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header("Origin", base)
        .header("Referer", referer)
        .json(&body);
    for (k, v) in extra {
        req = req.header(*k, v);
    }
    req.send().await.ok()?.json::<Value>().await.ok()
}

async fn refresh(http: &reqwest::Client, acct: &Account) -> Option<Account> {
    if acct.refresh_token.is_empty() {
        return None;
    }
    let url = format!("{}{}", BASE, PATH_REFRESH);
    let resp = http
        .post(&url)
        .header("Authorization", format!("Bearer {}", acct.access_token))
        .header("X-User-Id", &acct.uid)
        .header("X-Client-Platform", "web")
        .header("X-Refresh-Token", &acct.refresh_token)
        .header("X-Auth-Refresh-Source", "plugin")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .ok()?
        .json::<Value>()
        .await
        .ok()?;
    if !is_ok(&resp) {
        return None;
    }
    let data = &resp["data"];
    let token = data["accessToken"]
        .as_str()
        .or_else(|| data["access_token"].as_str())?;
    let mut out = acct.clone();
    out.access_token = token.to_string();
    if let Some(t) = data["refreshToken"]
        .as_str()
        .or_else(|| data["refresh_token"].as_str())
    {
        out.refresh_token = t.to_string();
    }
    if let Some(e) = data["expiresIn"].as_i64() {
        out.expires_at = chrono::Utc::now().timestamp_millis() + e * 1000;
    }
    Some(out)
}

/// 带一次 401 刷新重试的认证 POST（含同账号刷新去重）。
async fn authed_post(
    http: &reqwest::Client,
    acct: &Account,
    path: &str,
    body: Value,
) -> (Option<Value>, Account) {
    let referer = format!("{}/profile/plans-usage", BASE);
    let mut working = acct.clone();
    let mut json = post_json(http, &working, BASE, path, body.clone(), &referer, &[]).await;
    if json.as_ref().is_some_and(is_unauthorized) && !working.refresh_token.is_empty() {
        if let Some(fresh) = refresh(http, &working).await {
            working = fresh;
            json = post_json(http, &working, BASE, path, body, &referer, &[]).await;
        }
    }
    (json, working)
}

/// 解析账单页：只保留五个白名单字段，正文 input 不进入结构。
pub fn parse_billing_page(page: &Value) -> (Vec<Value>, i64) {
    let mut rows = Vec::new();
    let mut newest = 0i64;
    let Some(list) = page
        .get("data")
        .and_then(|d| d.get("data"))
        .and_then(Value::as_array)
    else {
        return (rows, newest);
    };
    let mut seen = HashMap::new();
    for r in list {
        let rid = r["requestId"]
            .as_str()
            .or_else(|| r["request_id"].as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if rid.is_empty() {
            continue;
        }
        let rtime = r["requestTime"]
            .as_str()
            .or_else(|| r["request_time"].as_str())
            .unwrap_or("")
            .to_string();
        let ts =
            chrono::NaiveDateTime::parse_from_str(&rtime.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S")
                .map(|d| d.and_utc().timestamp_millis() - 8 * 3600 * 1000)
                .unwrap_or(0);
        if ts > newest {
            newest = ts;
        }
        let key = format!("{}|{}", rid, rtime);
        if seen.insert(key, true).is_some() {
            continue;
        }
        rows.push(json!({
            "requestId": rid,
            "credit": num(r.get("credit")),
            "model": r["model"].as_str().unwrap_or(""),
            "client": r["client"].as_str().unwrap_or(""),
            "requestTime": rtime,
        }));
    }
    (rows, newest)
}

/// 拉一个账号一个窗口的账单，返回白名单行。
async fn fetch_billing(
    http: &reqwest::Client,
    acct: &Account,
    start: i64,
    end: i64,
) -> Result<Vec<Value>, String> {
    let mut working = acct.clone();
    let mut start_time = fmt_local(start);
    let end_time = fmt_local(end);
    let mut seen = HashMap::new();
    let mut rows = Vec::new();
    let mut rounds = 0;
    while rounds < MAX_ROUNDS {
        let body = json!({
            "startTime": start_time,
            "endTime": end_time,
            "pageNum": 1,
            "pageSize": PAGE_SIZE,
        });
        let (json, account) = authed_post(http, &working, PATH_BILLING, body).await;
        working = account;
        let Some(json) = json else {
            return Err("账单接口不可用".into());
        };
        if !is_ok(&json) {
            return Err(err_msg(&json, "账单接口不可用"));
        }
        let (page, newest) = parse_billing_page(&json);
        if page.is_empty() {
            break;
        }
        let mut added = 0;
        for row in page {
            let key = format!(
                "{}|{}",
                row["requestId"].as_str().unwrap_or(""),
                row["requestTime"].as_str().unwrap_or("")
            );
            if seen.insert(key, true).is_none() {
                added += 1;
                rows.push(row);
            }
        }
        if added == 0 || newest == 0 {
            break;
        }
        let next = fmt_local(newest);
        if next == start_time {
            break;
        }
        start_time = next;
        rounds += 1;
    }
    Ok(rows)
}

fn resource(raw: &Value, now: i64) -> Value {
    fn pick<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
        keys.iter().find_map(|k| v.get(*k).filter(|x| !x.is_null()))
    }
    let expire_raw = pick(
        raw,
        &[
            "DeductionEndTime",
            "deductionEndTime",
            "ExpiredTime",
            "expiredTime",
        ],
    );
    let cycle_raw = pick(raw, &["CycleEndTime", "cycleEndTime"]);
    let parse_time = |v: Option<&Value>| -> i64 {
        let Some(s) = v.and_then(Value::as_str) else {
            return 0;
        };
        if let Ok(n) = s.parse::<i64>() {
            return if n > 100_000_000_000 { n } else { n * 1000 };
        }
        chrono::NaiveDateTime::parse_from_str(&s.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S")
            .map(|d| d.and_utc().timestamp_millis() - 8 * 3600 * 1000)
            .unwrap_or(0)
    };
    let deduction = parse_time(expire_raw);
    let cycle = parse_time(cycle_raw);
    let expire_at = if deduction > 0 && (cycle == 0 || deduction - cycle <= 365 * 86400 * 1000) {
        deduction
    } else {
        cycle
    };
    let remaining = num(pick(
        raw,
        &["RemainingAmount", "remainingAmount", "RemainAmount"],
    ));
    let days = if expire_at > 0 {
        (expire_at - now) as f64 / 86400_000.0
    } else {
        f64::INFINITY
    };
    json!({
        "name": pick(raw, &["PackageName", "packageName", "Name", "name"]).and_then(Value::as_str).unwrap_or(""),
        "total": num(pick(raw, &["TotalAmount", "totalAmount", "Total"])),
        "remaining": remaining,
        "expireAt": if expire_at > 0 && days < 730.0 { json!(expire_at) } else { Value::Null },
        "expiringSoon": days >= 0.0 && days <= 7.0 && remaining > 0.0,
        "expired": days < 0.0 && remaining > 0.0,
    })
}

fn extract_list(v: &Value, key: &str) -> Vec<Value> {
    let candidates = [
        v.get("data").and_then(|d| d.get(key)),
        v.get("data")
            .and_then(|d| d.get("Data"))
            .and_then(|d| d.get(key)),
        v.get(key),
    ];
    for c in candidates {
        if let Some(list) = c.and_then(Value::as_array) {
            return list.clone();
        }
    }
    Vec::new()
}

/// 查一个账号的积分余额与套餐。
pub async fn fetch_credit(http: &reqwest::Client, acct: &Account) -> Value {
    let now = chrono::Utc::now().timestamp_millis();
    let day = chrono::Utc::now() + chrono::Duration::hours(8);
    let start = fmt_local(
        day.date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - 8 * 3600 * 1000,
    );
    let end = fmt_local(
        day.date_naive()
            .and_hms_opt(23, 59, 59)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - 8 * 3600 * 1000,
    );

    let (summary, mut working) = authed_post(http, acct, PATH_RES_SUMMARY, json!({})).await;
    let (paid, a2) = authed_post(
        http,
        &working,
        PATH_RES_PAID,
        json!({
            "PageNumber": 1, "PageSize": 200, "Status": [0, 3],
            "PackageCodes": PAID_PACKAGES, "NeedRenewInfo": true,
        }),
    )
    .await;
    working = a2;
    let (free, a3) = authed_post(
        http,
        &working,
        PATH_RES_FREE,
        json!({
            "PageNumber": 1, "PageSize": 200, "Status": [0, 3],
            "SlicePeriodStartTime": start, "SlicePeriodEndTime": end,
            "PackageCodes": FREE_PACKAGES,
        }),
    )
    .await;
    working = a3;

    let ok_summary = summary.as_ref().is_some_and(is_ok);
    let ok_paid = paid.as_ref().is_some_and(is_ok);
    let ok_free = free.as_ref().is_some_and(is_ok);
    if !ok_summary && !ok_paid && !ok_free {
        return json!({
            "ok": false, "uid": acct.uid, "name": acct.name,
            "error": "积分查询失败", "account": working,
        });
    }

    let mut resources = Vec::new();
    if let Some(s) = &summary {
        for r in extract_list(s, "Packages") {
            resources.push(resource(&r, now));
        }
    }
    if let Some(p) = &paid {
        for r in extract_list(p, "Accounts") {
            resources.push(resource(&r, now));
        }
    }
    if let Some(f) = &free {
        for r in extract_list(f, "Accounts") {
            resources.push(resource(&r, now));
        }
    }

    // 去重：同名套餐按剩余量取大（避免 summary/detail 重复计数）
    let mut merged: Vec<Value> = Vec::new();
    for r in resources {
        let name = r["name"].as_str().unwrap_or("");
        if let Some(existing) = merged.iter_mut().find(|x| x["name"].as_str() == Some(name)) {
            if num(r.get("remaining")) > num(existing.get("remaining")) {
                *existing = r;
            }
        } else {
            merged.push(r);
        }
    }

    let total: f64 = merged.iter().map(|r| num(r.get("total"))).sum();
    let remaining: f64 = merged.iter().map(|r| num(r.get("remaining"))).sum();
    let soonest = merged
        .iter()
        .filter(|r| num(r.get("remaining")) > 0.0 && !r["expireAt"].is_null())
        .map(|r| num(r.get("expireAt")) as i64)
        .min();
    let filtered: Vec<Value> = merged
        .into_iter()
        .filter(|r| num(r.get("remaining")) > 0.0)
        .collect();

    json!({
        "ok": true,
        "uid": acct.uid,
        "name": acct.name,
        "updatedAt": now,
        "total": total,
        "remaining": remaining,
        "used": (total - remaining).max(0.0),
        "soonestExpireAt": soonest,
        "expiringSoon": filtered.iter().any(|r| r["expiringSoon"].as_bool() == Some(true)),
        "expired": filtered.iter().any(|r| r["expired"].as_bool() == Some(true)),
        "resources": filtered,
        "account": working,
    })
}

pub async fn fetch_billing_all(
    http: &reqwest::Client,
    accounts: &[Account],
    since_ms: i64,
) -> (Vec<Value>, Vec<Value>) {
    let end = chrono::Utc::now().timestamp_millis();
    let results = futures_unordered(accounts, since_ms, end, http).await;
    let mut all = Vec::new();
    let mut errors = Vec::new();
    for (i, result) in results.into_iter().enumerate() {
        match result {
            Ok(rows) => {
                for row in rows {
                    let mut r = row;
                    r["uid"] = json!(accounts[i].uid);
                    r["account"] = json!(accounts[i].name);
                    all.push(r);
                }
            }
            Err(e) => errors.push(json!({
                "uid": accounts[i].uid, "account": accounts[i].name, "error": e,
            })),
        }
    }
    (all, errors)
}

async fn futures_unordered(
    accounts: &[Account],
    since: i64,
    end: i64,
    http: &reqwest::Client,
) -> Vec<Result<Vec<Value>, String>> {
    let mut out: Vec<Result<Vec<Value>, String>> = Vec::new();
    // 账号间串行、账号内窗口并发（用 tokio::task::JoinSet 保序回填）。
    for acct in accounts {
        let mut windows = Vec::new();
        let mut cursor = since;
        while cursor < end {
            let we = (cursor + MAX_WINDOW_DAYS * 86400 * 1000).min(end);
            windows.push((cursor, we));
            cursor = we + 1000;
        }
        let mut set = tokio::task::JoinSet::new();
        let mut next = 0;
        for _ in 0..BILLING_CONCURRENCY.min(windows.len().max(1)) {
            if next >= windows.len() {
                break;
            }
            let (ws, we) = windows[next];
            next += 1;
            let http = http.clone();
            let acct = acct.clone();
            set.spawn(async move { fetch_billing(&http, &acct, ws, we).await });
        }
        let mut results: Vec<Option<Vec<Value>>> = vec![None; windows.len()];
        // 简化：顺序消费，逐个补齐剩余窗口，保证行序稳定。
        let mut idx = 0;
        while let Some(joined) = set.join_next().await {
            if let Ok(res) = joined {
                results[idx] = res.ok();
            }
            idx += 1;
            if next < windows.len() {
                let (ws, we) = windows[next];
                next += 1;
                let http = http.clone();
                let acct = acct.clone();
                set.spawn(async move { fetch_billing(&http, &acct, ws, we).await });
            }
        }
        let mut rows = Vec::new();
        for r in results.into_iter().flatten() {
            rows.extend(r);
        }
        out.push(Ok(rows));
    }
    out
}

/// 活动请求（签到/旅行），401 刷新一次。
async fn activity_request(
    http: &reqwest::Client,
    acct: &Account,
    method: &str,
    path: &str,
    body: Value,
) -> (Option<Value>, Account) {
    let referer = format!("{}/profile/growth-center", ACTIVITY_BASE);
    async fn send(
        http: &reqwest::Client,
        a: &Account,
        method: &str,
        path: &str,
        body: &Value,
        referer: &str,
    ) -> Option<Value> {
        let url = format!("{}{}", ACTIVITY_BASE, path);
        let mut req = if method == "GET" {
            http.get(&url)
        } else {
            http.post(&url).json(body)
        };
        for (k, v) in headers(a, ACTIVITY_BASE, referer) {
            req = req.header(k, v);
        }
        req.send().await.ok()?.json::<Value>().await.ok()
    }
    let mut working = acct.clone();
    let mut json = send(http, &working, method, path, &body, &referer).await;
    if json.as_ref().is_some_and(is_unauthorized) && !working.refresh_token.is_empty() {
        if let Some(fresh) = refresh(http, &working).await {
            working = fresh;
            json = send(http, &working, method, path, &body, &referer).await;
        }
    }
    (json, working)
}

pub async fn checkin_status(http: &reqwest::Client, acct: &Account) -> Value {
    let (json, working) =
        activity_request(http, acct, "POST", PATH_CHECKIN_STATUS, json!({})).await;
    let Some(json) = json else {
        return json!({"ok": false, "uid": acct.uid, "error": "签到状态查询失败", "account": working});
    };
    if !is_ok(&json) {
        return json!({"ok": false, "uid": acct.uid, "error": err_msg(&json, "签到状态查询失败"), "account": working});
    }
    let d = &json["data"];
    json!({
        "ok": true, "uid": acct.uid, "name": acct.name,
        "active": d["active"].as_bool().unwrap_or(true),
        "checkedIn": d["today_checked_in"].as_bool() == Some(true) || d["todayCheckedIn"].as_bool() == Some(true),
        "streakDays": num(d.get("streak_days")) as i64,
        "dailyCredit": num(d.get("daily_credit")),
        "checkinDates": d["checkin_dates"].as_array().map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect::<Vec<_>>()).unwrap_or_default(),
        "account": working,
    })
}

pub async fn checkin(http: &reqwest::Client, acct: &Account) -> Value {
    let before = checkin_status(http, acct).await;
    if before["checkedIn"].as_bool() == Some(true) {
        return json!({"ok": true, "already": true, "uid": acct.uid, "name": acct.name, "message": "今日已签到"});
    }
    let (json, working) = activity_request(http, acct, "POST", PATH_CHECKIN_DO, json!({})).await;
    let Some(json) = json else {
        return json!({"ok": false, "uid": acct.uid, "error": "签到失败", "account": working});
    };
    let msg = err_msg(&json, "签到失败");
    if !is_ok(&json) && !msg.contains("已签到") && !msg.to_ascii_lowercase().contains("already")
    {
        return json!({"ok": false, "uid": acct.uid, "error": msg, "account": working});
    }
    let after = checkin_status(http, acct).await;
    json!({
        "ok": true, "uid": acct.uid, "name": acct.name,
        "streakDays": after["streakDays"].as_i64().unwrap_or(0),
        "message": if is_ok(&json) { "签到成功" } else { "今日已签到" },
    })
}

/// 旅行状态机：idle → traveling → arrived → claim。
pub async fn travel(http: &reqwest::Client, acct: &Account) -> Value {
    let (status, _) = activity_request(http, acct, "GET", PATH_TRAVEL_STATUS, json!({})).await;
    let Some(status) = status else {
        return json!({"ok": false, "uid": acct.uid, "error": "旅行状态查询失败"});
    };
    if !is_ok(&status) {
        return json!({"ok": false, "uid": acct.uid, "error": err_msg(&status, "旅行状态查询失败")});
    }
    let d = &status["data"];
    let state = d["state"].as_str().unwrap_or("").to_string();
    let record_id = num(d.get("record_id")) as i64;
    match state.as_str() {
        "arrived" => {
            let body = if record_id > 0 {
                json!({"record_id": record_id})
            } else {
                json!({})
            };
            let (r, _) = activity_request(http, acct, "POST", PATH_TRAVEL_CLAIM, body).await;
            let Some(r) = r else {
                return json!({"ok": false, "uid": acct.uid, "error": "领取失败"});
            };
            let msg = err_msg(&r, "领取失败");
            if !is_ok(&r) && !msg.contains("已领取") {
                return json!({"ok": false, "uid": acct.uid, "error": msg});
            }
            json!({"ok": true, "action": "claim", "state": "idle", "uid": acct.uid, "name": acct.name, "message": "奖励已领取"})
        }
        "traveling" => {
            let arrive = num(d.get("arrive_at")) as i64;
            let arrive = if arrive > 0 && arrive < 100_000_000_000 {
                arrive * 1000
            } else {
                arrive
            };
            json!({"ok": true, "action": "wait", "state": "traveling", "uid": acct.uid, "name": acct.name, "arriveAt": arrive})
        }
        "idle" => {
            let (cfg, _) = activity_request(http, acct, "GET", PATH_TRAVEL_CONFIG, json!({})).await;
            let loc = cfg
                .as_ref()
                .and_then(|c| c.get("data"))
                .and_then(|d| d.get("locations"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|l| l.get("id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if loc <= 0 {
                return json!({"ok": false, "uid": acct.uid, "error": "没有可用地点"});
            }
            let (r, _) = activity_request(
                http,
                acct,
                "POST",
                PATH_TRAVEL_DEPART,
                json!({"location_id": loc}),
            )
            .await;
            let Some(r) = r else {
                return json!({"ok": false, "uid": acct.uid, "error": "派发失败"});
            };
            let msg = err_msg(&r, "派发失败");
            if !is_ok(&r) && msg.to_ascii_lowercase().contains("daily limit") {
                return json!({"ok": true, "action": "limit", "state": "idle", "uid": acct.uid, "name": acct.name, "message": "今日旅行次数已用完"});
            }
            if !is_ok(&r) {
                return json!({"ok": false, "uid": acct.uid, "error": msg});
            }
            json!({"ok": true, "action": "depart", "state": "traveling", "uid": acct.uid, "name": acct.name, "message": "已派出"})
        }
        other => {
            json!({"ok": false, "uid": acct.uid, "error": format!("未知的旅行状态：{}", other)})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_page_whitelist_drops_input() {
        let page = json!({"code": 0, "data": {"data": [
            {"requestId": "r1", "credit": "1.5", "model": "m", "client": "cli", "requestTime": "2026-09-21 12:00:00", "input": "绝密正文"},
            {"requestId": "r1", "credit": 9, "model": "m", "client": "cli", "requestTime": "2026-09-21 12:00:00"},
            {"requestId": "", "credit": 1}
        ]}});
        let (rows, newest) = parse_billing_page(&page);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["credit"], json!(1.5));
        assert!(rows[0].get("input").is_none());
        assert!(newest > 0);
    }

    #[test]
    fn local_time_format() {
        assert_eq!(fmt_local(0), "1970-01-01 08:00:00");
    }
}
