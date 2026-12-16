//! Read captured responses, without issuing new HTTP requests.

use super::cdp::{Cdp, NetEntry};
use super::{T_CALL, WebDriver};
use crate::config::Config;
use base64::Engine as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const LIMIT: usize = 8_000;

fn permitted(e: &NetEntry, tab: Option<&str>, cfg: &Config) -> bool {
    let host = crate::net::host_of(&e.url).or_else(|| {
        let rest = e.url.strip_prefix("wss://").or_else(|| e.url.strip_prefix("ws://"))?;
        crate::net::host_of(&format!("https://{rest}"))
    });
    host.is_some_and(|host| cfg.host_allowed(&host, tab)
        || (e.method.eq_ignore_ascii_case("get") && matches!(e.kind.to_ascii_lowercase().as_str(),
            "script" | "stylesheet" | "font" | "manifest" | "other")))
}

fn searchable(e: &NetEntry) -> bool {
    let mime = e.mime.to_ascii_lowercase();
    e.done && e.failed.is_none() && e.method.eq_ignore_ascii_case("get")
        && !matches!(e.kind.to_ascii_lowercase().as_str(), "image" | "media" | "font")
        && (mime.is_empty() || mime.starts_with("text/") || ["json", "javascript", "xml", "ecmascript"].iter().any(|s| mime.contains(s)))
}

fn needles(query: &str) -> Vec<String> {
    let mut terms = vec![String::new()];
    let mut chars = query.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '|' {
            terms.push(String::new());
        } else {
            let c = if c == '\\' && chars.peek() == Some(&'|') { chars.next().unwrap() } else { c };
            terms.last_mut().unwrap().extend(c.to_lowercase());
        }
    }
    terms.retain(|t| !t.is_empty());
    terms
}

fn snippets(body: &str, terms: &[String], deadline: Option<Instant>) -> String {
    let folded = body.to_lowercase();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut used = 0;
    let mut off = 0;
    for (i, c) in body.chars().enumerate() {
        if i % 4096 == 0 && (crate::workers::is_cancelled() || deadline.is_some_and(|t| Instant::now() >= t)) {
            break;
        }
        let tail = &folded[off..];
        off += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        if let Some(term) = terms.iter().find(|t| tail.starts_with(t.as_str())) {
            let start = i.saturating_sub(140);
            let end = i + term.chars().count() + 140;
            if let Some((_, last)) = spans.last_mut() && *last >= start {
                used += end.saturating_sub(*last);
                *last = end.max(*last);
            } else {
                spans.push((start, end));
                used += end - start;
            }
            if used >= LIMIT { break; }
        }
    }
    let mut chars = body.chars();
    let mut prev = 0;
    let mut out = String::new();
    for (start, end) in spans {
        let snippet: String = chars.by_ref().skip(start - prev).take((end - start).min(LIMIT)).collect();
        out.push_str(&format!("  @{start}: {snippet}\n"));
        prev = end;
    }
    out
}

fn json_path(filter: &str) -> Option<&str> {
    let (kind, path) = filter.split_once(':').unwrap_or((filter, ""));
    kind.eq_ignore_ascii_case("json").then_some(path.trim())
}

