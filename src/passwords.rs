//! Password generator and plaintext host-indexed store (`%LOCALAPPDATA%\cua-mcp\passwords.json`).
//! Used by `act` `type` steps with `key="gen_password"` / `key="saved_password"` on user-allowed sites.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

pub const DEFAULT_PASSWORD_LEN: usize = 20;

const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGIT: &[u8] = b"23456789";
const SYMBOL: &[u8] = b"!@#$%^&*-_+=";
const ALL: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789!@#$%^&*-_+=";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub updated_at: u64,
}

pub fn file_path(dir: &Path) -> PathBuf {
    dir.join("passwords.json")
}

pub fn normalize_host(host: &str) -> String {
    host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase()
}

fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    let status = unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_ok() {
        Ok(())
    } else {
        Err(format!("BCryptGenRandom failed: {status:?}"))
    }
}

fn rand_index(limit: usize, bytes: &mut &[u8]) -> usize {
    if bytes.len() < 4 {
        return 0;
    }
    let v = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    *bytes = &bytes[4..];
    (v as usize) % limit
}

/// Generate a strong random password with at least one lowercase, uppercase, digit, and symbol.
pub fn generate_password(len: usize) -> Result<String, String> {
    let len = len.max(12);
    let mut raw = vec![0u8; len * 8 + 32];
    fill_random(&mut raw)?;
    let mut cur: &[u8] = &raw;
    let mut out = Vec::with_capacity(len);
    out.push(LOWER[rand_index(LOWER.len(), &mut cur)]);
    out.push(UPPER[rand_index(UPPER.len(), &mut cur)]);
    out.push(DIGIT[rand_index(DIGIT.len(), &mut cur)]);
    out.push(SYMBOL[rand_index(SYMBOL.len(), &mut cur)]);
    while out.len() < len {
        out.push(ALL[rand_index(ALL.len(), &mut cur)]);
    }
    // Fisher-Yates shuffle using CSPRNG bytes.
    for i in (1..out.len()).rev() {
        let j = rand_index(i + 1, &mut cur);
        out.swap(i, j);
    }
    String::from_utf8(out).map_err(|e| format!("utf8 password: {e}"))
}

pub fn list_entries(dir: &Path) -> BTreeMap<String, Entry> {
    let path = file_path(dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<BTreeMap<String, Entry>>(&s).ok())
        .unwrap_or_default()
}

fn save_entries(dir: &Path, entries: &BTreeMap<String, Entry>) -> Result<PathBuf, String> {
    let _ = std::fs::create_dir_all(dir);
    let path = file_path(dir);
    let tmp = dir.join(format!("passwords.json.tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(entries).map_err(|e| format!("serialize passwords: {e}"))?;
    std::fs::write(&tmp, format!("{json}\n")).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    if std::fs::rename(&tmp, &path).is_err() {
        std::fs::copy(&tmp, &path).map_err(|e| format!("save {}: {e}", path.display()))?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(path)
}

/// Generate a strong password for `host`, save it in `dir/passwords.json`, and return `(password, path)`.
pub fn generate_and_save(dir: &Path, host: &str, url: Option<&str>, login: Option<&str>) -> Result<(String, PathBuf), String> {
    let host = normalize_host(host);
    if host.is_empty() {
        return Err("cannot generate password: page has no host".into());
    }
    let password = generate_password(DEFAULT_PASSWORD_LEN)?;
    let mut entries = list_entries(dir);
    let prev_login = entries.get(&host).and_then(|e| e.login.clone());
    let clean_login = login.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).or(prev_login);
    let clean_url = url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    entries.insert(host, Entry { password: password.clone(), login: clean_login, url: clean_url, updated_at: now });
    let path = save_entries(dir, &entries)?;
    Ok((password, path))
}

/// Look up the previously saved password for `host` in `dir/passwords.json`.
pub fn load_saved(dir: &Path, host: &str) -> Result<String, String> {
    let host = normalize_host(host);
    if host.is_empty() {
        return Err("cannot fill saved password: page has no host".into());
    }
    let entries = list_entries(dir);
    entries
        .get(&host)
        .map(|e| e.password.clone())
        .ok_or_else(|| format!("no saved password for {host} in {}; generate one first with key=\"gen_password\"", file_path(dir).display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_passwords_meet_complexity_and_vary() {
        let a = generate_password(DEFAULT_PASSWORD_LEN).unwrap();
        let b = generate_password(DEFAULT_PASSWORD_LEN).unwrap();
        assert_eq!(a.len(), DEFAULT_PASSWORD_LEN);
        assert_ne!(a, b);
        assert!(a.bytes().any(|c| LOWER.contains(&c)));
        assert!(a.bytes().any(|c| UPPER.contains(&c)));
        assert!(a.bytes().any(|c| DIGIT.contains(&c)));
        assert!(a.bytes().any(|c| SYMBOL.contains(&c)));
    }

    #[test]
    fn generate_save_and_load_round_trips_per_host() {
        let dir = std::env::temp_dir().join(format!("cua-pw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (pw1, path) = generate_and_save(&dir, "Arena.AI", Some("https://arena.ai/auth"), Some("me@example.com")).unwrap();
        assert!(path.exists());
        assert_eq!(load_saved(&dir, "arena.ai").unwrap(), pw1);
        let (pw2, _) = generate_and_save(&dir, "other.example", None, None).unwrap();
        assert_eq!(load_saved(&dir, "arena.ai").unwrap(), pw1);
        assert_eq!(load_saved(&dir, "other.example").unwrap(), pw2);
        assert!(load_saved(&dir, "missing.example").is_err());
        let entries = list_entries(&dir);
        assert_eq!(entries["arena.ai"].login.as_deref(), Some("me@example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
