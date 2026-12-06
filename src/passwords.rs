//! Password generator and DPAPI-encrypted host-indexed store (`%LOCALAPPDATA%\cua-mcp\passwords.json`).
//! Used by `act` `type` steps with `key="gen_password"` / `key="saved_password"` on user-allowed sites.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW};
use windows::core::{HSTRING, PCWSTR};

static STORE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_PASSWORD_LEN: usize = 20;
const DPAPI_PREFIX: &str = "CUA_DPAPI_V1:";
const MAX_PREV_PASSWORDS: usize = 5;

const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const DIGIT: &[u8] = b"23456789";
const SYMBOL: &[u8] = b"!@#$%^&*-_+=";
const ALL: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789!@#$%^&*-_+=";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub password: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_passwords: Vec<String>,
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

fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB { cbData: plain.len() as u32, pbData: plain.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(&input, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
            .map_err(|e| format!("CryptProtectData failed: {e}"))?;
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(slice)
    }
}

fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB { cbData: cipher.len() as u32, pbData: cipher.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
            .map_err(|e| format!("CryptUnprotectData failed: {e}"))?;
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(slice)
    }
}

fn load_entries_checked(dir: &Path) -> Result<BTreeMap<String, Entry>, String> {
    let path = file_path(dir);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }
    let json_text = if let Some(b64) = trimmed.strip_prefix(DPAPI_PREFIX) {
        let cipher = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("decode {}: {e}", path.display()))?;
        let plain = dpapi_unprotect(&cipher).map_err(|e| format!("decrypt {}: {e}", path.display()))?;
        String::from_utf8(plain).map_err(|e| format!("utf8 {}: {e}", path.display()))?
    } else {
        raw
    };
    serde_json::from_str::<BTreeMap<String, Entry>>(&json_text).map_err(|e| format!("parse {}: {e}", path.display()))
}

pub fn list_entries(dir: &Path) -> BTreeMap<String, Entry> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_entries_checked(dir).unwrap_or_default()
}

fn save_entries(dir: &Path, entries: &BTreeMap<String, Entry>) -> Result<PathBuf, String> {
    let _ = std::fs::create_dir_all(dir);
    let path = file_path(dir);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("passwords.json.tmp.{}.{seq}", std::process::id()));
    let json = serde_json::to_string_pretty(entries).map_err(|e| format!("serialize passwords: {e}"))?;
    let cipher = dpapi_protect(json.as_bytes())?;
    let encoded = format!("{DPAPI_PREFIX}{}\n", base64::engine::general_purpose::STANDARD.encode(cipher));
    std::fs::write(&tmp, encoded).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    let r = unsafe {
        MoveFileExW(
            &HSTRING::from(tmp.as_os_str()),
            &HSTRING::from(path.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("save {}: {e}", path.display()));
    }
    Ok(path)
}

/// Generate a strong password for `host`, save it encrypted via DPAPI in `dir/passwords.json`, and return `(password, path)`.
pub fn generate_and_save(dir: &Path, host: &str, url: Option<&str>, login: Option<&str>) -> Result<(String, PathBuf), String> {
    let host = normalize_host(host);
    if host.is_empty() {
        return Err("cannot generate password: page has no host".into());
    }
    let password = generate_password(DEFAULT_PASSWORD_LEN)?;
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = load_entries_checked(dir)?;
    let (prev_login, mut previous_passwords) = match entries.get(&host) {
        Some(prev) => {
            let mut hist = prev.previous_passwords.clone();
            if !prev.password.is_empty() && hist.last().map(String::as_str) != Some(prev.password.as_str()) {
                hist.push(prev.password.clone());
                if hist.len() > MAX_PREV_PASSWORDS {
                    let drop_n = hist.len() - MAX_PREV_PASSWORDS;
                    hist.drain(0..drop_n);
                }
            }
            (prev.login.clone(), hist)
        }
        None => (None, Vec::new()),
    };
    let clean_login = login.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).or(prev_login);
    let clean_url = url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    previous_passwords.retain(|p| p != &password);
    entries.insert(host, Entry { password: password.clone(), previous_passwords, login: clean_login, url: clean_url, updated_at: now });
    let path = save_entries(dir, &entries)?;
    Ok((password, path))
}

/// Look up the previously saved password for `host` in `dir/passwords.json`.
pub fn load_saved(dir: &Path, host: &str) -> Result<String, String> {
    let host = normalize_host(host);
    if host.is_empty() {
        return Err("cannot fill saved password: page has no host".into());
    }
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let entries = load_entries_checked(dir)?;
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
        // On-disk file must be DPAPI-encrypted (never contain plaintext password).
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.starts_with(DPAPI_PREFIX), "expected DPAPI prefix, got {on_disk}");
        assert!(!on_disk.contains(&pw1), "plaintext password leaked to disk");
        // Regenerating keeps the previous password in history instead of silently losing it.
        let (pw1_new, _) = generate_and_save(&dir, "arena.ai", None, None).unwrap();
        assert_ne!(pw1_new, pw1);
        let entries = list_entries(&dir);
        assert_eq!(entries["arena.ai"].password, pw1_new);
        assert_eq!(entries["arena.ai"].previous_passwords, vec![pw1]);
        // Corrupt/unreadable file must fail instead of being silently wiped on next generate or misreported as missing.
        std::fs::write(&path, "CUA_DPAPI_V1:not-valid-base64!!!").unwrap();
        assert!(generate_and_save(&dir, "new.example", None, None).is_err());
        let load_err = load_saved(&dir, "arena.ai").unwrap_err();
        assert!(load_err.contains("decode"), "expected decode error, got: {load_err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "CUA_DPAPI_V1:not-valid-base64!!!");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_generate_and_save_preserves_all_hosts() {
        let dir = std::env::temp_dir().join(format!("cua-pw-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::thread::scope(|s| {
            for i in 0..8 {
                let d = dir.clone();
                s.spawn(move || {
                    let host = format!("site{i}.example");
                    let (pw, _) = generate_and_save(&d, &host, None, None).unwrap();
                    assert_eq!(load_saved(&d, &host).unwrap(), pw);
                });
            }
        });
        let entries = list_entries(&dir);
        assert_eq!(entries.len(), 8, "all 8 concurrent hosts must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
