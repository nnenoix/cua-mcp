//! Unix `/proc` process & resource helpers matching the portable subset of `win.rs`.

/// On Linux, parked Chrome lives inside its own private Xvfb display at (0, 0).
pub const PARK_X: i32 = 0;
pub const PARK_Y: i32 = 0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub working_set: u64,
    pub private_bytes: u64,
    pub handles: u32,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub cpu_ms: u64,
}

pub fn process_usage(pid: u32) -> Option<Usage> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[11]=utime, fields[12]=stime, fields[21]=rss (in pages).
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let rss_pages: u64 = fields.get(21)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let working_set = rss_pages.saturating_mul(page_size);
    let mut private_bytes = working_set;
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("RssAnon:")
                && let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok())
            {
                private_bytes = kb.saturating_mul(1024);
                break;
            }
        }
    }
    let handles = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|d| d.count() as u32)
        .unwrap_or(0);
    let cpu_ms = utime.saturating_add(stime).saturating_mul(1000) / ticks;
    Some(Usage { working_set, private_bytes, handles, gdi_objects: 0, user_objects: 0, cpu_ms })
}

pub fn thread_count() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Threads:"))
                .and_then(|v| v.trim().parse::<u32>().ok())
        })
        .unwrap_or(1)
}

pub fn process_path(pid: u32) -> String {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| {
            let s = p.to_string_lossy().into_owned();
            s.strip_suffix(" (deleted)").unwrap_or(&s).to_string()
        })
        .unwrap_or_default()
}

pub fn running_processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return out };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let name = std::fs::read_link(e.path().join("exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()))
            .or_else(|| {
                std::fs::read_to_string(e.path().join("comm"))
                    .ok()
                    .map(|c| c.trim().to_ascii_lowercase())
            })
            .unwrap_or_default();
        if !name.is_empty() {
            let clean = name.strip_suffix(" (deleted)").unwrap_or(&name).to_string();
            out.push((pid, clean));
        }
    }
    out
}

pub fn exe_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).trim().to_string()
}

pub fn processes_with_parents() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return out };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
        // fields[0]=state, fields[1]=ppid
        if let Some(ppid) = after.split_whitespace().nth(1).and_then(|s| s.parse::<u32>().ok()) {
            out.push((pid, ppid));
        }
    }
    out
}

pub fn command_line(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let txt = String::from_utf8_lossy(s);
            if txt.contains(' ') { format!("\"{txt}\"") } else { txt.into_owned() }
        })
        .collect();
    Some(parts.join(" "))
}

pub fn is_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn kill_process_group(pgid: u32) {
    if pgid > 1 {
        unsafe {
            let _ = libc::kill(-(pgid as libc::pid_t), libc::SIGTERM);
        }
    }
}

pub fn kill_process_group_hard(pgid: u32) {
    if pgid > 1 {
        unsafe {
            let _ = libc::kill(-(pgid as libc::pid_t), libc::SIGKILL);
        }
    }
}
