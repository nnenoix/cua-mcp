//! File log (`%LOCALAPPDATA%\cua-mcp\logs\<name>.log`) and structured JSONL tool trace
//! (`%LOCALAPPDATA%\cua-mcp\logs\tools.jsonl`) with automatic runtime rotation. Never stdout.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 8 << 20;
/// How long a file that could not be moved aside grows past its limit before the next try.
const ROTATE_RETRY: Duration = Duration::from_secs(30);

/// An append-only file that several processes may write: each line is one write, and the size is read
/// from disk because the others grow and rotate it too.
struct RotatingFile {
    path: PathBuf,
    old_path: PathBuf,
    file: Option<File>,
    max_bytes: u64,
    /// When the full file last could not be moved aside, say because a reader held the old one.
    rotate_failed: Option<Instant>,
}

impl RotatingFile {
    fn open(path: PathBuf, old_path: PathBuf, max_bytes: u64) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut f = RotatingFile { path, old_path, file: None, max_bytes, rotate_failed: None };
        f.reopen();
        f
    }

    /// Open the current file, first moving it aside if it is still full: another process may have
    /// rotated it since our handle was opened.
    fn reopen(&mut self) {
        self.file = None;
        self.rotate_failed = None;
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes)
            && std::fs::rename(&self.path, &self.old_path).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
        {
            self.rotate_failed = Some(Instant::now());
        }
        let torn = lacks_final_newline(&self.path);
        self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        if torn && let Some(f) = self.file.as_mut() {
            let _ = f.write_all(b"\n");
        }
    }

    fn must_reopen(&self) -> bool {
        // A file that could not be opened, say while a reader locked it, is tried again.
        let Some(open) = self.file.as_ref().and_then(|f| f.metadata().ok()) else { return true };
        if open.len() < self.max_bytes {
            return false;
        }
        let waiting = self.rotate_failed.is_some_and(|at| at.elapsed() < ROTATE_RETRY);
        // Another process may have managed to rotate it meanwhile.
        !waiting || !std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes)
    }

    fn write_line(&mut self, line: &str) {
        if self.must_reopen() {
            self.reopen();
        }
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        if let Some(f) = self.file.as_mut() {
            let _ = f.write_all(&buf);
        }
    }
}

/// True when the last writer was cut off in the middle of a line.
fn lacks_final_newline(path: &Path) -> bool {
    let last = || -> std::io::Result<u8> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::End(-1))?;
        let mut b = [0u8; 1];
        f.read_exact(&mut b)?;
        Ok(b[0])
    };
    last().is_ok_and(|b| b != b'\n')
}

static LOG: OnceLock<Mutex<RotatingFile>> = OnceLock::new();
static TRACE: OnceLock<Mutex<RotatingFile>> = OnceLock::new();

pub fn init(name: &str) {
    let dir = crate::config::data_dir().join("logs");
    let path = dir.join(format!("{name}.log"));
    let old = dir.join(format!("{name}.old.log"));
    let _ = LOG.set(Mutex::new(RotatingFile::open(path, old, MAX_LOG_BYTES)));
}

