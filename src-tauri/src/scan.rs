use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

const SOURCES: [(&str, &str); 2] = [("WorkBuddy", ".workbuddy"), ("CodeBuddyCLI", ".codebuddy")];

#[derive(Default)]
struct Request {
    id: String,
    turn: String,
    session: String,
    project: String,
    model: String,
    requested_model: String,
    tool: String,
    source: &'static str,
    ms: i64,
    anchor: i64,
    latency: i64,
    input: i64,
    output: i64,
    read: i64,
    creation: i64,
    total: i64,
}

#[derive(Default, Serialize)]
struct Turn {
    n: usize,
    #[serde(rename = "in")]
    input: i64,
    out: i64,
    cr: i64,
    cc: i64,
    tot: i64,
    t0: i64,
    t1: i64,
    m: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    rm: String,
    s: String,
    src: &'static str,
    p: String,
    lat: i64,
    latn: usize,
    d: Vec<(i64, String, i64, i64, i64, i64)>,
    #[serde(skip)]
    best: Option<i64>,
}

#[derive(Default, Serialize)]
pub struct Scan {
    t: BTreeMap<String, Turn>,
    ti: BTreeMap<String, String>,
    sources: Vec<&'static str>,
    files: usize,
    skipped: usize,
    reqs: usize,
}

type Titles = BTreeMap<String, String>;

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn first<'a>(values: &[&'a str]) -> &'a str {
    values
        .iter()
        .copied()
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

fn number(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|n| n as i64))
        .unwrap_or_default()
}

fn valid_latency(ms: i64, anchor: i64) -> i64 {
    let delta = ms.saturating_sub(anchor);
    if ms != 0 && anchor != 0 && delta > 500 && delta < 3_600_000 {
        delta
    } else {
        0
    }
}

fn date_ms(ms: i64) -> i64 {
    let normalized = if ms > 100_000_000_000 {
        ms
    } else {
        ms.saturating_mul(1000)
    };
    if normalized.unsigned_abs() <= 8_640_000_000_000_000 {
        normalized
    } else {
        0
    }
}

fn read_session(
    mut input: impl BufRead,
    source: &'static str,
    file: &Path,
    title_line: &Regex,
    anchor_line: &Regex,
) -> io::Result<(Vec<Request>, Titles)> {
    let mut requests = Vec::<Request>::new();
    let mut seen = HashMap::<String, usize>::new();
    let mut titles = Titles::new();
    let mut anchor = 0;
    let fallback_session = file.file_stem().unwrap_or_default().to_string_lossy();
    let fallback_project = file
        .parent()
        .and_then(Path::file_name)
        .unwrap_or_default()
        .to_string_lossy();
    let mut bytes = Vec::new();
    while input.read_until(b'\n', &mut bytes)? != 0 {
        let line = String::from_utf8_lossy(&bytes);
        let raw = line.strip_prefix('\u{feff}').unwrap_or(&line);
        if title_line.is_match(raw) {
            if let Ok(row) = serde_json::from_str::<Value>(raw) {
                let (session, title) = (text(&row["sessionId"]), text(&row["aiTitle"]));
                if !session.is_empty() && !title.is_empty() {
                    titles
                        .entry(session.to_owned())
                        .or_insert_with(|| title.to_owned());
                }
            }
        } else if !raw.contains("\"usage\"") && !raw.contains("\"tokenDelta\"") {
            if raw.contains("\"function_call_result\"") || raw.contains("\"role\":\"user\"") {
                let prefix = raw
                    .trim()
                    .char_indices()
                    .nth(300)
                    .map_or(raw.trim(), |(i, _)| &raw.trim()[..i]);
                if let Some(ms) = anchor_line.captures(prefix).and_then(|v| v[1].parse().ok()) {
                    anchor = ms;
                }
            }
        } else if let Ok(row) = serde_json::from_str::<Value>(raw) {
            let message = &row["message"];
            let usage = &message["usage"];
            if row["type"] != "turn-metrics" && usage.is_object() {
                let provider = &row["providerData"];
                let ms = number(&row["timestamp"]);
                let id = first(&[
                    text(&provider["messageId"]),
                    text(&message["id"]),
                    text(&row["id"]),
                ]);
                if let Some(&index) = seen.get(id) {
                    let request = &mut requests[index];
                    if ms != 0 && ms > request.ms {
                        request.ms = ms;
                        request.latency = valid_latency(ms, request.anchor);
                    }
                } else {
                    let (input, output) = (
                        number(&usage["input_tokens"]),
                        number(&usage["output_tokens"]),
                    );
                    let total = number(&usage["total_tokens"]);
                    if !id.is_empty() {
                        seen.insert(id.to_owned(), requests.len());
                    }
                    requests.push(Request {
                        id: id.to_owned(),
                        turn: text(&provider["conversationRequestId"])
                            .trim()
                            .to_lowercase(),
                        session: first(&[text(&row["sessionId"]), &fallback_session]).to_owned(),
                        project: first(&[text(&row["cwd"]), &fallback_project]).to_owned(),
                        model: first(&[
                            text(&provider["model"]),
                            text(&message["model"]),
                            "unknown",
                        ])
                        .to_owned(),
                        requested_model: text(&provider["requestModelId"]).to_owned(),
                        tool: text(&row["name"]).to_owned(),
                        source,
                        ms,
                        anchor,
                        latency: valid_latency(ms, anchor),
                        input,
                        output,
                        read: number(&usage["cache_read_input_tokens"]),
                        creation: number(&usage["cache_creation_input_tokens"]),
                        total: if total == 0 {
                            input.saturating_add(output)
                        } else {
                            total
                        },
                    });
                    if ms != 0 {
                        anchor = ms;
                    }
                }
            }
        }
        bytes.clear();
    }
    Ok((requests, titles))
}

