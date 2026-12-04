//! The Windows account cua-mcp signs in to its child session with. The user types the password
//! once into Windows' own credential window; Windows Credential Manager keeps it (encrypted for
//! this account, never roaming), and the child session connection hands it to Remote Desktop.
//! cua-mcp never prints or logs it.

use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PACK_PROTECTED_CREDENTIALS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CREDUI_INFOW,
    CREDUIWIN_ENUMERATE_CURRENT_USER, CredDeleteW, CredFree, CredReadW, CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW,
    CredWriteW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

const TARGET: &str = "cua-mcp/child-session";

/// UTF-16 that is overwritten with zeros when dropped.
#[derive(Clone)]
pub struct Secret(Vec<u16>);

impl Secret {
    pub fn wide(&self) -> &[u16] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        for c in self.0.iter_mut() {
            unsafe { std::ptr::write_volatile(c, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct Login {
    /// The account as Windows names it (`MicrosoftAccount\name@mail` or `PC\name`).
    pub user: String,
    /// The domain Windows gave separately, often empty.
    pub domain: String,
    pub password: Secret,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login").field("user", &self.user).field("domain", &self.domain).finish_non_exhaustive()
    }
}

/// The saved account, if the user saved one.
pub fn load() -> Option<Login> {
    load_from(TARGET)
}

pub fn save(login: &Login) -> Result<(), String> {
    save_to(TARGET, login)
}

/// Remove the saved account; false if there was none.
pub fn forget() -> bool {
    forget_at(TARGET)
}

fn load_from(target: &str) -> Option<Login> {
    let mut p: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe { CredReadW(&HSTRING::from(target), CRED_TYPE_GENERIC, None, &mut p) }.ok()?;
    let c = unsafe { &*p };
    let blob = unsafe { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize) };
    let password = Secret(blob.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect());
    let user = unsafe { c.UserName.to_string() }.unwrap_or_default();
    unsafe {
        std::ptr::write_bytes(c.CredentialBlob, 0, c.CredentialBlobSize as usize);
        CredFree(p as *const _);
    }
    let (domain, user) = match user.split_once('\n') {
        Some((d, u)) => (d.to_string(), u.to_string()),
        None => (String::new(), user),
    };
    Some(Login { user, domain, password })
}

fn save_to(target: &str, login: &Login) -> Result<(), String> {
    let mut blob: Vec<u8> = login.password.wide().iter().flat_map(|c| c.to_le_bytes()).collect();
    let target = HSTRING::from(target);
    // Credential Manager has one user name field: a separate domain rides in front of it.
    let user = HSTRING::from(if login.domain.is_empty() { login.user.clone() } else { format!("{}\n{}", login.domain, login.user) });
    let comment = HSTRING::from("cua-mcp: the Windows sign-in of its background child session");
    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_ptr() as *mut u16),
        Comment: PWSTR(comment.as_ptr() as *mut u16),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_ptr() as *mut u16),
        ..Default::default()
    };
    let r = unsafe { CredWriteW(&cred, 0) };
    for b in blob.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    r.map_err(|e| format!("Windows Credential Manager: {e}"))
}

fn forget_at(target: &str) -> bool {
    unsafe { CredDeleteW(&HSTRING::from(target), CRED_TYPE_GENERIC, None) }.is_ok()
}

/// Windows' own credential window for the signed-in account: the user types the password there.
pub fn prompt(message: &str) -> Result<Login, String> {
    let caption = HSTRING::from("cua-mcp");
    let text = HSTRING::from(message);
    let info = CREDUI_INFOW {
        cbSize: std::mem::size_of::<CREDUI_INFOW>() as u32,
        pszMessageText: PCWSTR(text.as_ptr()),
        pszCaptionText: PCWSTR(caption.as_ptr()),
        ..Default::default()
    };
    let mut package = 0u32;
    let mut out: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut out_len = 0u32;
    let r = unsafe { CredUIPromptForWindowsCredentialsW(Some(&info), 0, &mut package, None, 0, &mut out, &mut out_len, None, CREDUIWIN_ENUMERATE_CURRENT_USER) };
    match r {
        0 => {}
        1223 => return Err("the password window was closed".into()),
        e => return Err(format!("the Windows password window failed ({})", windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(e)))),
    }
    let mut user = vec![0u16; 514];
    let mut domain = vec![0u16; 338];
    let mut password = Secret(vec![0u16; 514]);
    let (mut ul, mut dl, mut pl) = (user.len() as u32, domain.len() as u32, password.0.len() as u32);
    let unpacked = unsafe {
        CredUnPackAuthenticationBufferW(
            CRED_PACK_PROTECTED_CREDENTIALS,
            out,
            out_len,
            Some(PWSTR(user.as_mut_ptr())),
            &mut ul,
            Some(PWSTR(domain.as_mut_ptr())),
            Some(&mut dl),
            Some(PWSTR(password.0.as_mut_ptr())),
            &mut pl,
        )
    };
    unsafe {
        std::ptr::write_bytes(out as *mut u8, 0, out_len as usize);
        windows::Win32::System::Com::CoTaskMemFree(Some(out));
    }
    unpacked.map_err(|e| format!("reading the Windows password window: {e}"))?;
    let end = |v: &[u16]| v.iter().position(|c| *c == 0).unwrap_or(v.len());
    let text = |v: &[u16]| String::from_utf16_lossy(&v[..end(v)]);
    if end(&password.0) == 0 {
        return Err("the password was empty".into());
    }
    Ok(Login { user: text(&user), domain: text(&domain), password: Secret(password.0[..end(&password.0)].to_vec()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_login_comes_back_whole_and_is_gone_after_forget() {
        let target = format!("cua-mcp/test-{}", std::process::id());
        let pw: Vec<u16> = "pä ss\u{1F511}".encode_utf16().collect();
        for domain in ["", "MicrosoftAccount"] {
            let login = Login { user: "someone@example.com".into(), domain: domain.into(), password: Secret(pw.clone()) };
            save_to(&target, &login).unwrap();
            let back = load_from(&target).expect("saved");
            assert_eq!((back.user.as_str(), back.domain.as_str(), back.password.wide()), ("someone@example.com", domain, pw.as_slice()));
            assert!(forget_at(&target));
            assert!(load_from(&target).is_none());
            assert!(!forget_at(&target));
        }
    }

    #[test]
    fn a_login_never_prints_its_password() {
        let login = Login { user: "u".into(), domain: String::new(), password: Secret("hunter2".encode_utf16().collect()) };
        assert!(!format!("{login:?}").contains("hunter2"));
    }
}
