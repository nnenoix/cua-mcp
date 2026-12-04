//! One MCP session over this process's stdin/stdout, without a master.

use std::io::BufRead;
use std::sync::Arc;

use super::LineOut;
use crate::engine::Engine;
use crate::session::Session;

pub fn serve(engine: Arc<Engine>) {
    let sess = Session::new(engine, Arc::new(LineOut::new(std::io::stdout())));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        match line {
            Ok(l) => sess.handle_text(&l),
            Err(_) => break,
        }
    }
    sess.close();
}
