//! File uploads: file inputs, intercepted file choosers, paste/drop DataTransfer injection, path checks.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::{T_CALL, WebDriver, WebMode, js_str, parse_frame_key};

impl WebDriver {
    /// Set file(s) on an `<input type="file">` via CDP `DOM.setFileInputFiles`, retrying once on
    /// stale execution context.
    pub(super) fn set_files(&self, target: &str, frame_id: Option<&str>, inner_key: &str, raw_paths: &str) -> Result<(), String> {
        let files = parse_upload_paths(raw_paths)?;
        let (cdp, parent_sid, ps) = self.attach(target)?;
        for attempt in 0..2 {
            let (sid, ctx) = match frame_id {
                Some(fid) => self.subframe_context(&cdp, &ps, fid)?,
                None => {
                    let c = self.context(&cdp, &parent_sid, &ps)?;
                    (parent_sid.clone(), c)
                }
            };
            let r = match cdp.call(
                Some(&sid),
                "Runtime.evaluate",
                json!({"expression": format!("__cua.el({})", js_str(inner_key)), "contextId": ctx, "returnByValue": false}),
                T_CALL,
            ) {
                Ok(r) => r,
                Err(e) if attempt == 0 && (e.contains("context") || e.contains("navigated")) => {
                    self.clear_context(&ps, frame_id, &sid);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(ex) = r.get("exceptionDetails") {
                let desc = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("error").to_string();
                if attempt == 0 && (desc.contains("__cua") || desc.contains("context")) {
                    self.clear_context(&ps, frame_id, &sid);
                    continue;
                }
                return Err(format!("file input lookup failed: {}", crate::model::clip(&desc, 200)));
            }
            let obj_id = r["result"]["objectId"].as_str().ok_or("file input element is gone")?.to_string();
            let res = cdp.call(Some(&sid), "DOM.setFileInputFiles", json!({"objectId": obj_id, "files": files}), T_CALL);
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": obj_id}), Duration::from_secs(2));
            return res.map(|_| ());
        }
        Err("file input is not responding".into())
    }

    pub(super) fn set_files_via_chooser(&self, target: &str, raw_paths: &str) -> Result<(), String> {
        let files = parse_upload_paths(raw_paths)?;
        let (cdp, sid, ps) = self.attach(target)?;
        let chooser = ps
            .data
            .lock()
            .unwrap()
            .file_chooser
            .take()
            .ok_or("no intercepted file chooser is open")?;
        let target_sid = chooser.session_id.as_deref().unwrap_or(&sid);
        cdp.call(
            Some(target_sid),
            "DOM.setFileInputFiles",
            json!({"backendNodeId": chooser.backend_node_id, "files": files}),
            T_CALL,
        )
        .map(|_| ())
    }

    pub(super) fn inject_files(&self, target: &str, into: Option<&str>, files: &[String], drop: bool) -> Result<(), String> {
        use base64::Engine as _;
        const MAX_INJECT_BYTES: usize = 25 * 1024 * 1024;
        // Chrome Native Messaging caps host->extension messages at 1 MB; chunk base64 payloads above
        // 512 KB into sequential staging calls so LiveBridge supports the full 25 MB limit too.
        const BRIDGE_SINGLE_LIMIT: usize = 512 * 1024;
        const BRIDGE_CHUNK_B64: usize = 480 * 1024;
        let mut total = 0usize;
        let mut encoded: Vec<(String, &'static str, String)> = Vec::with_capacity(files.len());
        for path in files {
            let bytes = std::fs::read(path).map_err(|e| format!("read upload file '{path}': {e}"))?;
            total = total.saturating_add(bytes.len());
            if total > MAX_INJECT_BYTES {
                return Err(format!("paste_file/drop_file total size exceeds {} MB limit", MAX_INJECT_BYTES / (1024 * 1024)));
            }
            let name = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let mime = mime_for_path(path);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            encoded.push((name, mime, b64));
        }
        let js_dispatch = r#"function(files, isDrop) {
            const el = (this && this.nodeType === 1) ? this : (document.activeElement || document.body);
            if (!el) return 'no target element';
            const dt = new DataTransfer();
            for (const f of files) {
                const chunks = Array.isArray(f.chunks) ? f.chunks : [f.b64];
                const parts = chunks.map((c) => {
                    const bin = atob(c);
                    const bytes = new Uint8Array(bin.length);
                    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                    return bytes;
                });
                dt.items.add(new File(parts, f.name, { type: f.mime, lastModified: Date.now() }));
            }
            if (isDrop) {
                for (const t of ['dragenter', 'dragover', 'drop']) {
                    const ev = new DragEvent(t, { bubbles: true, cancelable: true, composed: true, dataTransfer: dt });
                    el.dispatchEvent(ev);
                }
            } else {
                if (typeof el.focus === 'function') { try { el.focus({ preventScroll: true }); } catch (e) {} }
                const ev = new ClipboardEvent('paste', { bubbles: true, cancelable: true, composed: true, clipboardData: dt });
                el.dispatchEvent(ev);
            }
            return 'ok';
        }"#;
        let (cdp, parent_sid, ps) = self.attach(target)?;
        let (target_sid, main_oid) = if let Some(k) = into {
            self.hud_key(target, k, false, if drop { "перетаскивание файла" } else { "вставка файла" });
            let (frame_id, inner_key) = match parse_frame_key(k) {
                Some((fid, ik)) => (Some(fid), ik),
                None => (None, k),
            };
            let (sid, ctx) = match frame_id {
                Some(fid) => self.subframe_context(&cdp, &ps, fid)?,
                None => {
                    let c = self.context(&cdp, &parent_sid, &ps)?;
                    (parent_sid.clone(), c)
                }
            };
            let r = cdp.call(
                Some(&sid),
                "Runtime.evaluate",
                json!({"expression": format!("__cua.el({})", js_str(inner_key)), "contextId": ctx, "returnByValue": false}),
                T_CALL,
            )?;
            let iso_oid = r["result"]["objectId"].as_str().ok_or("target element is gone")?.to_string();
            let desc = cdp.call(Some(&sid), "DOM.describeNode", json!({"objectId": iso_oid}), T_CALL);
            let _ = cdp.send_pipelined(Some(&sid), "Runtime.releaseObject", json!({"objectId": iso_oid}));
            let bid = desc?["node"]["backendNodeId"].as_i64().ok_or("target element has no DOM node")?;
            let resolved = cdp.call(Some(&sid), "DOM.resolveNode", json!({"backendNodeId": bid}), T_CALL)?;
            let oid = resolved["object"]["objectId"].as_str().ok_or("could not resolve target in main world")?.to_string();
            (sid, Some(oid))
        } else {
            (parent_sid.clone(), None)
        };
        let use_chunked = matches!(self.mode, WebMode::LiveBridge(_)) && total > BRIDGE_SINGLE_LIMIT;
        let out = if use_chunked {
            // Stage chunks inside an anonymous remote array object (zero page-global footprint).
            let buf_res = cdp.call(Some(&target_sid), "Runtime.evaluate", json!({"expression": "([])", "returnByValue": false}), T_CALL);
            let buf_oid = match buf_res.as_ref().ok().and_then(|v| v["result"]["objectId"].as_str()) {
                Some(id) => id.to_string(),
                None => {
                    if let Some(oid) = main_oid {
                        let _ = cdp.send_pipelined(Some(&target_sid), "Runtime.releaseObject", json!({"objectId": oid}));
                    }
                    return Err("file inject failed: could not allocate staging buffer".into());
                }
            };
            let mut stage_err: Option<String> = None;
            'stage: for (fi, (name, mime, b64)) in encoded.iter().enumerate() {
                if let Err(e) = cdp.call(
                    Some(&target_sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": buf_oid,
                        "functionDeclaration": "function(n, m) { this.push({name: n, mime: m, chunks: []}); }",
                        "arguments": [{"value": name}, {"value": mime}],
                        "returnByValue": true
                    }),
                    T_CALL,
                ) {
                    stage_err = Some(e);
                    break 'stage;
                }
                for chunk in b64.as_bytes().chunks(BRIDGE_CHUNK_B64) {
                    let s = std::str::from_utf8(chunk).unwrap_or("");
                    if let Err(e) = cdp.call(
                        Some(&target_sid),
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": buf_oid,
                            "functionDeclaration": "function(i, c) { this[i].chunks.push(c); }",
                            "arguments": [{"value": fi}, {"value": s}],
                            "returnByValue": true
                        }),
                        T_CALL,
                    ) {
                        stage_err = Some(e);
                        break 'stage;
                    }
                }
            }
            let res = if let Some(e) = stage_err {
                Err(e)
            } else if let Some(ref oid) = main_oid {
                cdp.call(
                    Some(&target_sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": oid,
                        "functionDeclaration": js_dispatch,
                        "arguments": [{"objectId": buf_oid}, {"value": drop}],
                        "returnByValue": true
                    }),
                    T_CALL,
                )
            } else {
                cdp.call(
                    Some(&target_sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": buf_oid,
                        "functionDeclaration": format!("function(isDrop) {{ return ({js_dispatch}).call(null, this, isDrop); }}"),
                        "arguments": [{"value": drop}],
                        "returnByValue": true
                    }),
                    T_CALL,
                )
            };
            let _ = cdp.send_pipelined(Some(&target_sid), "Runtime.releaseObject", json!({"objectId": buf_oid}));
            if let Some(oid) = main_oid {
                let _ = cdp.send_pipelined(Some(&target_sid), "Runtime.releaseObject", json!({"objectId": oid}));
            }
            res?
        } else {
            let payload: Vec<Value> = encoded
                .into_iter()
                .map(|(name, mime, b64)| json!({"name": name, "mime": mime, "b64": b64}))
                .collect();
            let res = if let Some(ref oid) = main_oid {
                cdp.call(
                    Some(&target_sid),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": oid,
                        "functionDeclaration": js_dispatch,
                        "arguments": [{"value": payload}, {"value": drop}],
                        "returnByValue": true
                    }),
                    T_CALL,
                )
            } else {
                let expr = format!("({js_dispatch}).call(null, {}, {})", Value::Array(payload), if drop { "true" } else { "false" });
                cdp.call(Some(&target_sid), "Runtime.evaluate", json!({"expression": expr, "returnByValue": true}), T_CALL)
            };
            if let Some(oid) = main_oid {
                let _ = cdp.send_pipelined(Some(&target_sid), "Runtime.releaseObject", json!({"objectId": oid}));
            }
            res?
        };
        if let Some(ex) = out.get("exceptionDetails") {
            return Err(format!("file inject failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
        }
        if out["result"]["value"].as_str() != Some("ok") {
            return Err(format!("file inject failed: {}", out["result"]["value"]));
        }
        Ok(())
    }
}

