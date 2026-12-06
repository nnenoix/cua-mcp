//! Unix domain socket IPC matching Windows named-pipe semantics (single-master `flock`,
//! `SO_PEERCRED` same-user + PID check, full-duplex read/write, and prompt `close_now` wakeup).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::security::UserOnly;

fn socket_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/cua-mcp-{}", unsafe { libc::geteuid() })));
    let dir = base.join("cua-mcp");
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    Ok(dir)
}

fn sanitize_pipe_name(name: &str) -> String {
    let stripped = name
        .strip_prefix(r"\\.\pipe\")
        .or_else(|| name.strip_prefix("//./pipe/"))
        .unwrap_or(name);
    let clean: String = stripped
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    if clean.is_empty() { "cua-mcp".into() } else { clean }
}

fn socket_paths(name: &str) -> io::Result<(PathBuf, PathBuf)> {
    let dir = socket_dir()?;
    let stem = sanitize_pipe_name(name);
    Ok((dir.join(format!("{stem}.sock")), dir.join(format!("{stem}.lock"))))
}

struct ListenerSlot {
    listener: UnixListener,
    sock_path: PathBuf,
    _lock_file: File,
}

impl Drop for ListenerSlot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

static LISTENERS: LazyLock<Mutex<HashMap<PathBuf, Weak<ListenerSlot>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn make_wakeup_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            let cflags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, cflags | libc::FD_CLOEXEC);
        }
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(target_os = "linux")]
fn peer_cred(fd: RawFd) -> io::Result<(u32, u32)> {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((cred.pid as u32, cred.uid))
}

#[cfg(not(target_os = "linux"))]
fn peer_cred(fd: RawFd) -> io::Result<(u32, u32)> {
    let mut uid: libc::uid_t = u32::MAX;
    let mut gid: libc::gid_t = u32::MAX;
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((0, uid))
}

fn verify_peer_same_user(fd: RawFd) -> io::Result<u32> {
    let (pid, uid) = peer_cred(fd)?;
    let me = unsafe { libc::geteuid() };
    if uid != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refused peer uid {uid} (expected {me})"),
        ));
    }
    Ok(pid)
}

pub struct Pipe {
    listener: Option<Arc<ListenerSlot>>,
    stream: Mutex<Option<Arc<UnixStream>>>,
    write_lock: Mutex<()>,
    wake_r: OwnedFd,
    wake_w: OwnedFd,
    peer_pid: AtomicU32,
    closed: AtomicBool,
}

fn closed_err() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed")
}