fn extract_json(body: &str, path: &str) -> Result<String, String> {
    let select = |mut v: Value| -> Option<Value> {
        if !path.is_empty() {
            for part in path.split('.') {
                v = match &mut v {
                    Value::Object(map) => map.remove(part)?,
                    Value::Array(a) => a.get_mut(part.parse::<usize>().ok()?)?.take(),
                    _ => return None,
                };
            }
        }
        Some(v)
    };
    let missing = || format!("JSON path '{path}' not found");
    let value = match serde_json::from_str::<Value>(body.trim_start_matches('\u{feff}')) {
        Ok(v) => select(v).ok_or_else(missing)?,
        Err(_) => {
            // SSE data fields can span several lines. WS frames and NDJSON are JSON streams.
            let mut selected = Vec::new();
            let mut parsed = false;
            let mut push = |v| {
                parsed = true;
                if let Some(item) = select(v) { selected.push(item); }
            };
            if body.lines().any(|line| line.starts_with("data:")) {
                let mut event = String::new();
                for line in body.lines().chain([""]) {
                    if let Some(data) = line.strip_prefix("data:") {
                        event.push_str(data);
                        event.push('\n');
                    } else if line.is_empty() && !event.is_empty() {
                        if let Ok(v) = serde_json::from_str(&event) { push(v); }
                        event.clear();
                    }
                }
            } else {
                // A frame may itself contain formatted JSON with line breaks.
                let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
                while let Some(value) = stream.next() {
                    match value {
                        Ok(v) => push(v),
                        Err(_) => {
                            // A non-JSON keepalive should not hide later messages.
                            for line in body[stream.byte_offset()..].lines() {
                                if let Ok(v) = serde_json::from_str(line) { push(v); }
                            }
                            break;
                        }
                    }
                }
            }
            if !parsed { return Err("no valid JSON payload".into()); }
            if selected.is_empty() { return Err(missing()); }
            Value::Array(selected)
        }
    };
    let out = value.to_string();
    if out.chars().count() > 20000 {
        let shape = match &value {
            Value::Object(m) => {
                let keys: Vec<&str> = m.keys().take(12).map(String::as_str).collect();
                format!("keys: [{}]", keys.join(", "))
            }
            Value::Array(a) => format!("array of {} items", a.len()),
            _ => "scalar".into(),
        };
        return Err(format!("JSON exceeds 20000 characters ({shape}), narrow json:<path>"));
    }
    Ok(out)
}

pub(crate) fn display(e: &NetEntry, body: &str, filter: &str, tab: Option<&str>, cfg: &Config) -> Result<String, String> {
    if !permitted(e, tab, cfg) {
        return Err(format!("#{} {} outside net_allowlist", e.n, e.url));
    }
    let full = filter.eq_ignore_ascii_case("full");
    let title = format!("#{} {}", e.n, e.url);
    if let Some(path) = json_path(filter) {
        return extract_json(body, path).map(|v| format!("{title}\n{v}")).map_err(|e| format!("{title}\n{e}"));
    }
    if !filter.is_empty() && !full {
        let hits = snippets(body, &needles(filter), None);
        let result = if hits.is_empty() {
            format!("{title}\n(0 matches for '{filter}' in {} chars)", body.chars().count())
        } else {
            format!("{title}:\n{hits}")
        };
        return Ok(result.chars().take(LIMIT).collect());
    }
    let cap = if full { 20_000 } else { 6_000 };
    let mut out: String = body.chars().take(cap).collect();
    if body.chars().nth(cap).is_some() {
        let hint = if full { "" } else { "; pass filter=\"full\" for up to 20000" };
        out.push_str(&format!("\n(clipped at {cap} chars{hint})"));
    }
    Ok(format!("{title}\n{out}"))
}

fn decode_body(mut r: Value) -> Result<String, String> {
    let Some(Value::String(body)) = r.get_mut("body").map(Value::take) else {
        return Err("missing response body".into());
    };
    if r["base64Encoded"].as_bool() == Some(true) {
        let bytes = base64::engine::general_purpose::STANDARD.decode(body).map_err(|e| e.to_string())?;
        Ok(String::from_utf8(bytes).unwrap_or_else(|e| format!("(binary, {} bytes)", e.as_bytes().len())))
    } else { Ok(body) }
}

fn read(cdp: &Cdp, sid: &str, e: &NetEntry, timeout: Duration) -> Result<String, String> {
    if e.kind == "WebSocket" || (!e.done && !e.body_chunks.is_empty()) {
        return Ok(e.body_chunks.clone());
    }
    let n = e.n;
    match cdp.call_unless(Some(sid), "Network.getResponseBody", json!({"requestId": e.request_id}), timeout, crate::workers::is_cancelled) {
        Ok(Some(r)) => decode_body(r),
        Ok(None) => Err("request cancelled".into()),
        Err(_) if !e.body_chunks.is_empty() => Ok(e.body_chunks.clone()),
        Err(_) if !e.done => Err(format!("request #{n} is still streaming ({}B received so far); wait until it finishes before calling net get", e.size)),
        Err(err) if err.contains("No data found") => Err(format!("Chrome did not retain the response body for #{n} (streaming response or buffer evicted)")),
        Err(err) => Err(err),
    }
}