fn mime_for_path(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("txt" | "log") => "text/plain",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Parse and strictly validate local file paths for `<input type="file">` upload:
/// requires absolute, non-UNC, existing regular files outside cua-mcp's own data directory.
pub(crate) fn parse_upload_paths(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("file upload needs at least one absolute local file path".into());
    }
    let single_is_valid_file = !trimmed.starts_with(r"\\")
        && !trimmed.starts_with("//")
        && Path::new(trimmed).is_absolute()
        && std::fs::metadata(trimmed).is_ok_and(|m| m.is_file());
    let candidates: Vec<&str> = if single_is_valid_file {
        vec![trimmed]
    } else if trimmed.contains('\n') {
        trimmed.lines().map(str::trim).filter(|s| !s.is_empty()).collect()
    } else if trimmed.contains(';') {
        trimmed.split(';').map(str::trim).filter(|s| !s.is_empty()).collect()
    } else {
        vec![trimmed]
    };
    if candidates.is_empty() {
        return Err("file upload needs at least one absolute local file path".into());
    }
    let data_root = std::fs::canonicalize(crate::config::data_dir_path()).ok();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        if c.starts_with(r"\\") || c.starts_with("//") {
            return Err(format!("UNC/network paths cannot be uploaded: {c}"));
        }
        let p = Path::new(c);
        if !p.is_absolute() {
            return Err(format!("upload path must be an absolute local file path: {c}"));
        }
        let meta = std::fs::metadata(p).map_err(|_| format!("upload file not found: {c}"))?;
        if !meta.is_file() {
            return Err(format!("upload path must be a regular file, not a directory: {c}"));
        }
        let abs = std::fs::canonicalize(p).map_err(|e| format!("upload file invalid ({c}): {e}"))?;
        let s = abs.to_string_lossy();
        if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\?\unc\") {
            return Err(format!("UNC/network paths cannot be uploaded: {c}"));
        }
        if let Some(root) = &data_root
            && abs.starts_with(root)
        {
            return Err("refused to upload a file inside cua-mcp's own data directory".into());
        }
        let lower = s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/").to_ascii_lowercase();
        const BLOCKED_SEGMENTS: &[&str] = &[
            "/.ssh/",
            "/.aws/",
            "/.azure/",
            "/.config/gcloud/",
            "/appdata/roaming/gcloud/",
            "/.local/share/keyrings/",
            "/library/keychains/",
            "/.gnupg/",
            "/.kube/",
            "/google/chrome/user data/",
            "/microsoft/edge/user data/",
            "/bravesoftware/brave-browser/user data/",
            "/mozilla/firefox/profiles/",
            "/microsoft/credentials/",
            "/microsoft/protect/",
            "/microsoft/vault/",
        ];
        let basename = lower.rsplit('/').next().unwrap_or_default();
        if basename == "passwords.json" || basename == ".env" || basename.starts_with(".env.") {
            return Err("refused access to a protected file".into());
        }
        if BLOCKED_SEGMENTS.iter().any(|seg| lower.contains(seg)) {
            return Err(format!("refused to upload a file from a protected credential/browser-profile directory: {c}"));
        }
        // Strip Windows extended-length `\\?\` prefix so Chrome accepts the path cleanly.
        out.push(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    }
    Ok(out)
}
