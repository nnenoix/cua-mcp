//! Identity and access: the current user's SID, user-only security descriptors, secrets.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR};

/// This process's TOKEN_USER, in a buffer that holds its SID.
fn token_user() -> Result<Vec<u8>, String> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).map_err(|e| format!("OpenProcessToken: {e}"))?;
        let mut len = 0u32;
        let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let r = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr().cast()), len, &mut len);
        let _ = CloseHandle(tok);
        r.map_err(|e| format!("GetTokenInformation: {e}"))?;
        Ok(buf)
    }
}

pub fn user_sid() -> Result<String, String> {
    let buf = token_user()?;
    unsafe {
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(tu.User.Sid, &mut s).map_err(|e| format!("ConvertSidToStringSid: {e}"))?;
        let out = s.to_string().map_err(|e| e.to_string());
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

/// Let this user's other processes see which program this process is (its image path). An
/// elevated process admits only administrators and its own sign-in, so the session agent (not
/// elevated, signed in to the child session) could not check that its pipe leads to its master.
pub fn let_user_see_self() -> Result<(), String> {
    use windows::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_KERNEL_OBJECT, SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
        TRUSTEE_W,
    };
    use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE};
    use windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    let buf = token_user()?;
    unsafe {
        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let mut dacl = std::ptr::null_mut::<ACL>();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(GetCurrentProcess(), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, Some(&mut sd))
            .ok()
            .map_err(|e| format!("GetSecurityInfo: {e}"))?;
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: PROCESS_QUERY_LIMITED_INFORMATION.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W { TrusteeForm: TRUSTEE_IS_SID, TrusteeType: TRUSTEE_IS_USER, ptstrName: PWSTR(sid.0.cast()), ..Default::default() },
        };
        let mut wider = std::ptr::null_mut::<ACL>();
        let r = SetEntriesInAclW(Some(&[entry]), Some(dacl), &mut wider).ok().map_err(|e| format!("SetEntriesInAcl: {e}"));
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        r?;
        let r = SetSecurityInfo(GetCurrentProcess(), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(wider), None)
            .ok()
            .map_err(|e| format!("SetSecurityInfo: {e}"));
        let _ = LocalFree(Some(HLOCAL(wider.cast())));
        r
    }
}

/// Integrity levels: the last sub-authority (RID) of a token's mandatory label, S-1-16-RID.
pub const LOW_RID: u32 = 0x1000;
pub const MEDIUM_RID: u32 = 0x2000;
pub const HIGH_RID: u32 = 0x3000;
pub const SYSTEM_RID: u32 = 0x4000;

/// What this process can learn of another process's integrity level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Integrity {
    /// Read from its token.
    Level(u32),
    /// The process let this one query it, but its token refused.
    TokenRefused,
    /// Nothing could be read.
    Unknown,
}

/// The integrity RID of an open token.
fn token_integrity(tok: HANDLE) -> Option<u32> {
    use windows::Win32::Security::{GetSidSubAuthority, GetSidSubAuthorityCount, TOKEN_MANDATORY_LABEL, TokenIntegrityLevel};
    unsafe {
        let mut len = 0u32;
        let _ = GetTokenInformation(tok, TokenIntegrityLevel, None, 0, &mut len);
        // u64 words keep the label's SID pointer aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        GetTokenInformation(tok, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), len, &mut len).ok()?;
        let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let n = *GetSidSubAuthorityCount(sid);
        (n > 0).then(|| *GetSidSubAuthority(sid, n as u32 - 1))
    }
}

/// This process's integrity RID.
pub fn own_integrity() -> Option<u32> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).ok()?;
        let level = token_integrity(tok);
        let _ = CloseHandle(tok);
        level
    }
}

/// Whether the current process token carries the UIAccess privilege (`uiAccess="true"`).
pub fn own_uiaccess() -> Option<bool> {
    use windows::Win32::Security::TokenUIAccess;
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).ok()?;
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let ok = GetTokenInformation(tok, TokenUIAccess, Some((&mut val as *mut u32).cast()), len, &mut len).is_ok();
        let _ = CloseHandle(tok);
        ok.then_some(val != 0)
    }
}

/// Another process's integrity level, as far as this process may read it.
pub fn integrity_of(pid: u32) -> Integrity {
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return Integrity::Unknown };
        let mut tok = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut tok);
        let _ = CloseHandle(process);
        match opened {
            Ok(()) => {
                let level = token_integrity(tok);
                let _ = CloseHandle(tok);
                level.map_or(Integrity::Unknown, Integrity::Level)
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Integrity::TokenRefused,
            Err(_) => Integrity::Unknown,
        }
    }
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

/// UIPI (User Interface Privilege Isolation): input and window messages reach only processes at
/// or below the sender's integrity level. A process that admits a non-elevated caller's query
/// but refuses it its token runs elevated or as SYSTEM, so that counts as above.
pub fn uipi_blocks(ours: u32, target: Integrity) -> bool {
    match target {
        Integrity::Level(theirs) => theirs > ours,
        Integrity::TokenRefused => ours < HIGH_RID,
        Integrity::Unknown => false,
    }
}

