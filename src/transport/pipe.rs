//! Named pipes with overlapped I/O, so one thread can read while another writes.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, MAX_PATH, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::{HSTRING, PWSTR};

use crate::security::UserOnly;

pub struct Pipe {
    h: HANDLE,
    stop: HANDLE,
    closed: AtomicBool,
}

// The handle is used with overlapped I/O from several threads, which the OS allows.
unsafe impl Send for Pipe {}
unsafe impl Sync for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.h);
            let _ = CloseHandle(self.stop);
        }
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> io::Result<Event> {
        unsafe { CreateEventW(None, true, false, None) }.map(Event).map_err(to_io)
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn to_io(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32)
}

fn is_eof(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(|c| c as u32),
        Some(c) if c == ERROR_BROKEN_PIPE.0 || c == ERROR_PIPE_NOT_CONNECTED.0 || c == ERROR_NO_DATA.0
    )
}

fn closed_err() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed")
}

impl Pipe {
    fn from_handle(h: HANDLE) -> io::Result<Pipe> {
        let stop = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| {
            unsafe {
                let _ = CloseHandle(h);
            }
            to_io(e)
        })?;
        Ok(Pipe { h, stop, closed: AtomicBool::new(false) })
    }

    fn finish(&self, ov: &OVERLAPPED, start: windows::core::Result<()>) -> io::Result<u32> {
        if let Err(e) = start
            && e.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(to_io(e));
        }
        let handles = [ov.hEvent, self.stop];
        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            // Cancel this specific overlapped op and drain it before `ov` and the caller's buffer drop.
            unsafe {
                let _ = CancelIoEx(self.h, Some(ov));
            }
            let mut n = 0u32;
            let _ = unsafe { GetOverlappedResult(self.h, ov, &mut n, true) };
            return Err(closed_err());
        }
        let mut n = 0u32;
        unsafe { GetOverlappedResult(self.h, ov, &mut n, true) }.map_err(to_io)?;
        Ok(n)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let ev = Event::new()?;
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        let r = unsafe { ReadFile(self.h, Some(buf), None, Some(&mut ov)) };
        match self.finish(&ov, r) {
            Ok(n) => Ok(n as usize),
            Err(e) if is_eof(&e) || e.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            Err(e) => Err(e),
        }
    }

    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.closed.load(Ordering::SeqCst) {
                return Err(closed_err());
            }
            let ev = Event::new()?;
            let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
            let r = unsafe { WriteFile(self.h, Some(data), None, Some(&mut ov)) };
            let n = self.finish(&ov, r)? as usize;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe write returned 0"));
            }
            data = &data[n..];
        }
        Ok(())
    }

    /// Wake any thread blocked in `read`/`write_all`/`accept` (server or client) and reject further I/O.
    pub fn close_now(&self) {
        self.closed.store(true, Ordering::SeqCst);
        unsafe {
            let _ = SetEvent(self.stop);
            let _ = CancelIoEx(self.h, None);
            let _ = DisconnectNamedPipe(self.h);
        }
    }

    /// Create a server instance. `first` refuses to start if any instance of the name exists.
    pub fn server(name: &str, sec: &UserOnly, first: bool) -> io::Result<Pipe> {
        let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                1 << 16,
                1 << 16,
                0,
                Some(&sec.sa),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Pipe::from_handle(h)
    }

    /// Wait for a client on a server instance.
    pub fn accept(&self) -> io::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_err());
        }
        let ev = Event::new()?;
        let mut ov = OVERLAPPED { hEvent: ev.0, ..Default::default() };
        match unsafe { ConnectNamedPipe(self.h, Some(&mut ov)) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(e) => self.finish(&ov, Err(e)).map(|_| ()),
        }
    }

    /// Connect as a client; waits while all instances are busy. NotFound means no server.
    pub fn connect(name: &str, timeout: Duration) -> io::Result<Pipe> {
        let deadline = Instant::now() + timeout;
        let wname = HSTRING::from(name);
        loop {
            let r = unsafe {
                CreateFileW(
                    &wname,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            };
            match r {
                Ok(h) => return Pipe::from_handle(h),
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "all pipe instances are busy"));
                    }
                    unsafe {
                        let _ = WaitNamedPipeW(&wname, left.as_millis().clamp(1, u32::MAX as u128) as u32);
                    }
                }
                Err(e) => return Err(to_io(e)),
            }
        }
    }

    pub fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0u32;
        unsafe { GetNamedPipeServerProcessId(self.h, &mut pid) }.map_err(to_io)?;
        Ok(pid)
    }

    pub fn client_pid(&self) -> io::Result<u32> {
        let mut pid = 0u32;
        unsafe { GetNamedPipeClientProcessId(self.h, &mut pid) }.map_err(to_io)?;
        Ok(pid)
    }
}

impl io::Read for &Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Pipe::read(self, buf)
    }
}

pub fn process_path(pid: u32) -> io::Result<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(to_io)?;
        let mut buf = vec![0u16; MAX_PATH as usize * 4];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.map_err(to_io)?;
        Ok(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn same_path(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.trim_start_matches(r"\\?\").replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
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
