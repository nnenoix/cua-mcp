//! A small MCP client for the bench: drives cua-mcp over a child process's stdio and meters it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How the client answers server-initiated elicitation requests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Elicit {
    Unsupported,
    Accept,
    Decline,
}

#[derive(Clone, Debug, Default)]
pub struct Meter {
    pub calls: u32,
    /// Bytes of tool results (text + image payloads) the model would read.
    pub result_bytes: usize,
    pub schema_bytes: usize,
    pub per_call: Vec<(String, usize, Duration)>,
}

impl Meter {
    /// Conservative token estimate: one token per 3 bytes.
    pub fn tokens(&self) -> usize {
        (self.result_bytes + self.schema_bytes).div_ceil(3)
    }
}

type Pending = Arc<Mutex<HashMap<u64, Sender<Value>>>>;

pub struct Client {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    next: Mutex<u64>,
    pub meter: Mutex<Meter>,
}

fn write_line(stdin: &Mutex<ChildStdin>, msg: &Value) -> Result<(), String> {
    let mut g = stdin.lock().unwrap();
    writeln!(g, "{msg}").map_err(|e| format!("write: {e}"))?;
    g.flush().map_err(|e| format!("flush: {e}"))
}

impl Client {
    pub fn spawn(exe: &str, args: &[&str], envs: &[(&str, String)], elicit: Elicit) -> Result<Client, String> {
        let mut cmd = Command::new(exe);
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn {exe}: {e}"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or("no stdin")?));
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (p, w) = (pending.clone(), stdin.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if v.get("method").is_some() {
                    // Server-to-client request (elicitation).
                    if let Some(id) = v.get("id").cloned() {
                        let result = match elicit {
                            Elicit::Accept => json!({"action": "accept", "content": {"confirm": true}}),
                            Elicit::Decline => json!({"action": "decline"}),
                            Elicit::Unsupported => json!({"action": "cancel"}),
                        };
                        let _ = write_line(&w, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
                    }
                } else if let Some(id) = v.get("id").and_then(Value::as_u64)
                    && let Some(tx) = p.lock().unwrap().remove(&id) {
                        let _ = tx.send(v);
                    }
            }
        });
        let c = Client { child, stdin, pending, next: Mutex::new(1), meter: Mutex::new(Meter::default()) };
        let caps = if elicit == Elicit::Unsupported { json!({}) } else { json!({"elicitation": {}}) };
        let init = c.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": caps, "clientInfo": {"name": "cua-bench", "version": "1"}}),
            Duration::from_secs(30),
        )?;
        if init.get("result").is_none() {
            return Err(format!("initialize failed: {init}"));
        }
        let _ = write_line(&c.stdin, &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
        Ok(c)
    }

    pub fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            *n
        };
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        write_line(&self.stdin, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        rx.recv_timeout(timeout).map_err(|_| format!("{method}: no response in {}s", timeout.as_secs()))
    }

    pub fn list_tools(&self) -> Result<Value, String> {
        let r = self.request("tools/list", json!({}), Duration::from_secs(30))?;
        let tools = r["result"]["tools"].clone();
        self.meter.lock().unwrap().schema_bytes = serde_json::to_string(&tools).unwrap_or_default().len();
        Ok(tools)
    }

    /// Call a tool; returns (is_error, text of all text parts).
    pub fn call(&self, name: &str, args: Value) -> Result<(bool, String), String> {
        let t = Instant::now();
        let r = self.request("tools/call", json!({"name": name, "arguments": args}), Duration::from_secs(300))?;
        let el = t.elapsed();
        let res = r.get("result").ok_or_else(|| format!("{name}: {r}"))?;
        let mut text = String::new();
        let mut bytes = 0usize;
        for c in res["content"].as_array().cloned().unwrap_or_default() {
            if let Some(t) = c["text"].as_str() {
                text.push_str(t);
                bytes += t.len();
            }
            if let Some(d) = c["data"].as_str() {
                bytes += d.len();
            }
        }
        let mut m = self.meter.lock().unwrap();
        m.calls += 1;
        m.result_bytes += bytes;
        m.per_call.push((name.to_string(), bytes, el));
        Ok((res["isError"].as_bool().unwrap_or(false), text))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn close(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
