//! Unix identity, permissions (`0700`/`0600`), CSPRNG secrets, and constant-time comparison.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const LOW_RID: u32 = 0x1000;
pub const MEDIUM_RID: u32 = 0x2000;
pub const HIGH_RID: u32 = 0x3000;
pub const SYSTEM_RID: u32 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Integrity {
    Level(u32),
    TokenRefused,
    Unknown,
}

pub fn user_sid() -> Result<String, String> {
    Ok(format!("uid-{}", unsafe { libc::geteuid() }))
}

pub fn let_user_see_self() -> Result<(), String> {
    Ok(())
}

pub fn own_integrity() -> Option<u32> {
    Some(if unsafe { libc::geteuid() } == 0 { HIGH_RID } else { MEDIUM_RID })
}

pub fn own_uiaccess() -> Option<bool> {
    Some(false)
}

pub fn level_name(rid: u32) -> &'static str {
    match rid {
        r if r < LOW_RID => "untrusted",
        r if r < MEDIUM_RID => "low",
        r if r < HIGH_RID => "medium",
        r if r < SYSTEM_RID => "high",
        _ => "system",
    }
}

pub struct UserOnly {
    pub uid: u32,
}

impl UserOnly {
    pub fn new() -> Result<UserOnly, String> {
        Ok(UserOnly { uid: unsafe { libc::geteuid() } })
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("getrandom failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read the persistent secret at `path`, creating it (`0600` user-only) on first use.
pub fn persistent_secret(path: &Path) -> Result<String, String> {
    if let Ok(s) = std::fs::read_to_string(path) {
        let s = s.trim().to_string();
        if s.len() >= 32 {
            return Ok(s);
        }
    }
    let secret = random_hex(32);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    f.write_all(secret.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(f);
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {}: {e}", path.display())
    })?;
    Ok(secret)
}

pub fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_is_random_and_secret_is_0600() {
        let a = random_hex(32);
        assert_eq!(a.len(), 64);
        assert_ne!(a, random_hex(32));
        let dir = std::env::temp_dir().join(format!("cua-sec-unix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("http-token");
        let s1 = persistent_secret(&p).unwrap();
        let s2 = persistent_secret(&p).unwrap();
        assert_eq!(s1, s2);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(same_secret(&s1, &s2));
        assert!(!same_secret(&s1, "wrong"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
