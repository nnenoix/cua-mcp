//! File log (`%LOCALAPPDATA%\cua-mcp\logs\<name>.log`) and structured JSONL tool trace
//! (`%LOCALAPPDATA%\cua-mcp\logs\tools.jsonl`) with automatic runtime rotation. Never stdout.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 8 << 20;

struct RotatingFile {
    path: PathBuf,
    old_path: PathBuf,
    file: Option<File>,
    bytes: u64,
    max_bytes: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, old_path: PathBuf, max_bytes: u64) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut cur_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if cur_len > max_bytes {
            let _ = std::fs::rename(&path, &old_path);
            cur_len = 0;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path).ok();
        RotatingFile { path, old_path, file, bytes: cur_len, max_bytes }
    }

    fn write_line(&mut self, line: &str) {
        if self.bytes >= self.max_bytes {
            self.file = None;
            let _ = std::fs::remove_file(&self.old_path);
            let _ = std::fs::rename(&self.path, &self.old_path);
            self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
            self.bytes = 0;
        }
        if let Some(f) = self.file.as_mut()
            && writeln!(f, "{line}").is_ok()
        {
            self.bytes = self.bytes.saturating_add(line.len() as u64 + 1);
        }
    }
}

static LOG: OnceLock<Mutex<RotatingFile>> = OnceLock::new();
static TRACE: OnceLock<Mutex<RotatingFile>> = OnceLock::new();

pub fn init(name: &str) {
    let dir = crate::config::data_dir().join("logs");
    let path = dir.join(format!("{name}.log"));
    let old = dir.join(format!("{name}.old.log"));
    let _ = LOG.set(Mutex::new(RotatingFile::open(path, old, MAX_LOG_BYTES)));
    if name == "master" {
        let tpath = dir.join("tools.jsonl");
        let told = dir.join("tools.old.jsonl");
        let _ = TRACE.set(Mutex::new(RotatingFile::open(tpath, told, MAX_LOG_BYTES)));
    }
}

pub fn trace_path() -> PathBuf {
    crate::config::data_dir().join("logs").join("tools.jsonl")
}

pub fn write(args: std::fmt::Arguments) {
    let Some(m) = LOG.get() else { return };
    let Ok(mut g) = m.lock() else { return };
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let line = format!("{}.{:03} [{}] {}", t.as_secs(), t.subsec_millis(), std::process::id(), args);
    g.write_line(&line);
}

pub fn trace_json(record: &serde_json::Value) {
    let Some(m) = TRACE.get() else { return };
    let Ok(mut g) = m.lock() else { return };
    if let Ok(line) = serde_json::to_string(record) {
        g.write_line(&line);
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::log::write(format_args!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_file_rolls_over_at_runtime_limit() {
        let dir = std::env::temp_dir().join(format!("cua-log-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("test.log");
        let old = dir.join("test.old.log");
        let mut rf = RotatingFile::open(p.clone(), old.clone(), 64);
        for i in 0..8 {
            rf.write_line(&format!("line-{i}-0123456789abcdef"));
        }
        assert!(old.exists(), "old rotated log should exist");
        assert!(p.exists(), "active log should exist");
        assert!(std::fs::metadata(&p).unwrap().len() <= 128);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
