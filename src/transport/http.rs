//! MCP Streamable HTTP on 127.0.0.1 only, with a bearer token and Host/Origin checks
//! (DNS-rebinding and cross-site protection). Tool calls stream as SSE so the server can ask
//! the user (elicitation) in the middle of a call.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::engine::Engine;
use crate::master::MasterState;
use crate::protocol::{self, Incoming};
use crate::session::{Outbox, Session};

const MAX_HEADERS: usize = 64 << 10;
const MAX_BODY: usize = 4 << 20;
const MAX_CONNS: usize = 16;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(120);

pub fn token_path() -> std::path::PathBuf {
    crate::config::data_dir().join("http-token")
}

pub fn token() -> Result<String, String> {
    crate::security::persistent_secret(&token_path())
}

/// `m` is the reply (result or error) to the request with this id. Ids are compared as JSON
/// values: the number 1 and the string "1" are different requests.
fn answers(m: &Value, id: &Value) -> bool {
    &m["id"] == id && (m.get("result").is_some() || m.get("error").is_some())
}

#[derive(Default)]
struct HttpOut {
    waiters: Mutex<HashMap<String, Sender<Value>>>,
}

impl Outbox for HttpOut {
    fn send(&self, msg: Value) {
        let is_response = msg.get("id").is_some() && (msg.get("result").is_some() || msg.get("error").is_some());
        let w = self.waiters.lock().unwrap();
        if is_response {
            if let Some(tx) = w.get(&msg["id"].to_string()) {
                let _ = tx.send(msg);
            }
        } else {
            // Server-to-client requests (elicitation) go to every open call stream of this session.
            for tx in w.values() {
                let _ = tx.send(msg.clone());
            }
        }
    }
}

struct HttpSession {
    sess: Arc<Session>,
    out: Arc<HttpOut>,
    last: Mutex<Instant>,
}

/// A session without requests for this long is closed.
const SESSION_TTL: Duration = Duration::from_secs(3600);

pub struct Server {
    engine: Arc<Engine>,
    state: Arc<MasterState>,
    port: u16,
    token: String,
    sessions: Mutex<HashMap<String, Arc<HttpSession>>>,
    /// Requests read and not yet answered.
    in_flight: AtomicUsize,
    /// Open TCP connections (bounded to prevent local thread/socket exhaustion).
    active_conns: AtomicUsize,
}

/// Listen on 127.0.0.1:`port` on a thread of its own; None when HTTP cannot start.
pub fn start(engine: Arc<Engine>, state: Arc<MasterState>, port: u16) -> Option<Arc<Server>> {
    let token = match token() {
        Ok(t) => t,
        Err(e) => {
            crate::log!("http disabled: {e}");
            return None;
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            crate::log!("http disabled: bind 127.0.0.1:{port}: {e}");
            return None;
        }
    };
    crate::log!("http listening on 127.0.0.1:{port}");
    let srv = Arc::new(Server::new(engine, state, port, token));
    let s = srv.clone();
    std::thread::Builder::new().name("http".into()).spawn(move || s.accept(listener)).expect("spawn http");
    Some(srv)
}

/// Counts a request as in flight while it lives.
struct InFlight<'a>(&'a AtomicUsize);