fn session_files(dir: &Path, files: &mut Vec<PathBuf>, skipped: &mut usize) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                *skipped += 1;
            }
            return;
        }
    };
    let mut entries = entries
        .filter_map(|entry| entry.map_err(|_| *skipped += 1).ok())
        .collect::<Vec<_>>();
    // 固定顺序，使重复请求和同分模型的取舍不受文件处理完成顺序影响。
    entries.sort_unstable_by_key(|entry| entry.file_name());
    for entry in entries {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => session_files(&entry.path(), files, skipped),
            Ok(kind)
                if kind.is_file() && entry.path().extension().is_some_and(|e| e == "jsonl") =>
            {
                files.push(entry.path())
            }
            Ok(_) => (),
            Err(_) => *skipped += 1,
        }
    }
}

fn aggregate(mut requests: Vec<Request>, mut titles: Titles, scan: &mut Scan) {
    scan.reqs = requests.len();
    requests.sort_by_key(|r| date_ms(r.ms));
    let mut active_sessions = HashSet::new();
    for r in requests {
        if !scan.sources.contains(&r.source) {
            scan.sources.push(r.source);
        }
        if r.turn.is_empty() {
            continue;
        }
        let ms = date_ms(r.ms);
        let t = scan.t.entry(r.turn).or_insert_with(|| {
            active_sessions.insert(r.session.clone());
            Turn {
                s: r.session,
                src: r.source,
                p: r.project,
                ..Turn::default()
            }
        });
        t.n += 1;
        t.input = t.input.saturating_add(r.input);
        t.out = t.out.saturating_add(r.output);
        t.cr = t.cr.saturating_add(r.read);
        t.cc = t.cc.saturating_add(r.creation);
        t.tot = t.tot.saturating_add(r.total);
        if r.latency > 0 {
            t.lat = t.lat.saturating_add(r.latency);
            t.latn += 1;
        }
        if ms != 0 && (t.t0 == 0 || ms < t.t0) {
            t.t0 = ms;
        }
        t.t1 = t.t1.max(ms);
        if t.best.is_none_or(|best| r.total > best) {
            t.best = Some(r.total);
            t.m = r.model;
            t.rm = r.requested_model;
        }
        t.d.push((ms, r.tool, r.input, r.output, r.read, r.latency));
    }
    titles.retain(|session, _| active_sessions.contains(session));
    scan.ti = titles;
}

pub fn scan_home(home: &Path) -> Scan {
    scan_selected(home, |_| true)
}

