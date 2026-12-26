//! One MCP session over this process's stdin/stdout, without a master.

use std::io::BufRead;
use std::sync::Arc;

use super::LineOut;
use crate::engine::Engine;
use crate::session::Session;

pub fn serve(engine: Arc<Engine>) {
    let sess = Session::new(engine, Arc::new(LineOut::new(std::io::stdout())));
    let mut stdin = std::io::stdin().lock();
    let mut line = Vec::new();
    while stdin.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        sess.handle_text(&line);
        line.clear();
    }
    sess.close();
}