impl Pipe {
    fn from_stream(stream: UnixStream, peer_pid: u32) -> io::Result<Pipe> {
        let (wake_r, wake_w) = make_wakeup_pipe()?;
        Ok(Pipe {
            listener: None,
            stream: Mutex::new(Some(Arc::new(stream))),
            write_lock: Mutex::new(()),
            wake_r,
            wake_w,
            peer_pid: AtomicU32::new(peer_pid),
            closed: AtomicBool::new(false),
        })
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let s = {
            let g = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let Some(s) = s else {
            return Ok(0);
        };
        let mut r: &UnixStream = &s;
        match r.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) => Ok(0),
            Err(e) if self.closed.load(Ordering::SeqCst) => {
                let _ = e;
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }

    pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_err());
        }
        let s = {
            let g = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        }
        .ok_or_else(closed_err)?;
        let _wg = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut w: &UnixStream = &s;
        w.write_all(data)
    }

    pub fn close_now(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let b = [1u8];
        unsafe {
            let _ = libc::write(self.wake_w.as_raw_fd(), b.as_ptr().cast(), 1);
        }
        if let Some(s) = self.stream.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn server(name: &str, _sec: &UserOnly, first: bool) -> io::Result<Pipe> {
        let (sock_path, lock_path) = socket_paths(name)?;
        let mut map = LISTENERS.lock().unwrap_or_else(|e| e.into_inner());
        let slot = if first {
            if map.get(&sock_path).and_then(Weak::upgrade).is_some() {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("pipe {name} already owned in process")));
            }
            let lock_file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
            let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
            if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("pipe {name} already owned")));
            }
            let _ = std::fs::remove_file(&sock_path);
            let listener = UnixListener::bind(&sock_path)?;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
            listener.set_nonblocking(true)?;
            let arc = Arc::new(ListenerSlot { listener, sock_path: sock_path.clone(), _lock_file: lock_file });
            map.insert(sock_path, Arc::downgrade(&arc));
            arc
        } else {
            map.get(&sock_path)
                .and_then(Weak::upgrade)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("listener {name} closed")))?
        };
        drop(map);
        let (wake_r, wake_w) = make_wakeup_pipe()?;
        Ok(Pipe {
            listener: Some(slot),
            stream: Mutex::new(None),
            write_lock: Mutex::new(()),
            wake_r,
            wake_w,
            peer_pid: AtomicU32::new(0),
            closed: AtomicBool::new(false),
        })
    }

    pub fn accept(&self) -> io::Result<()> {
        let slot = self.listener.as_ref().ok_or_else(|| io::Error::other("not a server pipe"))?;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(closed_err());
            }
            match slot.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    let pid = match verify_peer_same_user(stream.as_raw_fd()) {
                        Ok(p) => p,
                        Err(e) => {
                            crate::log!("pipe accept rejected peer: {e}");
                            continue;
                        }
                    };
                    self.peer_pid.store(pid, Ordering::SeqCst);
                    *self.stream.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(stream));
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfds = [
                        libc::pollfd { fd: slot.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                        libc::pollfd { fd: self.wake_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    ];
                    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                    if rc < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err);
                    }
                    if pfds[1].revents != 0 || self.closed.load(Ordering::SeqCst) {
                        return Err(closed_err());
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn connect(name: &str, timeout: Duration) -> io::Result<Pipe> {
        let (sock_path, _) = socket_paths(name)?;
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(&sock_path) {
                Ok(stream) => {
                    let pid = verify_peer_same_user(stream.as_raw_fd())?;
                    return Pipe::from_stream(stream, pid);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(e),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    if !Path::new(&sock_path).exists() {
                        return Err(io::Error::new(io::ErrorKind::NotFound, "no server"));
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::NotFound, "stale socket"));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn server_pid(&self) -> io::Result<u32> {
        let p = self.peer_pid.load(Ordering::SeqCst);
        if p == 0 { Err(io::Error::other("peer pid unavailable")) } else { Ok(p) }
    }

    pub fn client_pid(&self) -> io::Result<u32> {
        let p = self.peer_pid.load(Ordering::SeqCst);
        if p == 0 { Err(io::Error::other("peer pid unavailable")) } else { Ok(p) }
    }
}

impl io::Read for &Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Pipe::read(self, buf)
    }
}

pub fn process_path(pid: u32) -> io::Result<String> {
    let p = std::fs::read_link(format!("/proc/{pid}/exe"))?;
    let s = p.to_string_lossy().into_owned();
    Ok(s.strip_suffix(" (deleted)").unwrap_or(&s).to_string())
}

pub fn same_path(a: &str, b: &str) -> bool {
    let clean = |p: &str| {
        let s = p.trim().strip_suffix(" (deleted)").unwrap_or(p.trim());
        std::fs::canonicalize(s)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| s.to_string())
    };
    clean(a) == clean(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn duplex_round_trip_and_single_master() {
        let name = format!(r"\\.\pipe\cua-test-{}", std::process::id());
        let sec = UserOnly::new().unwrap();
        let server = Pipe::server(&name, &sec, true).unwrap();
        assert!(Pipe::server(&name, &sec, true).is_err(), "first-instance flag must refuse a second master");
        let n2 = name.clone();
        let client = std::thread::spawn(move || {
            let c = Pipe::connect(&n2, Duration::from_secs(5)).unwrap();
            assert_eq!(c.server_pid().unwrap(), std::process::id());
            c.write_all(b"ping\n").unwrap();
            let mut line = String::new();
            BufReader::new(&c).read_line(&mut line).unwrap();
            line
        });
        server.accept().unwrap();
        assert_eq!(server.client_pid().unwrap(), std::process::id());
        let mut line = String::new();
        BufReader::new(&server).read_line(&mut line).unwrap();
        assert_eq!(line, "ping\n");
        server.write_all(b"pong\n").unwrap();
        assert_eq!(client.join().unwrap(), "pong\n");
    }

    #[test]
    fn missing_server_is_not_found() {
        let e = Pipe::connect(r"\\.\pipe\cua-test-nobody-here", Duration::from_millis(100)).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn own_process_path_resolves() {
        let p = process_path(std::process::id()).unwrap();
        let me = std::env::current_exe().unwrap();
        assert!(same_path(&p, &me.to_string_lossy()), "{p}");
    }
}
