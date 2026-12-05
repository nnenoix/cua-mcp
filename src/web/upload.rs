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
        // Chrome Native Messaging caps host->extension messages at 1 MB; base64 expands ~4/3 plus JSON overhead.
        let max_inject_bytes: usize = if matches!(self.mode, WebMode::LiveBridge) {
            700 * 1024
        } else {
            25 * 1024 * 1024
        };
        let mut total = 0usize;
        let mut payload = Vec::with_capacity(files.len());
        for path in files {
            let bytes = std::fs::read(path).map_err(|e| format!("read upload file '{path}': {e}"))?;
            total = total.saturating_add(bytes.len());
            if total > max_inject_bytes {
                return Err(if matches!(self.mode, WebMode::LiveBridge) {
                    format!(
                        "paste_file/drop_file total size exceeds {} KB limit on the Chrome extension bridge (Chrome Native Messaging 1 MB cap); use <input type=\"file\"> / file chooser or agent browser",
                        max_inject_bytes / 1024
                    )
                } else {
                    format!("paste_file/drop_file total size exceeds {} MB limit", max_inject_bytes / (1024 * 1024))
                });
            }
            let name = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let mime = mime_for_path(path);
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            payload.push(json!({"name": name, "mime": mime, "b64": b64}));
        }
        let js_fn = r#"function(files, isDrop) {
            const el = (this && this.nodeType === 1) ? this : (document.activeElement || document.body);
            if (!el) return 'no target element';
            const dt = new DataTransfer();
            for (const f of files) {
                const bin = atob(f.b64);
                const bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                dt.items.add(new File([bytes], f.name, { type: f.mime, lastModified: Date.now() }));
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
        if let Some(k) = into {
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
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": iso_oid}), Duration::from_secs(2));
            let bid = desc?["node"]["backendNodeId"].as_i64().ok_or("target element has no DOM node")?;
            let resolved = cdp.call(Some(&sid), "DOM.resolveNode", json!({"backendNodeId": bid}), T_CALL)?;
            let main_oid = resolved["object"]["objectId"].as_str().ok_or("could not resolve target in main world")?.to_string();
            let call_res = cdp.call(
                Some(&sid),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": main_oid,
                    "functionDeclaration": js_fn,
                    "arguments": [{"value": payload}, {"value": drop}],
                    "returnByValue": true
                }),
                T_CALL,
            );
            let _ = cdp.call(Some(&sid), "Runtime.releaseObject", json!({"objectId": main_oid}), Duration::from_secs(2));
            let out = call_res?;
            if let Some(ex) = out.get("exceptionDetails") {
                return Err(format!("file inject failed: {}", ex["exception"]["description"].as_str().unwrap_or("?")));
            }
            if out["result"]["value"].as_str() != Some("ok") {
                return Err(format!("file inject failed: {}", out["result"]["value"]));
            }
            return Ok(());
        }
        let expr = format!("({js_fn}).call(null, {}, {})", Value::Array(payload), if drop { "true" } else { "false" });
        let out = cdp.call(Some(&parent_sid), "Runtime.evaluate", json!({"expression": expr, "returnByValue": true}), T_CALL)?;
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
        let lower = s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase();
        const BLOCKED_SEGMENTS: &[&str] = &[
            r"\.ssh\",
            r"\.aws\",
            r"\.gnupg\",
            r"\.kube\",
            r"\google\chrome\user data\",
            r"\microsoft\edge\user data\",
            r"\bravesoftware\brave-browser\user data\",
        ];
        if BLOCKED_SEGMENTS.iter().any(|seg| lower.contains(seg)) {
            return Err(format!("refused to upload a file from a protected credential/browser-profile directory: {c}"));
        }
        // Strip Windows extended-length `\\?\` prefix so Chrome accepts the path cleanly.
        out.push(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    }
    Ok(out)
}
