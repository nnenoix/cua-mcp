//! Password generator and ChaCha20-Poly1305 AEAD host-indexed store (`passwords.json`) for Unix.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};

static STORE_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_PASSWORD_LEN: usize = 20;
const AEAD_PREFIX: &str = "CUA_AEAD_V1:";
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
    getrandom::fill(buf).map_err(|e| format!("getrandom failed: {e}"))
}

fn rand_index(limit: usize, bytes: &mut &[u8]) -> usize {
    if bytes.len() < 4 {
        return 0;
    }
    let v = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    *bytes = &bytes[4..];
    (v as usize) % limit
}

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
    for i in (1..out.len()).rev() {
        let j = rand_index(i + 1, &mut cur);
        out.swap(i, j);
    }
    String::from_utf8(out).map_err(|e| format!("utf8 password: {e}"))
}

fn load_or_create_key(dir: &Path) -> Result<[u8; 32], String> {
    let key_path = dir.join("passwords.key");
    if let Ok(bytes) = std::fs::read(&key_path)
        && bytes.len() == 32
    {
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        return Ok(out);
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    let mut key = [0u8; 32];
    fill_random(&mut key)?;
    let tmp = dir.join(format!("passwords.key.tmp.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    f.write_all(&key).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(f);
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, &key_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("save {}: {e}", key_path.display())
    })?;
    Ok(key)
}

fn seal(dir: &Path, plain: &[u8]) -> Result<Vec<u8>, String> {
    let raw_key = load_or_create_key(dir)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&raw_key));
    let mut nonce_bytes = [0u8; 12];
    fill_random(&mut nonce_bytes)?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plain)
        .map_err(|_| "AEAD encrypt failed".to_string())?;
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn unseal(dir: &Path, blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < 12 + 16 {
        return Err("truncated encrypted password blob".into());
    }
    let raw_key = load_or_create_key(dir)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&raw_key));
    cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| "AEAD decrypt failed (corrupt file or wrong passwords.key)".to_string())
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
    let json_text = if let Some(b64) = trimmed.strip_prefix(AEAD_PREFIX) {
        let blob = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("decode {}: {e}", path.display()))?;
        let plain = unseal(dir, &blob).map_err(|e| format!("decrypt {}: {e}", path.display()))?;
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
    let blob = seal(dir, json.as_bytes())?;
    let encoded = format!("{AEAD_PREFIX}{}\n", base64::engine::general_purpose::STANDARD.encode(blob));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.write_all(encoded.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(f);
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("save {}: {e}", path.display())
    })?;
    Ok(path)
}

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
    fn aead_store_encrypts_and_rotates_passwords() {
        let dir = std::env::temp_dir().join(format!("cua-pw-unix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (p1, path) = generate_and_save(&dir, "Example.COM", Some("https://example.com"), Some("ada")).unwrap();
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.starts_with(AEAD_PREFIX));
        assert!(!disk.contains(&p1), "plaintext password must never hit disk");
        assert_eq!(load_saved(&dir, "example.com").unwrap(), p1);
        let (p2, _) = generate_and_save(&dir, "example.com", None, None).unwrap();
        assert_ne!(p1, p2);
        assert_eq!(load_saved(&dir, "example.com").unwrap(), p2);
        let entries = list_entries(&dir);
        assert_eq!(entries["example.com"].previous_passwords, vec![p1]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