impl WebDriver {
    pub(super) fn captured_body(&self, handle: &str, n: u64) -> Result<(NetEntry, String), String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        let entry = {
            let d = ps.data.lock().unwrap();
            let e = d.net.iter().find(|e| e.n == n).ok_or_else(|| format!("no request #{n}; net list shows recent ones"))?;
            if d.net.iter().any(|other| other.n > n && other.request_id == e.request_id) {
                return Err("redirected request; use the final request number".into());
            }
            e.clone()
        };
        let body = read(&cdp, &sid, &entry, T_CALL)?;
        Ok((entry, body))
    }

    pub(super) fn grep(&self, handle: &str, query: &str, tab: Option<&str>, cfg: &Config) -> Result<String, String> {
        let until = Instant::now() + Duration::from_secs(4);
        let (cdp, sid, ps) = self.attach(handle)?;
        let entries = {
            let d = ps.data.lock().unwrap();
            let mut seen = std::collections::HashSet::new();
            let json = json_path(query).is_some();
            d.net.iter().rev().filter(|e| {
                let payload = !e.body_chunks.is_empty() ||
                    (json && matches!(e.kind.as_str(), "Fetch" | "XHR" | "Document") && e.done && e.failed.is_none());
                seen.insert(&e.request_id) && (searchable(e) || payload) && permitted(e, tab, cfg)
            })
                .take(40).cloned().collect::<Vec<_>>()
        };
        search(entries, query, until, |e, left| read(&cdp, &sid, e, left))
    }
}

