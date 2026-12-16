use super::{Kind, WebDriver};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn declaration(code: &str, body: bool) -> String {
    let source = if body { code.to_owned() } else { format!("return (\n{code}\n)") };
    format!(r#"async function() {{
        if (this !== document) throw new Error("document changed");
        const result = await (async () => {{
            {source}
        }})();
        const text = typeof result === "object" ? JSON.stringify(result) : String(result);
        return (text ?? "undefined").slice(0, 8000);
    }}"#)
}

fn document_id(root: &Value, kind: Kind, host: Option<&str>) -> Result<u64, String> {
    let url = root["documentURL"].as_str().unwrap_or_default();
    if kind != Kind::Tab && (host.is_none() || crate::net::host_of(url).as_deref() != host) {
        return Err("eval blocked: document host changed".into());
    }
    root["backendNodeId"].as_u64().ok_or_else(|| "missing document node".into())
}

impl WebDriver {
    pub(super) fn run_page_script(&self, handle: &str, code: &str, host: Option<&str>, timeout: Duration) -> Result<String, String> {
        let (cdp, sid, _) = self.attach(handle)?;
        let until = Instant::now() + timeout;
        let call = |method, params| {
            let left = until.checked_duration_since(Instant::now()).ok_or("eval timed out")?;
            cdp.call(Some(&sid), method, params, left)
        };
        // Bind the call to the approved document so navigation cannot redirect the script.
        let doc = call("DOM.getDocument", json!({"depth": 0}))?;
        let node = document_id(&doc["root"], self.kind(), host)?;
        let resolved = call("DOM.resolveNode", json!({"backendNodeId": node}))?;
        let object = resolved["object"]["objectId"].as_str().ok_or("missing page document")?;
        let run = |body| call("Runtime.callFunctionOn", json!({
            "objectId": object, "functionDeclaration": declaration(code, body),
            "awaitPromise": true, "returnByValue": true
        }));
        let body = code.contains("return ") || code.contains([';', '\n']);
        let result = match run(body) {
            Err(e) if !body && (e.contains("SyntaxError") || e.contains("Could not compile")) => run(true),
            result => result,
        };
        let _ = cdp.send_pipelined(Some(&sid), "Runtime.releaseObject", json!({"objectId": object}));
        let result = result?;
        if let Some(ex) = result.get("exceptionDetails") {
            let desc = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("JavaScript exception");
            return Err(crate::model::clip(desc, 1000));
        }
        Ok(result["result"]["value"].as_str().unwrap_or("undefined").chars().take(4000).collect())
    }
}

#[test]
fn live_eval_binds_to_the_approved_http_document() {
    for kind in [Kind::AppCdp, Kind::User] {
        for url in ["file:///tmp/test", "https://example.org.evil/", "data:text/html,test"] {
            assert!(document_id(&json!({"backendNodeId":1,"documentURL":url}), kind, Some("example.org")).is_err());
        }
        let doc = json!({"backendNodeId":1,"documentURL":"https://example.org/?q=a"});
        assert_eq!(document_id(&doc, kind, Some("example.org")), Ok(1));
        assert!(document_id(&doc, kind, None).is_err());
    }
    assert!(declaration("window.location.href", false).contains("return (\nwindow.location.href"));
    assert!(declaration("return 1;", true).contains("return 1;"));
}
