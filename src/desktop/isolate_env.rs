//! Profile and environment isolation for apps started inside `target isolate` (hidden desktop or
//! child session): keeps a second copy of a single-instance app (VS Code, Telegram, Discord,
//! Chrome...) from finding the user's open instance through shared profile files and raising it
//! onto the user's screen.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::win;
use super::pe::Pe;

/// Single-instance Chromium / Electron executables that honor `--user-data-dir`.
const CHROMIUM_APPS: &[&str] = &[
    "antigravity.exe",
    "brave.exe",
    "chrome.exe",
    "claude.exe",
    "code - insiders.exe",
    "code.exe",
    "cursor.exe",
    "discord.exe",
    "electron.exe",
    "ms-teams.exe",
    "msedge.exe",
    "notion.exe",
    "obsidian.exe",
    "opera.exe",
    "slack.exe",
    "spotify.exe",
    "teams.exe",
    "vivaldi.exe",
];

const VSCODE_FAMILY: &[&str] = &["code.exe", "code - insiders.exe", "cursor.exe"];
const BROWSER_FAMILY: &[&str] = &["chrome.exe", "msedge.exe", "brave.exe", "vivaldi.exe", "opera.exe"];
const WORKDIR_APPS: &[&str] = &["telegram.exe"];
const GLOBAL_MUTEX_APPS: &[&str] = &["steam.exe", "docker desktop.exe", "ngenuity.exe"];

/// Launch adjustments for an isolated app start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedPlan {
    pub args: String,
    /// When set, `APPDATA`, `LOCALAPPDATA`, `TEMP`, `TMP` overrides for `CreateProcessW`.
    pub env: Option<Vec<(String, String)>>,
    /// Directory created as Chromium `--user-data-dir` (needs `chrome::prepare_profile` for browsers).
    pub browser_profile: Option<PathBuf>,
    /// Directories to ensure exist before spawning.
    pub dirs: Vec<PathBuf>,
    /// One-line explanation for `note:` when isolation redirected the app's profile.
    pub note: Option<String>,
    /// `DevToolsActivePort` the app writes when it got `--remote-debugging-port=0` in our profile.
    pub devtools_port_file: Option<PathBuf>,
}

impl IsolatedPlan {
    /// The `note:` for the launched window: the isolation note, then the loopback CDP port the app opened.
    pub fn launch_note(&self, cdp_port: Option<u16>) -> Option<String> {
        let cdp = cdp_port.map(|p| format!("CDP on 127.0.0.1:{p}: target attach_cdp gives its pages as c* targets for in-renderer clicks"));
        let notes: Vec<String> = self.note.iter().cloned().chain(cdp).collect();
        (!notes.is_empty()).then(|| notes.join("; "))
    }
}

/// Throwaway profiles of isolated launches; only apps whose profile lies here get automatic CDP.
pub fn profiles_root(data_dir: &Path) -> PathBuf {
    data_dir.join("iso-profiles")
}

/// A Chromium browser or an Electron app, by what the file exports and imports. A name alone decides for a file that
/// cannot be read and for browsers, whose launchers hold no engine.
pub fn is_chromium_app(exe: &str) -> bool {
    let (path, name) = (Path::new(exe), win::exe_name(exe).to_ascii_lowercase());
    let known = CHROMIUM_APPS.contains(&name.as_str());
    if known && BROWSER_FAMILY.contains(&name.as_str()) {
        return true;
    }
    match Pe::open(path) {
        Some(pe) => is_engine(pe, known) || squirrel_apps(path).iter().filter_map(|e| Pe::open(e)).any(|pe| is_engine(pe, known)),
        None => known,
    }
}

/// The main executable of Chromium or Electron, the ones sure to take `--user-data-dir` and `--remote-debugging-port`.
/// All of Chromium's tools export `GetHandleVerifier`, and Firefox and Qt WebEngine use its sandbox too; only Electron
/// adds libuv (in a `node.dll` before version 4), and only a browser links its `chrome_elf.dll`. A CEF program parses
/// its arguments its own way, so it has to be `known`.
fn is_engine(mut pe: Pe, known: bool) -> bool {
    let dlls = pe.imports();
    let links = |name: &str| dlls.iter().any(|d| d == name);
    if links("libcef.dll") {
        return known;
    }
    let electron = pe.exports("uv_run") || links("node.dll");
    let browser = pe.exports("IsSandboxedProcess") && dlls.iter().any(|d| d.ends_with("_elf.dll"));
    (electron || browser) && pe.exports("GetHandleVerifier")
}