fn search(entries: Vec<NetEntry>, query: &str, until: Instant, mut get: impl FnMut(&NetEntry, Duration) -> Result<String, String>) -> Result<String, String> {
    let terms = needles(query);
    if terms.is_empty() { return Err("get without n needs a search term".into()); }
    let (mut matched, mut inspected) = (0, 0);
    let mut out = String::new();
    for e in entries.into_iter().take(40) {
        if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
        let Some(left) = until.checked_duration_since(Instant::now()) else { break };
        let Ok(body) = get(&e, left) else { continue };
        inspected += 1;
        if let Some(path) = json_path(query) {
            if let Ok(value) = extract_json(&body, path) {
                let entry = format!("#{} {}\n{value}\n", e.n, e.url);
                if !out.is_empty() && out.len() + entry.len() > LIMIT { break; }
                out.push_str(&entry);
                matched += 1;
            }
            continue;
        }
        let hits = snippets(&body, &terms, Some(until));
        if !hits.is_empty() {
            matched += 1;
            out.push_str(&format!("#{} {}:\n{hits}", e.n, e.url));
            if out.chars().count() >= LIMIT { break; }
        }
    }
    if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
    let report = format!("matched in {matched} of {inspected} inspected responses:\n{out}");
    if json_path(query).is_some() { Ok(report) } else { Ok(report.chars().take(LIMIT).collect()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle() -> NetEntry {
        NetEntry { n: 9, url: "https://cdn.test/content".into(), method: "get".into(), kind: "Script".into(), done: true, ..Default::default() }
    }

    #[test]
    fn malformed_cdp_bodies_return_errors_without_panicking() {
        for bad in [json!([]), json!(false), json!(null), json!({}), json!({"body": 1})] {
            assert_eq!(decode_body(bad).unwrap_err(), "missing response body");
        }
        let encoded = |s: &str| decode_body(json!({"body": s, "base64Encoded": true}));
        assert!(encoded("!!!").is_err());
        assert_eq!(encoded("/w==").unwrap(), "(binary, 1 bytes)");
        assert_eq!(encoded("0K8=").unwrap(), "Я");
        assert_eq!(decode_body(json!({"body": ""})).unwrap(), "");
    }

    #[test]
    fn only_recorded_get_resources_expand_read_access() {
        let cfg = Config::default();
        let mut e = bundle();
        let tab = Some("site.test");
        assert!(!cfg.host_allowed("cdn.test", tab));
        for kind in ["Script", "Stylesheet", "Font", "manifest", "other"] {
            e.kind = kind.into();
            assert!(permitted(&e, tab, &cfg));
        }
        for kind in ["Document", "FETCH", "XHR", "EventSource", "WebSocket"] {
            e.kind = kind.into();
            assert!(!permitted(&e, tab, &cfg));
            assert!(display(&e, "{}", "json", tab, &cfg).unwrap_err().contains("net_allowlist"));
            assert!(permitted(&e, Some("cdn.test"), &cfg));
        }
        e.kind = "Image".into();
        assert!(!permitted(&e, tab, &cfg));
        assert!(!searchable(&e));
        e.kind = "XHR".into();
        e.method = "POST".into();
        assert!(!permitted(&e, tab, &cfg));
        assert!(permitted(&e, Some("cdn.test"), &cfg));
        e.url = "file:///C:/test".into();
        assert!(!permitted(&e, tab, &cfg));
    }

    #[test]
    fn search_is_unicode_aware_and_runs_before_truncation() {
        let body = format!("{}Максимальный Лимит{}x|y", "ё".repeat(25000), ".".repeat(500));
        let show = |f| display(&bundle(), &body, f, None, &Config::default()).unwrap();
        let hits = show(r"maximum|лимит|МАКСИМАЛЬНЫЙ|x\|y");
        assert!(hits.contains("@24860:") && hits.contains("Максимальный Лимит") && hits.contains("x|y"));
        assert_eq!(hits.matches('@').count(), 2);
        assert!(show("missing").contains("0 matches"));
        assert!(show("FULL").contains("clipped at 20000"));
        assert!(show("").contains("clipped at 6000"));
        assert!(show("ё").chars().count() <= LIMIT);
    }

    #[test]
    fn json_filters_keep_headers_handle_paths_and_skip_unmatched_stream_events() {
        let body = r#"{ "data": { "items": [ {"name":"ёж🚀"}, {"name":null} ] } }"#;
        let e = NetEntry { kind: "XHR".into(), ..bundle() };
        let cfg = Config::default();
        let show = |f| display(&e, body, f, Some("cdn.test"), &cfg);
        assert_eq!(show("json:data.items.0.name").unwrap(), "#9 https://cdn.test/content\n\"ёж🚀\"");
        assert_eq!(show("json:data.items.1.name").unwrap(), "#9 https://cdn.test/content\nnull");
        assert!(show("json:data.items.2").unwrap_err().contains("not found"));
        assert!(show("json").unwrap().ends_with(&serde_json::from_str::<Value>(body).unwrap().to_string()));
        for f in ["", "json", "full", "foo|bar"] {
            assert!(show(f).unwrap().starts_with("#9 https://cdn.test/content"));
            assert!(display(&e, body, f, Some("other.test"), &cfg).is_err());
        }
        let sse = "event: change\r\ndata: {\"id\":\r\ndata: 1}\r\n\r\ndata: {\"id\":2}\n\ndata: [DONE]\n";
        assert_eq!(extract_json(sse, "id").unwrap(), "[1,2]");
        assert_eq!(extract_json("{\"id\":1}\n{\"id\":2}\n", "id").unwrap(), "[1,2]");
        assert_eq!(extract_json("{\n\"id\":1\n}\n{\n\"id\":2\n}\n", "id").unwrap(), "[1,2]");
        assert!(extract_json("not json", "").is_err());
        let huge = format!(r#"{{"items":["{}"],"cursor":"abc"}}"#, "x".repeat(20_500));
        let huge_err = extract_json(&huge, "").unwrap_err();
        assert!(huge_err.contains("keys: [") && huge_err.contains("items") && huge_err.contains("cursor"), "{huge_err}");
        let report = search(vec![e], "json:data.items.0", Instant::now()+Duration::from_secs(2), |_, _| Ok(body.into())).unwrap();
        assert!(report.contains("#9 https://cdn.test/content\n{\"name\":\"ёж🚀\"}"));
    }

    #[test]
    fn bundle_scan_honors_count_time_and_cancellation() {
        let entries = vec![bundle(); 60];
        let run = |t| search(entries.clone(), "foo|bar", t, |_, _| Ok("BAR".into()));
        let later = Instant::now() + Duration::from_secs(4);
        assert!(run(later).unwrap().starts_with("matched in 40 of 40 inspected responses:\n#9"));
        assert!(run(Instant::now()).unwrap().contains("0 of 0"));
        let _ctx = crate::workers::install_call_context(std::sync::Arc::new(true.into()), "cancelled".into());
        assert!(run(later).unwrap_err().contains("cancelled"));
    }
}
