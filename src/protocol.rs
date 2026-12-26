//! JSON-RPC 2.0 framing used by MCP.

use std::borrow::Cow;

use serde_json::{Value, json};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

/// Protocol versions this server speaks, newest first.
pub const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError { code, message: message.into() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    Response { id: Value, result: Result<Value, RpcError> },
}

/// Read one message. A refusal carries the id to answer with: null when it was not a request.
pub fn parse(message: &[u8]) -> Result<Incoming, (Value, RpcError)> {
    let text = String::from_utf8_lossy(message);
    let v: Value = serde_json::from_str(&text).map_err(|e| (Value::Null, RpcError::new(PARSE_ERROR, format!("parse error: {e}"))))?;
    let id = if v.get("method").is_some() { v["id"].clone() } else { Value::Null };
    if matches!(text, Cow::Owned(_)) {
        return Err((id, RpcError::new(PARSE_ERROR, "the message is not valid UTF-8")));
    }
    parse_value(v).map_err(|e| (id, e))
}

fn parse_value(v: Value) -> Result<Incoming, RpcError> {
    let Value::Object(mut m) = v else {
        return Err(RpcError::new(INVALID_REQUEST, "expected a JSON object (batches are not supported)"));
    };
    if m.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcError::new(INVALID_REQUEST, "jsonrpc must be \"2.0\""));
    }
    let id = m.remove("id");
    if let Some(method) = m.remove("method") {
        let Value::String(method) = method else {
            return Err(RpcError::new(INVALID_REQUEST, "method must be a string"));
        };
        let params = m.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) if !id.is_null() => Incoming::Request { id, method, params },
            _ => Incoming::Notification { method, params },
        });
    }
    let id = id.ok_or_else(|| RpcError::new(INVALID_REQUEST, "missing method and id"))?;
    if let Some(r) = m.remove("result") {
        return Ok(Incoming::Response { id, result: Ok(r) });
    }
    if let Some(e) = m.remove("error") {
        let code = e.get("code").and_then(Value::as_i64).unwrap_or(INTERNAL_ERROR);
        let message = e.get("message").and_then(Value::as_str).unwrap_or("error").to_string();
        return Ok(Incoming::Response { id, result: Err(RpcError { code, message }) });
    }
    Err(RpcError::new(INVALID_REQUEST, "response without result or error"))
}

pub fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn err(id: &Value, e: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}})
}

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// Pick the version to answer `initialize` with: the client's if we speak it, else our newest.
pub fn negotiate(client: Option<&str>) -> &'static str {
    client.and_then(|c| VERSIONS.iter().find(|v| **v == c).copied()).unwrap_or(VERSIONS[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Incoming, (Value, RpcError)> {
        super::parse(text.as_bytes())
    }

    #[test]
    fn classifies_messages() {
        assert!(matches!(parse(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#), Ok(Incoming::Request { .. })));
        assert!(matches!(
            parse(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Ok(Incoming::Notification { .. })
        ));
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":"a","result":{"action":"accept"}}"#).unwrap(),
            Incoming::Response { id: json!("a"), result: Ok(json!({"action":"accept"})) }
        );
        assert!(matches!(
            parse(r#"{"jsonrpc":"2.0","id":3,"error":{"code":-1,"message":"no"}}"#),
            Ok(Incoming::Response { result: Err(_), .. })
        ));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse("{").unwrap_err().1.code, PARSE_ERROR);
        assert_eq!(parse("[1]").unwrap_err().1.code, INVALID_REQUEST);
        assert_eq!(parse(r#"{"id":1,"method":"x"}"#).unwrap_err().1.code, INVALID_REQUEST);
    }

    #[test]
    fn a_refused_request_is_answered_under_its_own_id() {
        let refused = |m: &[u8]| super::parse(m).map_err(|(id, e)| (id, e.code)).unwrap_err();
        assert_eq!(refused(br#"{"id":1,"method":"x"}"#), (json!(1), INVALID_REQUEST));
        assert_eq!(refused(br#"{"jsonrpc":"2.0","id":"a","method":5}"#), (json!("a"), INVALID_REQUEST));
        assert_eq!(refused(br#"{"jsonrpc":"2.0","id":2,"method":5,"result":{}}"#), (json!(2), INVALID_REQUEST));
        assert_eq!(refused(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"x\",\"params\":\"\xcf\xf0\"}"), (json!(3), PARSE_ERROR));
        assert_eq!(refused(br#"{"jsonrpc":"2.0","id":4}"#), (Value::Null, INVALID_REQUEST), "a bad answer to us is no request of theirs");
    }

    #[test]
    fn negotiates_versions() {
        assert_eq!(negotiate(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate(Some("1999-01-01")), VERSIONS[0]);
        assert_eq!(negotiate(None), VERSIONS[0]);
    }
}