impl<'a> InFlight<'a> {
    fn enter(n: &'a AtomicUsize) -> InFlight<'a> {
        n.fetch_add(1, Ordering::SeqCst);
        InFlight(n)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.get(k).map(String::as_str)
    }
}

/// A request that cannot be read: the status to answer with and why.
#[derive(Debug, PartialEq)]
struct Refusal {
    status: &'static str,
    why: String,
}

fn bad(why: impl Into<String>) -> Refusal {
    Refusal { status: "400 Bad Request", why: why.into() }
}

fn too_large() -> Refusal {
    Refusal { status: "413 Content Too Large", why: format!("body over {MAX_BODY} bytes") }
}

impl From<std::io::Error> for Refusal {
    fn from(e: std::io::Error) -> Refusal {
        bad(e.to_string())
    }
}

fn read_request(r: &mut impl BufRead) -> Result<Option<Request>, Refusal> {
    let line = read_line_within(r, MAX_HEADERS)?;
    if line.is_empty() {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        return Err(bad("request line too large or truncated"));
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or_else(|| bad("bad request line"))?.to_string();
    let path = parts.next().ok_or_else(|| bad("bad request line"))?.to_string();
    let mut headers = HashMap::new();
    let mut total = line.len();
    loop {
        let left = MAX_HEADERS.saturating_sub(total);
        if left == 0 {
            return Err(bad("headers too large or truncated"));
        }
        let h = read_line_within(r, left)?;
        total += h.len();
        if !h.ends_with('\n') || total > MAX_HEADERS {
            return Err(bad("headers too large or truncated"));
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body = match (headers.get("transfer-encoding"), headers.get("content-length")) {
        // Two framings on one keep-alive connection could split requests differently upstream.
        (Some(_), Some(_)) => return Err(bad("both Transfer-Encoding and Content-Length")),
        (Some(te), None) if te.eq_ignore_ascii_case("chunked") => read_chunked(r)?,
        (Some(te), None) => return Err(Refusal { status: "501 Not Implemented", why: format!("Transfer-Encoding {te}: only chunked is supported") }),
        (None, Some(len)) => {
            let len: usize = len.parse().map_err(|_| bad(format!("bad Content-Length {len:?}")))?;
            if len > MAX_BODY {
                return Err(too_large());
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body)?;
            body
        }
        (None, None) => Vec::new(),
    };
    Ok(Some(Request { method, path, headers, body }))
}

/// A line of at most `max` bytes; a longer one comes back cut, without its newline.
fn read_line_within(r: &mut impl BufRead, max: usize) -> Result<String, Refusal> {
    let mut line = String::new();
    r.by_ref().take(max as u64).read_line(&mut line)?;
    Ok(line)
}

/// A `Transfer-Encoding: chunked` body: hex size lines (extensions after ';' ignored), each
/// chunk's data and CRLF, a last chunk of size 0, then trailers up to an empty line.
fn read_chunked(r: &mut impl BufRead) -> Result<Vec<u8>, Refusal> {
    let mut body = Vec::new();
    loop {
        let line = read_line_within(r, MAX_HEADERS)?;
        if !line.ends_with('\n') {
            return Err(bad("chunk size line too long or truncated"));
        }
        let size = line.split(';').next().unwrap_or("").trim();
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad(format!("bad chunk size {size:?}")));
        }
        // Valid hex too big for usize is as absurd as one over the limit.
        let n = usize::from_str_radix(size, 16).ok().filter(|n| *n <= MAX_BODY - body.len()).ok_or_else(too_large)?;
        if n == 0 {
            break;
        }
        let start = body.len();
        body.resize(start + n, 0);
        r.read_exact(&mut body[start..])?;
        if !matches!(read_line_within(r, 2)?.as_str(), "\r\n" | "\n") {
            return Err(bad("chunk data longer than its size"));
        }
    }
    let mut total = 0;
    loop {
        let line = read_line_within(r, MAX_HEADERS + 1 - total)?;
        total += line.len();
        if !line.ends_with('\n') || total > MAX_HEADERS {
            return Err(bad("trailers too large or truncated"));
        }
        if line.trim_end().is_empty() {
            return Ok(body);
        }
    }
}

fn respond(w: &mut TcpStream, status: &str, ctype: &str, extra: &[(&str, String)], body: &[u8]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n", body.len());
    if !ctype.is_empty() {
        head.push_str(&format!("Content-Type: {ctype}\r\n"));
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut buf = Vec::with_capacity(head.len() + body.len());
    buf.extend_from_slice(head.as_bytes());
    buf.extend_from_slice(body);
    w.write_all(&buf)?;
    w.flush()
}

impl Server {
    fn new(engine: Arc<Engine>, state: Arc<MasterState>, port: u16, token: String) -> Server {
        Server {
            engine,
            state,
            port,
            token,
            sessions: Mutex::new(HashMap::new()),
            in_flight: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
        }
    }

    fn accept(self: Arc<Self>, listener: TcpListener) {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let prev = self.active_conns.fetch_add(1, Ordering::SeqCst);
            if prev >= MAX_CONNS {
                self.active_conns.fetch_sub(1, Ordering::SeqCst);
                let _ = respond(&mut stream, "503 Service Unavailable", "text/plain", &[], b"too many concurrent HTTP connections");
                continue;
            }
            let s = self.clone();
            if std::thread::Builder::new()
                .name("http-conn".into())
                .spawn(move || s.connection(stream))
                .is_err()
            {
                self.active_conns.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    /// Requests in flight and live sessions, after closing the sessions expired by `now`.
    pub fn load(&self, now: Instant) -> (usize, usize) {
        self.expire_sessions(now);
        (self.in_flight.load(Ordering::SeqCst), self.sessions.lock().unwrap().len())
    }

    fn connection(self: Arc<Self>, stream: TcpStream) {
        let _conn = InFlight::enter(&self.active_conns);
        // `accept()` already incremented `active_conns` before spawning; compensate so net count is +1.
        self.active_conns.fetch_sub(1, Ordering::SeqCst);
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(HEADER_READ_TIMEOUT));
        let Ok(mut w) = stream.try_clone() else { return };
        let mut r = BufReader::new(stream);
        loop {
            let req = match read_request(&mut r) {
                Ok(Some(req)) => req,
                Ok(None) => return,
                Err(e) => {
                    let _ = respond(&mut w, e.status, "text/plain", &[], e.why.as_bytes());
                    return;
                }
            };
            let _ = r.get_ref().set_read_timeout(Some(IDLE_READ_TIMEOUT));
            *self.state.last_activity.lock().unwrap() = Instant::now();
            // A client that asked to close waits for the end of the stream, not for a timeout.
            let close = req.header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
            let handled = {
                let _busy = InFlight::enter(&self.in_flight);
                self.handle(&req, &mut w)
            };
            match handled {
                Ok(true) if !close => continue,
                _ => return,
            }
        }
    }

    /// Ok(true) keeps the connection open.
    fn handle(&self, req: &Request, w: &mut TcpStream) -> std::io::Result<bool> {
        if let Err(why) = self.check_access(req) {
            crate::log!("http 403 {} {}: {why}", req.method, req.path);
            respond(w, "403 Forbidden", "text/plain", &[], why.as_bytes())?;
            return Ok(false);
        }
        let path = req.path.split('?').next().unwrap_or("");
        if path != "/mcp" && path != "/" {
            respond(w, "404 Not Found", "text/plain", &[], b"use /mcp")?;
            return Ok(true);
        }
        match req.method.as_str() {
            "POST" => self.post(req, w),
            "DELETE" => {
                if let Some(id) = req.header("mcp-session-id")
                    && let Some(s) = self.sessions.lock().unwrap().remove(id) {
                        s.sess.close();
                    }
                respond(w, "200 OK", "", &[], b"")?;
                Ok(true)
            }
            _ => {
                respond(w, "405 Method Not Allowed", "text/plain", &[("Allow", "POST, DELETE".into())], b"")?;
                Ok(true)
            }
        }
    }

    fn check_access(&self, req: &Request) -> Result<(), String> {
        let hosts = [format!("127.0.0.1:{}", self.port), format!("localhost:{}", self.port), format!("[::1]:{}", self.port)];
        match req.header("host") {
            Some(h) if hosts.iter().any(|a| a.eq_ignore_ascii_case(h)) => {}
            other => return Err(format!("bad Host {other:?}")),
        }
        if let Some(o) = req.header("origin") {
            let ok = hosts.iter().any(|a| o.eq_ignore_ascii_case(&format!("http://{a}")));
            if !ok {
                return Err(format!("foreign Origin {o}"));
            }
        }
        let auth = req.header("authorization").unwrap_or("");
        let given = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")).unwrap_or("");
        if !crate::security::same_secret(given.trim(), &self.token) {
            return Err("missing or wrong bearer token (cua-mcp token prints it)".into());
        }
        Ok(())
    }

    fn post(&self, req: &Request, w: &mut TcpStream) -> std::io::Result<bool> {
        let text = String::from_utf8_lossy(&req.body);
        let msg = match protocol::parse(&text) {
            Ok(m) => m,
            Err(e) => {
                let b = protocol::err(&Value::Null, &e).to_string();
                respond(w, "400 Bad Request", "application/json", &[], b.as_bytes())?;
                return Ok(true);
            }
        };
        let is_init = matches!(&msg, Incoming::Request { method, .. } if method == "initialize");
        let (sid, hs) = if is_init {
            self.new_session()
        } else {
            let sid = req.header("mcp-session-id").unwrap_or("").to_string();
            let Some(hs) = self.sessions.lock().unwrap().get(&sid).cloned() else {
                respond(w, "404 Not Found", "text/plain", &[], b"unknown or expired Mcp-Session-Id; initialize again")?;
                return Ok(true);
            };
            (sid, hs)
        };
        *hs.last.lock().unwrap() = Instant::now();
        let Incoming::Request { id, method, .. } = &msg else {
            hs.sess.handle(msg);
            respond(w, "202 Accepted", "", &[("Mcp-Session-Id", sid)], b"")?;
            return Ok(true);
        };
        let id = id.clone();
        let key = id.to_string();
        let (tx, rx) = mpsc::channel();
        hs.out.waiters.lock().unwrap().insert(key.clone(), tx);
        let streaming = method == "tools/call" && req.header("accept").is_some_and(|a| a.contains("text/event-stream"));
        hs.sess.handle(msg);
        let res = if streaming { self.stream(w, &sid, &id, &rx) } else { self.single(w, &sid, &id, &rx) };
        hs.out.waiters.lock().unwrap().remove(&key);
        res
    }

    fn single(&self, w: &mut TcpStream, sid: &str, id: &Value, rx: &mpsc::Receiver<Value>) -> std::io::Result<bool> {
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(m) if answers(&m, id) => {
                    respond(w, "200 OK", "application/json", &[("Mcp-Session-Id", sid.to_string())], m.to_string().as_bytes())?;
                    return Ok(true);
                }
                Ok(_) => continue, // server request without a stream to carry it: the call fails closed
                Err(_) => {
                    respond(w, "504 Gateway Timeout", "text/plain", &[], b"tool call timed out")?;
                    return Ok(false);
                }
            }
        }
    }

    fn stream(&self, w: &mut TcpStream, sid: &str, id: &Value, rx: &mpsc::Receiver<Value>) -> std::io::Result<bool> {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\nMcp-Session-Id: {sid}\r\n\r\n"
        );
        w.write_all(head.as_bytes())?;
        w.flush()?;
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(m) => {
                    let done = answers(&m, id);
                    w.write_all(format!("event: message\ndata: {m}\n\n").as_bytes())?;
                    w.flush()?;
                    if done {
                        return Ok(false);
                    }
                }
                Err(_) => return Ok(false),
            }
        }
    }

    fn new_session(&self) -> (String, Arc<HttpSession>) {
        let sid = crate::security::random_hex(16);
        let out = Arc::new(HttpOut::default());
        let sess = Session::new(self.engine.clone(), out.clone());
        let hs = Arc::new(HttpSession { sess, out, last: Mutex::new(Instant::now()) });
        self.sessions.lock().unwrap().insert(sid.clone(), hs.clone());
        (sid, hs)
    }

    fn expire_sessions(&self, now: Instant) {
        let mut g = self.sessions.lock().unwrap();
        let stale: Vec<String> =
            g.iter().filter(|(_, s)| now.saturating_duration_since(*s.last.lock().unwrap()) > SESSION_TTL).map(|(k, _)| k.clone()).collect();
        for k in stale {
            if let Some(s) = g.remove(&k) {
                s.sess.close();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read_all(raw: &[u8]) -> Vec<Result<Option<Request>, Refusal>> {
        let mut r = std::io::Cursor::new(raw);
        let mut out = Vec::new();
        loop {
            let req = read_request(&mut r);
            let more = matches!(req, Ok(Some(_)));
            out.push(req);
            if !more {
                return out;
            }
        }
    }

    fn body(raw: &[u8]) -> Result<Vec<u8>, Refusal> {
        read_all(raw).remove(0).map(|r| r.expect("a request").body)
    }

    fn status(raw: &[u8]) -> &'static str {
        body(raw).expect_err("refused").status
    }

    const CHUNKED: &str = "POST /mcp HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn a_chunked_body_is_decoded() {
        let raw = format!("{CHUNKED}4\r\nWiki\r\n5\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\n\r\n");
        assert_eq!(body(raw.as_bytes()).unwrap(), b"Wikipedia in\r\n\r\nchunks.");
    }

    #[test]
    fn chunk_extensions_are_ignored() {
        let raw = format!("{CHUNKED}4;name=value\r\nWiki\r\n5 ; a=\"b;c\"\r\npedia\r\n0;last\r\n\r\n");
        assert_eq!(body(raw.as_bytes()).unwrap(), b"Wikipedia");
    }

    #[test]
    fn trailers_are_read_to_the_end_of_the_message() {
        let raw = format!("{CHUNKED}2\r\n{{}}\r\n0\r\nX-Checksum: 1\r\nX-Other: 2\r\n\r\nDELETE /mcp HTTP/1.1\r\nHost: x\r\n\r\n");
        let reqs = read_all(raw.as_bytes());
        assert_eq!(reqs[0].as_ref().unwrap().as_ref().unwrap().body, b"{}");
        let next = reqs[1].as_ref().expect("the next request on the connection").as_ref().unwrap();
        assert_eq!((next.method.as_str(), next.body.len()), ("DELETE", 0));
    }

    #[test]
    fn a_chunked_body_over_the_limit_is_refused_before_it_is_read() {
        assert_eq!(status(format!("{CHUNKED}{:x}\r\n", MAX_BODY + 1).as_bytes()), "413 Content Too Large");
        assert_eq!(status(format!("{CHUNKED}ffffffffffffffffffffffff\r\n").as_bytes()), "413 Content Too Large");
        let mut raw = format!("{CHUNKED}{:x}\r\n", MAX_BODY).into_bytes();
        raw.extend(std::iter::repeat_n(b'a', MAX_BODY));
        raw.extend(b"\r\n1\r\n");
        assert_eq!(status(&raw), "413 Content Too Large", "the total counts, not each chunk");
    }

    #[test]
    fn a_malformed_chunked_body_is_a_bad_request() {
        for raw in [
            format!("{CHUNKED}zz\r\nWiki\r\n0\r\n\r\n"),
            format!("{CHUNKED}\r\nWiki\r\n0\r\n\r\n"),
            format!("{CHUNKED}-4\r\nWiki\r\n0\r\n\r\n"),
            format!("{CHUNKED}4\r\nWikipedia\r\n0\r\n\r\n"),
            format!("{CHUNKED}4\r\nWiki\r\n"),
            format!("{CHUNKED}4\r\nWiki\r\n0\r\n"),
        ] {
            assert_eq!(status(raw.as_bytes()), "400 Bad Request", "{raw:?}");
        }
    }

    #[test]
    fn content_length_still_frames_the_body() {
        let raw = b"POST /mcp HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET / HTTP/1.1\r\n\r\n";
        let reqs = read_all(raw);
        assert_eq!(reqs[0].as_ref().unwrap().as_ref().unwrap().body, b"abc");
        assert_eq!(reqs[1].as_ref().unwrap().as_ref().unwrap().method, "GET");
        assert_eq!(status(format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1).as_bytes()), "413 Content Too Large");
        assert_eq!(status(b"POST / HTTP/1.1\r\nContent-Length: 3x\r\n\r\nabc"), "400 Bad Request");
    }

    #[test]
    fn ambiguous_or_unknown_framing_is_refused() {
        assert_eq!(status(b"POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"), "400 Bad Request");
        assert_eq!(status(b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n"), "501 Not Implemented");
    }

    fn server() -> Server {
        let engine = Engine::new(crate::config::Config::default(), crate::engine::Drivers { web: None, desktop: None, isolate: None, user: None });
        let state = Arc::new(MasterState { clients: Default::default(), last_activity: Mutex::new(Instant::now()) });
        Server::new(engine, state, 1, "t".into())
    }

    #[test]
    fn sessions_count_as_load_until_they_expire() {
        let srv = server();
        let now = Instant::now();
        srv.new_session();
        assert_eq!(srv.load(now), (0, 1));
        assert_eq!(srv.load(now + SESSION_TTL), (0, 1), "expired before its time");
        assert_eq!(srv.load(now + SESSION_TTL + Duration::from_secs(1)), (0, 0));
    }

    #[test]
    fn a_reply_answers_the_request_with_its_id_whatever_the_id_type() {
        assert!(answers(&json!({"jsonrpc": "2.0", "id": 1, "result": {}}), &json!(1)));
        assert!(answers(&json!({"jsonrpc": "2.0", "id": "a1", "error": {"code": -1}}), &json!("a1")));
        assert!(!answers(&json!({"jsonrpc": "2.0", "id": 2, "result": {}}), &json!(1)), "another request's reply");
        assert!(!answers(&json!({"jsonrpc": "2.0", "id": "1", "result": {}}), &json!(1)), "the string \"1\" is not the number 1");
        assert!(!answers(&json!({"jsonrpc": "2.0", "id": 1, "method": "elicitation/create"}), &json!(1)), "a server request, not a reply");
    }

    #[test]
    fn oversized_request_line_or_header_is_bounded_and_refused() {
        let big_line = format!("GET /{} HTTP/1.1\r\n\r\n", "x".repeat(MAX_HEADERS + 64));
        assert_eq!(status(big_line.as_bytes()), "400 Bad Request");
        let big_hdr = format!("GET / HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "y".repeat(MAX_HEADERS + 64));
        assert_eq!(status(big_hdr.as_bytes()), "400 Bad Request");
    }
}
