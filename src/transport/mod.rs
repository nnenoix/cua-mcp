//! Transports carrying MCP sessions: stdio (direct), named pipe (master/proxy), Streamable HTTP.

pub mod http;
#[cfg_attr(unix, path = "pipe_unix.rs")]
pub mod pipe;
pub mod stdio;

use std::io::Write;
use std::sync::Mutex;

use serde_json::Value;

use crate::session::Outbox;

/// Newline-delimited JSON writer, safe to share between threads.
pub struct LineOut<W: Write + Send> {
    w: Mutex<W>,
}

impl<W: Write + Send> LineOut<W> {
    pub fn new(w: W) -> Self {
        LineOut { w: Mutex::new(w) }
    }
}

impl<W: Write + Send> Outbox for LineOut<W> {
    fn send(&self, msg: Value) {
        let mut line = msg.to_string();
        line.push('\n');
        if let Ok(mut g) = self.w.lock() {
            let _ = g.write_all(line.as_bytes());
            let _ = g.flush();
        }
    }
}