/// Squirrel installs the app into `app-<version>` beside `Update.exe`; the exe next to them only starts it.
fn squirrel_apps(exe: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name()) else { return Vec::new() };
    if !dir.join("Update.exe").is_file() {
        return Vec::new();
    }
    let versions = std::fs::read_dir(dir).into_iter().flatten().flatten();
    versions.filter(|e| e.file_name().to_string_lossy().starts_with("app-")).map(|e| e.path().join(name)).collect()
}

/// Split `args` into tokens respecting Windows `\"` escaping, double quotes, and an unquoted `--` separator.
fn flag_tokens(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut open = false;
    let mut has_quote = false;
    let mut backslashes = 0usize;
    for c in args.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                open = true;
            }
            '"' => {
                cur.extend(std::iter::repeat_n('\\', backslashes / 2));
                open = true;
                has_quote = true;
                if backslashes.is_multiple_of(2) {
                    quoted = !quoted;
                } else {
                    cur.push('"');
                }
                backslashes = 0;
            }
            c if c.is_whitespace() && !quoted => {
                if backslashes > 0 {
                    cur.extend(std::iter::repeat_n('\\', backslashes));
                    backslashes = 0;
                }
                if open {
                    if !has_quote && cur == "--" {
                        return out;
                    }
                    out.push(std::mem::take(&mut cur));
                    open = false;
                    has_quote = false;
                }
            }
            c => {
                if backslashes > 0 {
                    cur.extend(std::iter::repeat_n('\\', backslashes));
                    backslashes = 0;
                }
                cur.push(c);
                open = true;
            }
        }
    }
    if backslashes > 0 {
        cur.extend(std::iter::repeat_n('\\', backslashes));
    }
    if open && (has_quote || cur != "--") {
        out.push(cur);
    }
    out
}

/// Switch name without `--`, `-`, or `/` prefix and without any `=value` suffix.
fn switch_name(tok: &str) -> Option<&str> {
    let bare = tok.strip_prefix("--").or_else(|| tok.strip_prefix(['-', '/']))?;
    Some(bare.split_once('=').map_or(bare, |(k, _)| k))
}

/// Chromium on Windows also takes `-` and `/` switch prefixes.
fn has_profile_flag(args: &str) -> bool {
    flag_tokens(args).iter().any(|t| {
        if switch_name(t).is_some_and(|name| name.eq_ignore_ascii_case("user-data-dir")) {
            return true;
        }
        let bare = t.strip_prefix("--").or_else(|| t.strip_prefix('-'));
        bare.is_some_and(|b| b.split_once('=').map_or(b, |(k, _)| k).eq_ignore_ascii_case("workdir"))
    })
}

fn has_debugging_flag(args: &str) -> bool {
    flag_tokens(args)
        .iter()
        .filter_map(|t| switch_name(t))
        .any(|name| name.to_ascii_lowercase().starts_with("remote-debugging-"))
}

fn has_new_window_flag(args: &str) -> bool {
    flag_tokens(args).iter().any(|t| t.eq_ignore_ascii_case("--new-window"))
}

fn slug_of(exe_name: &str) -> String {
    let stem = exe_name.strip_suffix(".exe").or_else(|| exe_name.strip_suffix(".EXE")).unwrap_or(exe_name);
    let s: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() { "app".into() } else { trimmed.to_string() }
}

fn quote_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.contains(' ') { format!("\"{s}\"") } else { s.into_owned() }
}