/// Why a process at integrity `ours` cannot drive `app`'s windows; None when it can or that
/// cannot be told.
pub fn uipi_refusal(app: &str, ours: u32, target: Integrity) -> Option<String> {
    if !uipi_blocks(ours, target) {
        return None;
    }
    let theirs = match target {
        Integrity::Level(t) => format!("at {} integrity", level_name(t)),
        _ => "elevated".to_string(),
    };
    Some(format!(
        "{app} runs {theirs}, above cua-mcp ({} integrity): Windows UIPI (User Interface Privilege Isolation) keeps a process from sending input or window messages to a higher one, so actions on this window would not reach it. Run cua-mcp as administrator (or with uiAccess), use {app}'s local API/CLI, or start {app} without elevation.",
        level_name(ours)
    ))
}

/// A security descriptor whose DACL grants access to the current user only.
pub struct UserOnly {
    sd: PSECURITY_DESCRIPTOR,
    pub sa: SECURITY_ATTRIBUTES,
}

impl UserOnly {
    pub fn new() -> Result<UserOnly, String> {
        let sddl = format!("D:P(A;;GA;;;{})", user_sid()?);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)
                .map_err(|e| format!("security descriptor: {e}"))?;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        Ok(UserOnly { sd, sa })
    }
}

impl Drop for UserOnly {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.sd.0)));
        }
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let st = unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert!(st.is_ok(), "BCryptGenRandom failed: {st:?}");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read the persistent secret at `path`, creating it (user-only DACL) on first use.
pub fn persistent_secret(path: &Path) -> Result<String, String> {
    if let Ok(s) = std::fs::read_to_string(path) {
        let s = s.trim().to_string();
        if s.len() >= 32 {
            return Ok(s);
        }
    }
    use windows::Win32::Storage::FileSystem::{CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, WriteFile};
    let secret = random_hex(32);
    let sec = UserOnly::new()?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    unsafe {
        let h = CreateFileW(
            &HSTRING::from(path.as_os_str()),
            windows::Win32::Foundation::GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            Some(&sec.sa),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|e| format!("create {}: {e}", path.display()))?;
        let r = WriteFile(h, Some(secret.as_bytes()), None, None);
        let _ = CloseHandle(h);
        r.map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(secret)
}

/// Constant-time comparison for secrets.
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
    fn sid_looks_like_a_user_sid() {
        let sid = user_sid().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{sid}");
    }

    #[test]
    fn random_hex_is_random() {
        let a = random_hex(32);
        assert_eq!(a.len(), 64);
        assert_ne!(a, random_hex(32));
    }

    /// An impersonation token like the session agent's: this user at medium integrity, without
    /// the administrators group and without this process's sign-in (the agent has its own).
    fn agent_like_token() -> HANDLE {
        use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
        use windows::Win32::Security::{
            CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetLengthSid, PSID, SID_AND_ATTRIBUTES, SecurityImpersonation,
            SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_MANDATORY_LABEL, TokenImpersonation,
            TokenIntegrityLevel, TokenLogonSid,
        };
        unsafe {
            let mut own = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY, &mut own).unwrap();
            let mut len = 0u32;
            let _ = GetTokenInformation(own, TokenLogonSid, None, 0, &mut len);
            let mut logon = vec![0u8; len as usize];
            GetTokenInformation(own, TokenLogonSid, Some(logon.as_mut_ptr().cast()), len, &mut len).unwrap();
            let logon_sid = (*(logon.as_ptr() as *const TOKEN_GROUPS)).Groups[0].Sid;
            let mut admins = PSID::default();
            ConvertStringSidToSidW(windows::core::w!("S-1-5-32-544"), &mut admins).unwrap();
            let disable = [SID_AND_ATTRIBUTES { Sid: admins, Attributes: 0 }, SID_AND_ATTRIBUTES { Sid: logon_sid, Attributes: 0 }];
            let mut restricted = HANDLE::default();
            CreateRestrictedToken(own, DISABLE_MAX_PRIVILEGE, Some(&disable), None, None, &mut restricted).unwrap();
            let mut imp = HANDLE::default();
            DuplicateTokenEx(restricted, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenImpersonation, &mut imp).unwrap();
            let mut medium = PSID::default();
            ConvertStringSidToSidW(windows::core::w!("S-1-16-8192"), &mut medium).unwrap();
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES { Sid: medium, Attributes: windows::Win32::System::SystemServices::SE_GROUP_INTEGRITY as u32 },
            };
            let size = std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(medium);
            SetTokenInformation(imp, TokenIntegrityLevel, (&label as *const TOKEN_MANDATORY_LABEL).cast(), size).unwrap();
            for sid in [admins, medium] {
                let _ = LocalFree(Some(HLOCAL(sid.0)));
            }
            let _ = CloseHandle(restricted);
            let _ = CloseHandle(own);
            imp
        }
    }

    /// Run by the test below in a process of its own: a process may always open itself.
    #[test]
    #[ignore = "helper of a_non_elevated_process_of_this_user_can_tell_which_program_this_is"]
    fn helper_lets_its_user_see_it() {
        use windows::Win32::Security::Authorization::{SE_KERNEL_OBJECT, SetSecurityInfo};
        use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION};
        if std::env::var_os("CUA_SEE_SELF_HELPER").is_none() {
            return;
        }
        // The DACL an elevated process gets (a parent may hand it a wider one: Git Bash adds the user).
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(windows::core::w!("D:P(A;;GA;;;BA)(A;;GA;;;SY)"), SDDL_REVISION_1, &mut sd, None).unwrap();
            let (mut present, mut dacl, mut defaulted) = (windows::core::BOOL(0), std::ptr::null_mut::<ACL>(), windows::core::BOOL(0));
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted).unwrap();
            SetSecurityInfo(GetCurrentProcess(), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, None, None, Some(dacl), None)
                .ok()
                .unwrap();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        let_user_see_self().unwrap();
        println!("helper ready");
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    #[test]
    fn a_non_elevated_process_of_this_user_can_tell_which_program_this_is() {
        use std::io::{BufRead, BufReader};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        let exe = std::env::current_exe().unwrap();
        let mut helper = Command::new(&exe)
            .args(["--exact", "security::tests::helper_lets_its_user_see_it", "--ignored", "--nocapture"])
            .env("CUA_SEE_SELF_HELPER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        let mut out = BufReader::new(helper.stdout.take().unwrap());
        let mut line = String::new();
        while out.read_line(&mut line).unwrap_or(0) > 0 && !line.contains("helper ready") {
            line.clear();
        }
        let pid = helper.id();
        let seen = std::thread::spawn(move || unsafe {
            let tok = agent_like_token();
            windows::Win32::System::Threading::SetThreadToken(None, Some(tok)).unwrap();
            let seen = crate::transport::pipe::process_path(pid);
            let _ = windows::Win32::Security::RevertToSelf();
            let _ = CloseHandle(tok);
            seen.map_err(|e| e.to_string())
        })
        .join()
        .unwrap();
        drop(helper.stdin.take());
        let _ = helper.wait();
        assert!(seen.as_deref().is_ok_and(|p| crate::transport::pipe::same_path(p, &exe.to_string_lossy())), "{seen:?}");
    }

    #[test]
    fn uipi_blocks_only_a_target_above_this_process() {
        assert!(uipi_blocks(MEDIUM_RID, Integrity::Level(HIGH_RID)), "an elevated app");
        assert!(uipi_blocks(HIGH_RID, Integrity::Level(SYSTEM_RID)), "a system process, even for an elevated caller");
        assert!(!uipi_blocks(MEDIUM_RID, Integrity::Level(MEDIUM_RID)), "the same level");
        assert!(!uipi_blocks(MEDIUM_RID, Integrity::Level(LOW_RID)), "an AppContainer app below");
        assert!(!uipi_blocks(HIGH_RID, Integrity::Level(MEDIUM_RID)), "an elevated caller drives a normal app");
    }

    #[test]
    fn a_token_refused_to_a_non_elevated_caller_counts_as_elevated() {
        assert!(uipi_blocks(MEDIUM_RID, Integrity::TokenRefused));
        assert!(!uipi_blocks(HIGH_RID, Integrity::TokenRefused), "an elevated caller cannot tell");
        assert!(!uipi_blocks(MEDIUM_RID, Integrity::Unknown), "a process that cannot be read is not refused");
    }

    #[test]
    fn this_process_reads_its_own_integrity_level() {
        let ours = own_integrity().expect("own token");
        assert!((LOW_RID..=SYSTEM_RID).contains(&ours), "{ours:#x}");
        assert_eq!(integrity_of(std::process::id()), Integrity::Level(ours));
        assert_eq!(integrity_of(0xFFFF_FFFC), Integrity::Unknown, "no such process");
    }

    #[test]
    fn the_uipi_refusal_names_the_cause_and_the_way_out() {
        let why = uipi_refusal("regedit.exe", MEDIUM_RID, Integrity::Level(HIGH_RID)).expect("refused");
        for part in ["regedit.exe", "high integrity", "medium", "UIPI", "as administrator", "without elevation"] {
            assert!(why.contains(part), "{part}: {why}");
        }
        let why = uipi_refusal("app.exe", MEDIUM_RID, Integrity::TokenRefused).expect("refused");
        assert!(why.contains("app.exe runs elevated"), "{why}");
        assert_eq!(uipi_refusal("notepad.exe", MEDIUM_RID, Integrity::Level(MEDIUM_RID)), None);
        assert_eq!(level_name(0x2100), "medium");
        assert_eq!(level_name(0x5000), "system");
    }

    #[test]
    fn secret_persists() {
        let p = std::env::temp_dir().join(format!("cua-secret-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let s1 = persistent_secret(&p).unwrap();
        let s2 = persistent_secret(&p).unwrap();
        assert_eq!(s1, s2);
        assert!(same_secret(&s1, &s2));
        assert!(!same_secret(&s1, "x"));
        let _ = std::fs::remove_file(&p);
    }
}