fn scan_selected(home: &Path, include: impl Fn(&Path) -> bool) -> Scan {
    let mut scan = Scan::default();
    let mut requests = Vec::new();
    let mut titles = Titles::new();
    let title_line =
        Regex::new(r#"^\{(?:"id":"[^"]*",)?"timestamp":[0-9]+,"type":"ai-title""#).unwrap();
    let anchor_line = Regex::new(r#""timestamp":\s*([0-9]+)"#).unwrap();
    for (source, directory) in SOURCES {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        session_files(
            &home.join(directory).join("projects"),
            &mut files,
            &mut scan.skipped,
        );
        for file in files.into_iter().filter(|file| include(file)) {
            match File::open(&file).and_then(|f| {
                read_session(BufReader::new(f), source, &file, &title_line, &anchor_line)
            }) {
                Ok((rows, names)) => {
                    scan.files += 1;
                    requests.extend(rows.into_iter().filter_map(|mut row| {
                        let id = std::mem::take(&mut row.id);
                        (id.is_empty() || seen.insert((row.session.clone(), id))).then_some(row)
                    }));
                    for (session, name) in names {
                        titles.entry(session).or_insert(name);
                    }
                }
                Err(_) => scan.skipped += 1,
            }
        }
    }
    aggregate(requests, titles, &mut scan);
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_fragments_and_turn_totals_follow_legacy_rules() {
        let fixture = concat!(
            "\u{feff}{\"timestamp\":1700000000000,\"type\":\"ai-title\",\"sessionId\":\"s\",\"aiTitle\":\"标题\"}\r\n",
            "{\"timestamp\":1700000000000,\"message\":{\"role\":\"user\"}}\n",
            "坏行 \"usage\"\n",
            "{\"timestamp\":1700000001000,\"sessionId\":\"s\",\"providerData\":{\"messageId\":\"a\",\"conversationRequestId\":\" R \",\"model\":\"small\"},\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"cache_read_input_tokens\":5}}}\n",
            "{\"timestamp\":1700000002000,\"providerData\":{\"messageId\":\"a\"},\"message\":{\"usage\":{\"input_tokens\":999}}}\n",
            "{\"timestamp\":1700000003000,\"type\":\"function_call_result\"}\n",
            "{\"timestamp\":1700000003800,\"sessionId\":\"s\",\"name\":\"tool\",\"providerData\":{\"messageId\":\"b\",\"conversationRequestId\":\"r\",\"requestModelId\":\"custom-local:m\"},\"message\":{\"model\":\"larger\",\"usage\":{\"input_tokens\":20,\"output_tokens\":3,\"cache_creation_input_tokens\":2}}}\n",
            "{\"timestamp\":1700000003801,\"type\":\"turn-metrics\",\"tokenDelta\":50}\n"
        );
        let title =
            Regex::new(r#"^\{(?:"id":"[^"]*",)?"timestamp":[0-9]+,"type":"ai-title""#).unwrap();
        let anchor = Regex::new(r#""timestamp":\s*([0-9]+)"#).unwrap();
        let (rows, titles) = read_session(
            fixture.as_bytes(),
            "WorkBuddy",
            Path::new("proj/s.jsonl"),
            &title,
            &anchor,
        )
        .unwrap();
        let mut scanned = Scan::default();
        aggregate(rows, titles, &mut scanned);
        let scanned = serde_json::to_value(scanned).unwrap();
        assert_eq!(scanned["ti"], json!({"s":"标题"}));
        assert_eq!(
            scanned["t"]["r"],
            json!({
                "n":2,"in":30,"out":5,"cr":5,"cc":2,"tot":35,"t0":1700000002000_i64,"t1":1700000003800_i64,
                "m":"larger","rm":"custom-local:m","s":"s","src":"WorkBuddy","p":"proj","lat":2800,"latn":2,
                "d":[[1700000002000_i64,"",10,2,5,2000],[1700000003800_i64,"tool",20,3,0,800]]
            })
        );
    }

    #[test]
    fn agrees_with_node_scan_when_supplied() {
        let Some(expected) = std::env::var_os("BUDDYTOKEN_TEST_SCAN") else {
            return;
        };
        let home = std::env::home_dir().unwrap();
        let expected: Value = serde_json::from_reader(File::open(expected).unwrap()).unwrap();
        let cutoff_ms = expected["cutoffMs"].as_u64().expect("缺少对账截止时间");
        let cutoff = std::time::UNIX_EPOCH + std::time::Duration::from_millis(cutoff_ms);
        let actual = serde_json::to_value(scan_selected(&home, |path| {
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified < cutoff)
        }))
        .unwrap();
        // 文件/请求数会随会话在两次扫描之间继续写入而波动，只做信息输出。
        // 真正要守住的是回合数据 t 与标题 ti 逐字段一致。
        for field in ["files", "skipped", "reqs", "sources"] {
            eprintln!(
                "参考计数 {field}：Rust {}，Node {}",
                actual[field], expected[field]
            );
        }
        for field in ["t", "ti"] {
            let a = actual[field].as_object().unwrap();
            let b = expected[field].as_object().unwrap();
            let differences = a.iter().filter(|(k, v)| b.get(*k) != Some(*v)).count();
            if differences != 0 {
                let counts = [
                    "n", "in", "out", "cr", "cc", "tot", "t0", "t1", "m", "rm", "s", "src", "p",
                    "lat", "latn", "d",
                ]
                .map(|key| {
                    (
                        key,
                        a.iter()
                            .filter(|(k, v)| b.get(*k).is_some_and(|old| old[key] != v[key]))
                            .count(),
                    )
                });
                eprintln!("字段差异条数：{counts:?}");
            }
            assert!(
                a.len() == b.len() && differences == 0,
                "{field} 不一致：Rust {}，Node {}，差异 {differences}",
                a.len(),
                b.len()
            );
        }
        println!(
            "逐回合对账：{} 个文件，{} 次请求，{} 个回合",
            actual["files"],
            actual["reqs"],
            actual["t"].as_object().unwrap().len()
        );
    }
}