/// Compute launch arguments and profile environment overrides for starting `exe` in isolation.
pub fn plan(exe: &str, args: &str, another_instance_running: bool, data_dir: &Path) -> IsolatedPlan {
    let name = win::exe_name(exe);
    let lower = name.to_ascii_lowercase();
    let root = profiles_root(data_dir).join(slug_of(&name));
    let chromium = is_chromium_app(exe);
    let custom_profile = has_profile_flag(args);

    let mut out_args = args.to_string();
    let mut dirs = Vec::new();
    let mut browser_profile = None;
    let mut devtools_port_file = None;
    let mut redirected = false;

    if chromium && !custom_profile {
        let user_data = root.join("user-data");
        dirs.push(user_data.clone());
        let mut extra = format!("--user-data-dir={}", quote_path(&user_data));
        if VSCODE_FAMILY.contains(&lower.as_str()) && !has_new_window_flag(args) {
            extra.push_str(" --new-window");
        }
        // Port 0: Chromium binds a free loopback port and writes it to DevToolsActivePort in this profile.
        if !has_debugging_flag(args) {
            extra.push_str(" --remote-debugging-port=0");
            devtools_port_file = Some(user_data.join(crate::web::app_cdp::DEVTOOLS_ACTIVE_PORT));
        }
        // Prepend profile flags before caller args so a `--` positional separator never swallows them.
        out_args = if out_args.trim().is_empty() { extra } else { format!("{extra} {out_args}") };
        if BROWSER_FAMILY.contains(&lower.as_str()) {
            browser_profile = Some(user_data);
        }
        redirected = true;
    } else if WORKDIR_APPS.contains(&lower.as_str()) && !custom_profile {
        let workdir = root.join("workdir");
        dirs.push(workdir.clone());
        let extra = format!("-workdir {}", quote_path(&workdir));
        out_args = if out_args.trim().is_empty() { extra } else { format!("{extra} {out_args}") };
        redirected = true;
    }

    let env = if another_instance_running && !custom_profile {
        let roaming = root.join("Roaming");
        let local = root.join("Local");
        let temp = root.join("Temp");
        dirs.push(roaming.clone());
        dirs.push(local.clone());
        dirs.push(temp.clone());
        redirected = true;
        Some(vec![
            ("APPDATA".into(), roaming.to_string_lossy().into_owned()),
            ("LOCALAPPDATA".into(), local.to_string_lossy().into_owned()),
            ("TEMP".into(), temp.to_string_lossy().into_owned()),
            ("TMP".into(), temp.to_string_lossy().into_owned()),
        ])
    } else {
        None
    };

    let note = if another_instance_running && GLOBAL_MUTEX_APPS.contains(&lower.as_str()) {
        Some(format!(
            "{name} uses a global single-instance lock while already running on your desktop; prefer its CDP port (e.g. Steam -cef-enable-debugging + target attach_cdp), web client, or CLI/API instead of cloning the GUI"
        ))
    } else if redirected && another_instance_running {
        Some(format!(
            "another {name} is already running outside isolation, so this copy uses an isolated profile under {} to avoid waking your window (use target list to drive the open one)",
            root.display()
        ))
    } else {
        None
    };

    IsolatedPlan { args: out_args, env, browser_profile, dirs, note, devtools_port_file }
}

/// Processes started by `root` and by their children, nearest first.
pub fn descendant_pids(root: u32, links: &[(u32, u32)]) -> Vec<u32> {
    let mut tree = vec![root];
    let mut at = 0;
    while at < tree.len() {
        for &(pid, ppid) in links {
            if pid != 0 && ppid == tree[at] && !tree.contains(&pid) {
                tree.push(pid);
            }
        }
        at += 1;
    }
    tree.remove(0);
    tree
}

fn check_other_instance(want: &str, procs: &[(u32, String)], links: &[(u32, u32)], own_pids: &mut HashSet<u32>) -> bool {
    let live_pids: HashSet<u32> = procs.iter().map(|(p, _)| *p).collect();

    // Expand `own_pids` BEFORE pruning dead roots so live descendants of an exited launcher stay ours.
    let mut own_tree: HashSet<u32> = own_pids.clone();
    if !own_tree.is_empty() {
        let mut changed = true;
        while changed {
            changed = false;
            for &(pid, ppid) in links {
                if pid != 0 && own_tree.contains(&ppid) && own_tree.insert(pid) {
                    changed = true;
                }
            }
        }
    }

    // Retain own PIDs that are live themselves or still anchor at least one live descendant.
    let mut keep_roots = HashSet::new();
    for &root in own_pids.iter() {
        if live_pids.contains(&root) {
            keep_roots.insert(root);
            continue;
        }
        let mut sub = HashSet::from([root]);
        let mut changed = true;
        while changed {
            changed = false;
            for &(pid, ppid) in links {
                if pid != 0 && sub.contains(&ppid) && sub.insert(pid) {
                    changed = true;
                }
            }
        }
        if sub.iter().any(|p| *p != root && live_pids.contains(p)) {
            keep_roots.insert(root);
        }
    }
    *own_pids = keep_roots;

    procs.iter().any(|(pid, name)| name == want && !own_tree.contains(pid))
}