/// Open the tool trace. Only the process that serves tool calls does this: opening may rotate the file.
pub fn init_trace() {
    let path = trace_path();
    let old = path.with_file_name("tools.old.jsonl");
    let _ = TRACE.set(Mutex::new(RotatingFile::open(path, old, MAX_LOG_BYTES)));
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

/// The records of a tool trace, past whatever a hard stop left in it: cut lines, runs of NUL bytes.
pub fn parse_trace(bytes: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|l| l.trim_matches(|c: char| c == '\0' || c.is_whitespace()))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(serde_json::Value::is_object)
        .collect()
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

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cua-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn open(dir: &Path, max: u64) -> RotatingFile {
        RotatingFile::open(dir.join("test.log"), dir.join("test.old.log"), max)
    }

    #[test]
    fn rotating_file_rolls_over_at_runtime_limit() {
        let dir = test_dir("rot");
        let mut rf = open(&dir, 64);
        for i in 0..8 {
            rf.write_line(&format!("line-{i}-0123456789abcdef"));
        }
        assert!(dir.join("test.old.log").exists(), "old rotated log should exist");
        assert!(std::fs::metadata(dir.join("test.log")).unwrap().len() <= 128);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_writer_follows_a_rotation_instead_of_rotating_again() {
        let dir = test_dir("shared");
        let (mut a, mut b) = (open(&dir, 64), open(&dir, 64));
        a.write_line(&"x".repeat(70));
        a.write_line("a after rotation");
        b.write_line("b after rotation");
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!(read("test.old.log"), format!("{}\n", "x".repeat(70)), "the full log is kept");
        assert_eq!(read("test.log"), "a after rotation\nb after rotation\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_of_two_writers_never_share_a_line() {
        let dir = test_dir("append");
        let _first = open(&dir, MAX_LOG_BYTES);
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let mut f = open(&dir, MAX_LOG_BYTES);
                    for i in 0..200 {
                        f.write_line(&format!("{{\"w\":{w},\"i\":{i}}}"));
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let bytes = std::fs::read(dir.join("test.log")).unwrap();
        assert!(bytes.ends_with(b"}\n"));
        assert_eq!(parse_trace(&bytes).len(), 800);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_that_could_not_be_opened_is_opened_later() {
        let dir = test_dir("late");
        std::fs::create_dir_all(dir.join("test.log")).unwrap();
        let mut f = open(&dir, MAX_LOG_BYTES);
        f.write_line("lost");
        std::fs::remove_dir(dir.join("test.log")).unwrap();
        f.write_line("kept");
        assert_eq!(std::fs::read_to_string(dir.join("test.log")).unwrap(), "kept\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_that_cannot_be_rotated_keeps_its_handle_until_the_next_try() {
        let dir = test_dir("held");
        std::fs::create_dir_all(dir.join("test.old.log").join("busy")).unwrap();
        let (mut f, mut other) = (open(&dir, 64), open(&dir, 64));
        f.write_line(&"x".repeat(70));
        f.write_line("one");
        let failed = f.rotate_failed.expect("the rename failed");
        for i in 0..50 {
            f.write_line(&format!("line {i}"));
        }
        assert_eq!(f.rotate_failed, Some(failed), "no new try on every line");
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!(read("test.log").lines().count(), 52, "nothing is lost meanwhile");

        std::fs::remove_dir_all(dir.join("test.old.log")).unwrap();
        other.write_line("rotated by another process");
        f.write_line("follows it");
        assert_eq!(read("test.log"), "rotated by another process\nfollows it\n");
        assert!(read("test.old.log").ends_with("line 49\n") && f.rotate_failed.is_none());

        f.write_line(&"y".repeat(70));
        f.rotate_failed = Instant::now().checked_sub(ROTATE_RETRY);
        f.write_line("after the wait");
        assert_eq!(read("test.log"), "after the wait\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_last_line_does_not_swallow_the_next_record() {
        let dir = test_dir("torn");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("test.log");
        std::fs::write(&p, "{\"a\":1}\n{\"b\":").unwrap();
        open(&dir, MAX_LOG_BYTES).write_line("{\"c\":3}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"a\":1}\n{\"b\":\n{\"c\":3}\n");
        open(&dir, MAX_LOG_BYTES).write_line("{\"d\":4}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"a\":1}\n{\"b\":\n{\"c\":3}\n{\"d\":4}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_trace_reader_skips_corrupt_lines() {
        let mut bytes = b"{\"n\":1}\n\n   \n{\"n\":2,\"cut\":\"\n42\n\xff\xfe junk\n".to_vec();
        bytes.extend_from_slice(&[0u8; 4310]);
        bytes.extend_from_slice(b"{\"n\":3}\r\n");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(b"\n{\"n\":4,\"s\":\"\xff\"}\n{\"n\":5");
        let got: Vec<u64> = parse_trace(&bytes).iter().map(|v| v["n"].as_u64().unwrap()).collect();
        assert_eq!(got, [1, 3, 4]);
        assert!(parse_trace(&[0u8; 64]).is_empty());
        assert!(parse_trace(b"").is_empty());
    }
}