/// True when any process with the same executable name is already running outside `own_pids` and
/// their descendant trees (so Chromium/Electron helper child processes we spawned are not treated
/// as a conflicting external user instance). Also prunes dead entries with no live descendants.
pub fn another_instance_running(exe: &str, own_pids: &mut HashSet<u32>) -> bool {
    let want = win::exe_name(exe).to_ascii_lowercase();
    let procs = win::running_processes();
    let links = if own_pids.is_empty() { Vec::new() } else { win::processes_with_parents() };
    check_other_instance(&want, &procs, &links, own_pids)
}

/// Prepare directories (and Chrome's blank-password Local State when launching a browser),
/// removing any stale `DevToolsActivePort` whose endpoint is no longer alive.
pub fn prepare(plan: &IsolatedPlan) {
    for d in &plan.dirs {
        let _ = std::fs::create_dir_all(d);
    }
    if let Some(p) = &plan.browser_profile {
        let _ = crate::web::chrome::prepare_profile(p);
    }
    if let Some(port_file) = &plan.devtools_port_file
        && port_file.exists()
        && crate::web::app_cdp::endpoint_from_port_file(port_file, "").is_none()
    {
        let _ = std::fs::remove_file(port_file);
    }
}

/// Build a sorted UTF-16 environment block (`KEY=VALUE\0...\0\0`) for `CreateProcessW` with
/// `CREATE_UNICODE_ENVIRONMENT`, merging `overrides` over `base` case-insensitively.
pub fn build_env_block(base: impl IntoIterator<Item = (String, String)>, overrides: &[(String, String)]) -> Vec<u16> {
    let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
    let clean = |s: &str| !s.is_empty() && !s.contains('\0');
    for (k, v) in base {
        if clean(&k) && !v.contains('\0') {
            map.insert(k.to_ascii_uppercase(), (k, v));
        }
    }
    for (k, v) in overrides {
        if clean(k) && !v.contains('\0') {
            map.insert(k.to_ascii_uppercase(), (k.clone(), v.clone()));
        }
    }
    let mut out = Vec::new();
    for (k, v) in map.into_values() {
        out.extend(k.encode_utf16());
        out.push(b'=' as u16);
        out.extend(v.encode_utf16());
        out.push(0);
    }
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

/// Current process environment merged with `overrides`.
pub fn env_block(overrides: &[(String, String)]) -> Vec<u16> {
    let base = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    build_env_block(base, overrides)
}

#[cfg(test)]
mod tests {
    use super::super::pe;
    use super::*;

    #[test]
    fn chromium_app_gets_isolated_user_data_dir_unless_caller_passed_one() {
        let dir = Path::new(r"C:\data\cua");
        let p = plan(r"C:\Users\x\Code.exe", "", true, dir);
        assert!(p.args.contains("--user-data-dir="), "{}", p.args);
        assert!(p.args.contains("--new-window"), "{}", p.args);
        assert!(p.env.is_some());
        assert!(p.note.as_deref().is_some_and(|n| n.contains("Code.exe")));

        let pos = plan(r"C:\Users\x\Code.exe", "-- file.txt", false, dir);
        assert!(pos.args.ends_with("-- file.txt"), "profile flags must precede `--`: {}", pos.args);

        let custom = plan(r"C:\Users\x\Code.exe", r"--user-data-dir=D:\my\prof", true, dir);
        assert_eq!(custom.args, r"--user-data-dir=D:\my\prof");
        assert!(custom.env.is_none());
        assert!(custom.note.is_none());
    }

    #[test]
    fn browser_profile_is_flagged_for_blank_password_prep() {
        let p = plan(r"C:\Program Files\Google\Chrome\Application\chrome.exe", "", false, Path::new(r"C:\data"));
        assert!(p.browser_profile.is_some());
        assert!(p.args.contains("--user-data-dir="));
        assert!(p.env.is_none(), "no conflicting instance running");
    }

    #[test]
    fn non_chromium_app_redirects_profile_env_only_when_another_copy_runs() {
        let dir = Path::new(r"C:\data");
        let clean = plan(r"C:\Tools\MyTool.exe", "", false, dir);
        assert_eq!(clean.args, "");
        assert!(clean.env.is_none());
        assert!(clean.note.is_none());

        let conflict = plan(r"C:\Tools\MyTool.exe", "", true, dir);
        assert_eq!(conflict.args, "");
        let env = conflict.env.expect("env overrides");
        assert!(env.iter().any(|(k, v)| k == "APPDATA" && v.contains("mytool")));
        assert!(env.iter().any(|(k, v)| k == "LOCALAPPDATA" && v.contains("mytool")));
        assert!(env.iter().any(|(k, _)| k == "TEMP"));
        assert!(conflict.note.is_some());
    }

    #[test]
    fn telegram_gets_workdir_claude_gets_user_data_and_steam_warns_global_mutex() {
        let dir = Path::new(r"C:\data");
        let tg = plan(r"C:\Tools\Telegram.exe", "", true, dir);
        assert!(tg.args.contains("-workdir "), "{}", tg.args);
        assert!(tg.env.is_some());

        let cl = plan(r"C:\Apps\claude.exe", "", false, dir);
        assert!(cl.args.contains("--user-data-dir="), "{}", cl.args);

        let st = plan(r"C:\Steam\steam.exe", "", true, dir);
        assert!(st.note.as_deref().is_some_and(|n| n.contains("global single-instance lock")));
    }

    #[test]
    fn chromium_app_in_our_profile_gets_loopback_cdp_on_a_random_port() {
        let dir = Path::new(r"C:\data\cua");
        let code = r"C:\Users\x\Code.exe";
        let p = plan(code, "-- file.txt", false, dir);
        let flag = p.args.find("--remote-debugging-port=0").unwrap_or_else(|| panic!("flag injected: {}", p.args));
        assert!(flag < p.args.find("-- file.txt").unwrap(), "flags must precede `--`: {}", p.args);
        assert_eq!(
            p.devtools_port_file,
            Some(dir.join("iso-profiles").join("code").join("user-data").join("DevToolsActivePort"))
        );

        for own in ["--remote-debugging-port=9333", "--remote-debugging-pipe"] {
            let p = plan(code, own, false, dir);
            assert!(p.args.contains("--user-data-dir="), "still isolated: {}", p.args);
            assert!(!p.args.contains("--remote-debugging-port=0"), "the caller's debugging flag wins: {}", p.args);
            assert_eq!(p.devtools_port_file, None);
        }

        for user_profile in [r"--user-data-dir=D:\my\prof", r"-user-data-dir=D:\my\prof", r"/user-data-dir=D:\my\prof"] {
            let p = plan(code, user_profile, true, dir);
            assert_eq!(p.args, user_profile, "the caller's own profile never gets a debugging port");
            assert_eq!(p.devtools_port_file, None);
        }

        for not_chromium in [r"C:\Tools\Telegram.exe", r"C:\Tools\MyTool.exe"] {
            let p = plan(not_chromium, "", true, dir);
            assert!(!p.args.contains("remote-debugging"), "{}", p.args);
            assert_eq!(p.devtools_port_file, None);
        }
    }

    fn electron() -> Vec<u8> {
        pe::synthetic(&["GetHandleVerifier", "IsSandboxedProcess", "napi_create_function", "uv_run"], &["KERNEL32.dll", "ffmpeg.dll"], &[], true)
    }

    /// An app folder with these files.
    fn app_dir(name: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cua-iso-kind-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (file, bytes) in files {
            let p = dir.join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        dir
    }

    fn detected(dir: &Path, exe: &str) -> bool {
        is_chromium_app(&dir.join(exe).to_string_lossy())
    }

    #[test]
    fn an_engine_is_known_by_its_own_exports_and_imports() {
        let both = ["GetHandleVerifier", "IsSandboxedProcess"];
        for (what, exports, imports, delayed, want) in [
            ("Electron", &["GetHandleVerifier", "IsSandboxedProcess", "uv_run"][..], &["KERNEL32.dll"][..], &[][..], true),
            ("Electron before 4", &both, &["node.dll", "KERNEL32.dll"], &[], true),
            ("Chrome", &both, &["chrome_elf.dll", "KERNEL32.dll"], &[], true),
            ("Edge", &both, &["msedge_elf.dll"], &[], true),
            ("Firefox", &both, &["mozglue.dll"], &[], false),
            ("QtWebEngineProcess", &both, &["Qt6WebEngineCore.dll"], &[], false),
            ("chrome_proxy", &["GetHandleVerifier"], &["KERNEL32.dll"], &[], false),
            ("Node.js", &["napi_create_function", "uv_run"], &["KERNEL32.dll"], &[], false),
            ("a .NET service beside an Electron app", &["CLRJitAttachState", "DotNetRuntimeInfo"], &["KERNEL32.dll"], &[], false),
            ("a CEF program", &both, &["libcef.dll"], &[], false),
            ("a CEF program with its own elf", &both, &["chrome_elf.dll", "LIBCEF.dll"], &[], false),
            ("a CEF program that loads it late", &both, &["chrome_elf.dll"], &["libcef.dll"], false),
            ("a plain program", &[], &["KERNEL32.dll"], &[], false),
        ] {
            for wide in [true, false] {
                let dir = app_dir("engine", &[
                    ("My App.exe", pe::synthetic(exports, imports, delayed, wide)),
                    ("chrome_100_percent.pak", vec![1]), ("v8_context_snapshot.bin", vec![1]), ("libcef.dll", vec![1]), ("resources/app.asar", vec![1]),
                ]);
                assert_eq!(detected(&dir, "My App.exe"), want, "{what}");
                assert!(!detected(&dir, "missing.exe") && !detected(&dir, "resources/app.asar"));
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
        assert!(!is_chromium_app("Tool.exe") && is_chromium_app("Code.exe") && is_chromium_app(r"C:\none\Discord.exe"), "a bare name goes by the table");
    }

    #[test]
    fn a_readable_file_is_not_judged_by_its_name() {
        let plain = || pe::synthetic(&[], &["mscoree.dll"], &[], true);
        let cef = || pe::synthetic(&["GetHandleVerifier"], &["libcef.dll"], &[], true);
        let dir = app_dir("names", &[
            ("claude.exe", plain()), ("code.exe", electron()), ("spotify.exe", cef()), ("other.exe", cef()), ("opera.exe", plain()), ("cursor.exe", b"#!/bin/sh".to_vec()),
        ]);
        assert!(!detected(&dir, "claude.exe"), "a command line tool with the name of the app");
        assert!(detected(&dir, "code.exe"));
        assert!(detected(&dir, "spotify.exe") && !detected(&dir, "other.exe"), "a CEF app known to take the flags");
        assert!(detected(&dir, "opera.exe"), "a launcher of a browser");
        assert!(detected(&dir, "cursor.exe") && detected(&dir, "slack.exe"), "nothing to read");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_squirrel_stub_counts_as_the_app_it_starts() {
        let stub = || pe::synthetic(&[], &["KERNEL32.dll"], &[], true);
        let dir = app_dir("squirrel", &[("Chat.exe", stub()), ("app-1.2.3/Chat.exe", electron()), ("Other.exe", stub())]);
        assert!(!detected(&dir, "Chat.exe"), "without Update.exe the folder is no Squirrel install");
        std::fs::write(dir.join("Update.exe"), stub()).unwrap();
        assert!(detected(&dir, "Chat.exe"));
        assert!(!detected(&dir, "Other.exe") && !detected(&dir, "Update.exe"));

        let data = Path::new(r"C:\data\cua");
        let p = plan(&dir.join("Chat.exe").to_string_lossy(), "", false, data);
        assert!(p.args.contains("--user-data-dir=") && p.args.contains("--remote-debugging-port=0"), "{}", p.args);
        assert_eq!(p.devtools_port_file, Some(profiles_root(data).join("chat").join("user-data").join("DevToolsActivePort")));
        assert!(p.browser_profile.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn launch_note_adds_the_cdp_port_to_the_isolation_note() {
        let dir = Path::new(r"C:\data");
        let code = r"C:\Users\x\Code.exe";
        let note = plan(code, "", true, dir).launch_note(Some(51234)).expect("note");
        assert!(note.contains("Code.exe") && note.contains("127.0.0.1:51234") && note.contains("attach_cdp"), "{note}");
        let clean = plan(code, "", false, dir);
        assert_eq!(clean.launch_note(None), None);
        assert!(clean.launch_note(Some(51234)).is_some_and(|n| n.starts_with("CDP on 127.0.0.1:51234")));
    }

    #[test]
    fn env_block_is_sorted_case_insensitively_and_double_nul_terminated() {
        let base = vec![("Path".into(), "C:\\Win".into()), ("appdata".into(), "C:\\Old".into()), ("Zeta".into(), "1".into())];
        let ov = vec![("APPDATA".into(), "C:\\Iso\\Roaming".into()), ("TEMP".into(), "C:\\Iso\\Temp".into())];
        let block = build_env_block(base, &ov);
        assert_eq!(&block[block.len() - 2..], &[0, 0]);
        let entries: Vec<String> = block[..block.len() - 1]
            .split(|&u| u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(entries, vec!["APPDATA=C:\\Iso\\Roaming", "Path=C:\\Win", "TEMP=C:\\Iso\\Temp", "Zeta=1"]);
        assert_eq!(build_env_block(Vec::new(), &[]), vec![0, 0]);
    }

    #[test]
    fn flag_detection_respects_quotes_and_stops_at_double_dash() {
        let dir = Path::new(r"C:\data\cua");
        let code = r"C:\Users\x\Code.exe";
        // Positional paths or tokens after `--` must not suppress isolation or CDP injection.
        for args in [
            r#""C:\proj\user-data-dir\notes.md""#,
            r#""C:\proj\remote-debugging-guide.md""#,
            r#""C:\proj\--new-window.txt""#,
            r#""C:\proj\" --user-data-dir=D:\x"#,
            r"-- --user-data-dir=D:\x --remote-debugging-port=9222 --new-window",
        ] {
            let p = plan(code, args, false, dir);
            assert!(p.args.contains("--user-data-dir="), "{args} -> {}", p.args);
            assert!(p.args.contains("--remote-debugging-port=0"), "{args} -> {}", p.args);
            assert!(p.args.contains("--new-window"), "{args} -> {}", p.args);
            assert!(p.devtools_port_file.is_some(), "{args}");
        }
        // Even backslashes (`\\"`) close the quote, so a real `--user-data-dir` afterwards IS honored.
        let explicit = plan(code, r#""C:\proj\\" --user-data-dir=D:\x"#, false, dir);
        assert_eq!(explicit.args.matches("--user-data-dir=").count(), 1, "{}", explicit.args);
        // Quoted path with embedded `-workdir` must not suppress Telegram workdir isolation.
        let tg = plan(r"C:\Tools\Telegram.exe", r#""C:\my -workdir\file.txt""#, false, dir);
        assert!(tg.args.contains("-workdir "), "{}", tg.args);

        // Actual `--new-window` before `--` is not duplicated.
        let nw = plan(code, "--new-window -- file.txt", false, dir);
        assert_eq!(nw.args.matches("--new-window").count(), 1, "{}", nw.args);
    }

    #[test]
    fn check_other_instance_expands_exited_launcher_before_pruning() {
        // Launcher 100 exited, leaving live child 200 and grandchild 300; dead root 999 has no children.
        let procs = vec![(200, "code.exe".to_string()), (300, "code.exe".to_string())];
        let links = vec![(200, 100), (300, 200)];
        let mut own = HashSet::from([100, 999]);
        assert!(!check_other_instance("code.exe", &procs, &links, &mut own));
        assert!(own.contains(&100), "dead root with live descendants stays retained");
        assert!(!own.contains(&999), "dead root with no live descendants is pruned");

        // An unrelated external instance is still detected as a conflict.
        let mut procs_ext = procs;
        procs_ext.push((400, "code.exe".to_string()));
        assert!(check_other_instance("code.exe", &procs_ext, &links, &mut own));
    }

    #[test]
    fn prepare_deletes_stale_devtools_active_port() {
        let dir = std::env::temp_dir().join(format!("cua-iso-stale-port-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = plan(r"C:\Users\x\Code.exe", "", false, &dir);
        let port_file = p.devtools_port_file.clone().expect("port file");
        std::fs::create_dir_all(port_file.parent().unwrap()).unwrap();
        // Port 1 is closed/refused, so endpoint_from_port_file returns None and prepare must remove it.
        std::fs::write(&port_file, "1\n/devtools/browser/stale\n").unwrap();
        assert!(port_file.exists());
        prepare(&p);
        assert!(!port_file.exists(), "stale DevToolsActivePort must be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
