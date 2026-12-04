//! The user's logon tasks in the child session. Task Scheduler starts every task with a logon
//! trigger at each sign-in of the user, the child session's too: while that session lives, a second
//! copy of the user's bots and services would run in it. No setting keeps a task out of one
//! session without changing the task, so cua-mcp ends each copy the sign-in starts, with all it
//! started, as soon as it appears. Windows' own tasks (`\Microsoft\...`) and cua-mcp's are left be.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, VARIANT_TRUE};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::TaskScheduler::{ILogonTrigger, ITaskFolder, ITaskService, TASK_ENUM_HIDDEN, TASK_TRIGGER_LOGON, TaskScheduler};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface};

const TICKS_PER_SEC: i64 = 10_000_000;
/// A copy starts this long after its task's trigger delay at the latest (the sign-in itself takes
/// a few seconds after the watch starts).
const START_SLACK: Duration = Duration::from_secs(30);
/// Task processes are looked for every 20 ms around each moment a task is due (a script host that
/// only starts another program lives about 170 ms); in between the watch only wakes to see whether
/// the session is still there.
const FAST: Duration = Duration::from_millis(20);
const IDLE_AT_MOST: Duration = Duration::from_secs(1);
const FAST_BEFORE: Duration = Duration::from_secs(1);
const FAST_AFTER: Duration = Duration::from_secs(5);
/// The watch ends this long after the last task was due, and at most this long after the sign-in.
const WATCH_AFTER_LAST: Duration = Duration::from_secs(30);
const WATCH_AT_MOST: Duration = Duration::from_secs(60 * 60);

/// A process of the child session: its parent, when it started (FILETIME), its program and, for a
/// process Task Scheduler started, its command line.
#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub started: u64,
    pub exe: String,
    pub cmd: String,
}

/// A program a logon task starts: its file name and arguments (lowercase, spaces collapsed).
#[derive(Clone, Debug)]
pub struct Action {
    pub task: String,
    pub exe: String,
    pub args: String,
}

impl Action {
    pub fn new(task: &str, path: &str, args: &str) -> Action {
        let path = expand(path);
        let exe = file_name(&path);
        // Task Scheduler runs a batch file as `cmd.exe /c "<path>" ...`: that process names the file.
        if exe.ends_with(".cmd") || exe.ends_with(".bat") {
            return Action { task: task.into(), exe: "cmd.exe".into(), args: squash(path.trim().trim_matches('"')) };
        }
        Action { task: task.into(), exe, args: squash(&expand(args)) }
    }
}

/// Lowercase, runs of spaces made one: command lines compare the same however they were written.
fn squash(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn file_name(path: &str) -> String {
    path.trim().trim_matches('"').rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
}

/// `%NAME%` replaced by the environment variable, as Task Scheduler does before it starts a program.
fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%').map(|j| (&after[..j], &after[j + 1..])) {
            Some((name, tail)) if !name.is_empty() && std::env::var(name).is_ok() => {
                out.push_str(&std::env::var(name).unwrap_or_default());
                rest = tail;
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// What a watch over one sign-in knows and has decided.
pub struct Watch {
    /// When the sign-in began (FILETIME).
    signed_in: u64,
    /// The process of the Task Scheduler service: it starts every task's program.
    scheduler: u32,
    /// The user's logon tasks by path, with their trigger delay.
    tasks: HashMap<String, Duration>,
    /// What each logon task starts: a task's process is known by it at once, before it can exit.
    actions: Vec<Action>,
    /// This executable and Windows' folder (lowercase): programs of tasks Task Scheduler does not name are ended only outside both.
    own_exe: String,
    windir: String,
    /// Task processes looked at, by pid with their start: whether each was ended.
    roots: HashMap<u32, (u64, bool)>,
    /// Processes ended, by pid, with their start (a pid can come back for another process).
    ended: HashMap<u32, u64>,
}

/// cua-mcp's own task, which starts the session agent there.
fn is_own_task(path: &str) -> bool {
    path.trim_start_matches('\\').starts_with(crate::child_logon::AGENT_TASK_PREFIX)
}

impl Watch {
    pub fn new(signed_in: u64, scheduler: u32, tasks: HashMap<String, Duration>, actions: Vec<Action>, own_exe: &str, windir: &str) -> Watch {
        Watch {
            signed_in,
            scheduler,
            tasks,
            actions,
            own_exe: own_exe.to_lowercase(),
            windir: windir.trim_end_matches('\\').to_lowercase(),
            roots: HashMap::new(),
            ended: HashMap::new(),
        }
    }

    /// Count due times from the moment the user signed in (FILETIME), once Windows has it.
    pub fn anchor(&mut self, signed_in: u64) {
        self.signed_in = signed_in;
    }

    /// Time since the sign-in (zero before it).
    pub fn since_anchor(&self) -> Duration {
        Duration::from_micros(crate::win::now_filetime().saturating_sub(self.signed_in) / 10)
    }

    /// Moments (since the sign-in) a logon task is due.
    pub fn due(&self) -> Vec<Duration> {
        let mut d: Vec<Duration> = std::iter::once(Duration::ZERO).chain(self.tasks.values().copied()).collect();
        d.sort();
        d.dedup();
        d
    }

    /// How long after the sign-in the watch ends.
    pub fn length(&self) -> Duration {
        (self.due().last().copied().unwrap_or_default() + WATCH_AFTER_LAST).min(WATCH_AT_MOST)
    }

    /// How long to wait before the next look, `at` after the sign-in.
    pub fn pause(&self, at: Duration) -> Duration {
        let due = self.due();
        if due.iter().any(|d| at + FAST_BEFORE >= *d && at <= *d + FAST_AFTER) {
            return FAST;
        }
        let next = due.iter().map(|d| d.saturating_sub(FAST_BEFORE)).filter(|start| *start > at).min();
        next.map_or(IDLE_AT_MOST, |start| (start - at).min(IDLE_AT_MOST))
    }

    /// The logon task whose program and arguments `p` runs (the longest arguments that fit win).
    fn task_by_command(&self, p: &Proc) -> Option<&str> {
        let (exe, cmd) = (file_name(&p.exe), squash(&p.cmd));
        self.actions.iter().filter(|a| a.exe == exe && (a.args.is_empty() || cmd.contains(&a.args))).max_by_key(|a| a.args.len()).map(|a| a.task.as_str())
    }

    /// The processes of the child session to end now, with why: copies of the user's logon tasks the
    /// sign-in started, and what those started.
    pub fn to_end(&mut self, procs: &[Proc]) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        loop {
            let mut grew = false;
            for p in procs {
                if self.ended.get(&p.pid) == Some(&p.started) {
                    continue;
                }
                let why = if p.ppid == self.scheduler {
                    if self.roots.get(&p.pid).is_some_and(|(s, _)| *s == p.started) {
                        continue;
                    }
                    let why = self.copy_of_logon_task(p, self.task_by_command(p));
                    self.roots.insert(p.pid, (p.started, why.is_some()));
                    why
                } else if self.ended.get(&p.ppid).is_some_and(|parent| *parent <= p.started) {
                    Some(format!("started by pid {}", p.ppid))
                } else {
                    None
                };
                if let Some(w) = why {
                    self.ended.insert(p.pid, p.started);
                    out.push((p.pid, w));
                    grew = true;
                }
            }
            if !grew {
                return out;
            }
        }
    }

    /// Why task process `p` is a copy the sign-in started, if it is one.
    fn copy_of_logon_task(&self, p: &Proc, task: Option<&str>) -> Option<String> {
        let after = (p.started as i64 - self.signed_in as i64) as f64 / TICKS_PER_SEC as f64;
        let due_within = |delay: Duration| after >= delay.as_secs_f64() - 2.0 && after <= (delay + START_SLACK).as_secs_f64();
        match task {
            Some(path) if path.starts_with(r"\Microsoft\") || is_own_task(path) => None,
            Some(path) => {
                let delay = *self.tasks.get(path)?;
                due_within(delay).then(|| format!("logon task {path}"))
            }
            // A task this user may not read: only a program outside Windows' folder, started with the sign-in.
            None => {
                let exe = p.exe.to_lowercase();
                let windows_own = exe.starts_with(&format!("{}\\", self.windir)) || exe.is_empty();
                (!windows_own && exe != self.own_exe && due_within(Duration::ZERO)).then(|| format!("task program {}", p.exe))
            }
        }
    }
}

/// An ISO 8601 duration as Task Scheduler writes trigger delays ("PT15S", "PT2M", "P1DT1H").
pub fn iso_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return Some(Duration::ZERO);
    }
    let rest = s.strip_prefix('P')?;
    let (days, time) = rest.split_once('T').unwrap_or((rest, ""));
    let mut secs = 0u64;
    let mut take = |part: &str, units: &[(char, u64)]| -> Option<()> {
        let mut num = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() {
                num.push(c);
            } else {
                let (_, mul) = units.iter().find(|(u, _)| *u == c)?;
                secs += num.parse::<u64>().ok()? * mul;
                num.clear();
            }
        }
        num.is_empty().then_some(())
    };
    take(days, &[('D', 86_400), ('W', 604_800)])?;
    take(time, &[('H', 3_600), ('M', 60), ('S', 1)])?;
    Some(Duration::from_secs(secs))
}

/// Whether a logon trigger's user (empty for any user) is this user.
fn for_this_user(trigger_user: &str, name: &str, sid: &str) -> bool {
    let u = trigger_user.trim();
    u.is_empty() || u.eq_ignore_ascii_case(sid) || u.eq_ignore_ascii_case(name) || u.to_lowercase().ends_with(&format!("\\{}", name.to_lowercase()))
}

/// The programs a task starts (its exec actions).
fn actions_of(task: &str, def: &windows::Win32::System::TaskScheduler::ITaskDefinition) -> Vec<Action> {
    use windows::Win32::System::TaskScheduler::{IExecAction, TASK_ACTION_EXEC};
    let mut out = Vec::new();
    let Ok(actions) = (unsafe { def.Actions() }) else { return out };
    let mut count = 0i32;
    let _ = unsafe { actions.Count(&mut count) };
    for i in 1..=count {
        let Ok(a) = (unsafe { actions.get_Item(i) }) else { continue };
        let mut kind = Default::default();
        if unsafe { a.Type(&mut kind) }.is_err() || kind != TASK_ACTION_EXEC {
            continue;
        }
        let Ok(x) = a.cast::<IExecAction>() else { continue };
        let (mut path, mut args) = (BSTR::new(), BSTR::new());
        let _ = unsafe { x.Path(&mut path) };
        let _ = unsafe { x.Arguments(&mut args) };
        out.push(Action::new(task, &path.to_string(), &args.to_string()));
    }
    out
}

/// The user's logon tasks Task Scheduler lets this process read, outside Windows' own folder:
/// their trigger delays and the programs they start.
fn logon_tasks(svc: &ITaskService) -> (HashMap<String, Duration>, Vec<Action>) {
    let name = std::env::var("USERNAME").unwrap_or_default();
    let sid = crate::security::user_sid().unwrap_or_default();
    let mut out = HashMap::new();
    let mut programs = Vec::new();
    let mut folders: Vec<ITaskFolder> = unsafe { svc.GetFolder(&BSTR::from("\\")) }.into_iter().collect();
    while let Some(f) = folders.pop() {
        if let Ok(sub) = unsafe { f.GetFolders(0) } {
            for i in 1..=unsafe { sub.Count() }.unwrap_or(0) {
                if let Ok(s) = unsafe { sub.get_Item(&VARIANT::from(i)) }
                    && !unsafe { s.Path() }.is_ok_and(|p| p.to_string().starts_with(r"\Microsoft"))
                {
                    folders.push(s);
                }
            }
        }
        let Ok(tasks) = (unsafe { f.GetTasks(TASK_ENUM_HIDDEN.0) }) else { continue };
        for i in 1..=unsafe { tasks.Count() }.unwrap_or(0) {
            let Ok(t) = (unsafe { tasks.get_Item(&VARIANT::from(i)) }) else { continue };
            if !unsafe { t.Enabled() }.is_ok_and(|e| e == VARIANT_TRUE) {
                continue;
            }
            let (Ok(path), Ok(def)) = (unsafe { t.Path() }, unsafe { t.Definition() }) else { continue };
            let Ok(triggers) = (unsafe { def.Triggers() }) else { continue };
            let mut count = 0i32;
            let _ = unsafe { triggers.Count(&mut count) };
            for j in 1..=count {
                let Ok(tr) = (unsafe { triggers.get_Item(j) }) else { continue };
                let (mut kind, mut on) = (Default::default(), VARIANT_TRUE);
                if unsafe { tr.Type(&mut kind) }.is_err() || kind != TASK_TRIGGER_LOGON || (unsafe { tr.Enabled(&mut on) }.is_ok() && on != VARIANT_TRUE) {
                    continue;
                }
                let Ok(lt) = tr.cast::<ILogonTrigger>() else { continue };
                let (mut user, mut delay) = (BSTR::new(), BSTR::new());
                let _ = unsafe { lt.UserId(&mut user) };
                let _ = unsafe { lt.Delay(&mut delay) };
                let (user, delay) = (user.to_string(), iso_duration(&delay.to_string()).unwrap_or_default());
                if for_this_user(&user, &name, &sid) {
                    if !out.contains_key(&path.to_string()) {
                        programs.extend(actions_of(&path.to_string(), &def));
                    }
                    out.entry(path.to_string()).and_modify(|d: &mut Duration| *d = (*d).min(delay)).or_insert(delay);
                }
            }
        }
    }
    (out, programs)
}

/// The task each running task process runs, by pid, as far as this process may see.
fn running_tasks(svc: &ITaskService) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    if let Ok(rt) = unsafe { svc.GetRunningTasks(TASK_ENUM_HIDDEN.0) } {
        for i in 1..=unsafe { rt.Count() }.unwrap_or(0) {
            if let Ok(t) = unsafe { rt.get_Item(&VARIANT::from(i)) }
                && let (Ok(pid), Ok(path)) = (unsafe { t.EnginePID() }, unsafe { t.Path() })
            {
                out.insert(pid, path.to_string());
            }
        }
    }
    out
}

/// Copies of the user's logon tasks running in `session`: their task paths (for checks).
pub fn copies_in(session: u32) -> Result<Vec<String>, String> {
    with_scheduler(move |svc| {
        let (tasks, _) = logon_tasks(svc);
        Ok(running_tasks(svc)
            .into_iter()
            .filter(|(pid, path)| tasks.contains_key(path) && !is_own_task(path) && crate::win::session_of(*pid) == Some(session))
            .map(|(pid, path)| format!("{path} (pid {pid})"))
            .collect())
    })
}

/// The user's logon tasks this process can read, with their trigger delays (for checks).
pub fn list() -> Result<Vec<(String, Duration)>, String> {
    with_scheduler(|svc| {
        let mut v: Vec<(String, Duration)> = logon_tasks(svc).0.into_iter().collect();
        v.sort();
        Ok(v)
    })
}

/// The process of the Task Scheduler service.
fn scheduler_pid() -> Option<u32> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS,
        SERVICE_STATUS_PROCESS,
    };
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).ok()?;
        let svc = OpenServiceW(scm, &windows::core::HSTRING::from("Schedule"), SERVICE_QUERY_STATUS);
        let pid = svc.ok().and_then(|s| {
            let mut st = SERVICE_STATUS_PROCESS::default();
            let mut need = 0u32;
            let buf = std::slice::from_raw_parts_mut(&mut st as *mut _ as *mut u8, std::mem::size_of::<SERVICE_STATUS_PROCESS>());
            let r = QueryServiceStatusEx(s, SC_STATUS_PROCESS_INFO, Some(buf), &mut need);
            let _ = CloseServiceHandle(s);
            r.ok().map(|_| st.dwProcessId).filter(|p| *p != 0)
        });
        let _ = CloseServiceHandle(scm);
        pid
    }
}

/// Processes of `session` that Task Scheduler started, and their descendants (also those of
/// processes already ended).
fn task_processes(session: u32, scheduler: u32, w: &Watch) -> Vec<Proc> {
    let all = crate::win::processes_with_parents();
    let mut sessions: HashMap<u32, Option<u32>> = HashMap::new();
    let mut in_tree: std::collections::HashSet<u32> = std::collections::HashSet::new();
    loop {
        let before = in_tree.len();
        for (pid, ppid) in &all {
            if in_tree.contains(pid) || !(*ppid == scheduler || w.ended.contains_key(ppid) || in_tree.contains(ppid)) {
                continue;
            }
            if *sessions.entry(*pid).or_insert_with(|| crate::win::session_of(*pid)) == Some(session) {
                in_tree.insert(*pid);
            }
        }
        if in_tree.len() == before {
            break;
        }
    }
    all.into_iter()
        .filter(|(pid, _)| in_tree.contains(pid))
        .filter_map(|(pid, ppid)| {
            let cmd = if ppid == scheduler { crate::win::command_line(pid).unwrap_or_default() } else { String::new() };
            Some(Proc { pid, ppid, started: crate::win::process_started(pid)?, exe: crate::win::process_path(pid), cmd })
        })
        .collect()
}

fn end(pid: u32) -> Result<(), String> {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, false, pid).map_err(|e| format!("open: {e}"))?;
        let r = TerminateProcess(h, 1).map_err(|e| format!("terminate: {e}"));
        let _ = CloseHandle(h);
        r
    }
}

/// Watch the child session that signs in after `since` (a FILETIME), from when it appears within
/// `timeout`, and end the copies of the user's logon tasks its sign-in starts.
pub fn guard(since: u64, timeout: Duration) {
    let _ = std::thread::Builder::new().name("logon-tasks".into()).spawn(move || {
        // Ready before the session is: the tasks start with its sign-in.
        let ready = prepare(since);
        let t = Instant::now();
        let child = loop {
            if let Some(s) = crate::child::session_id() {
                break s;
            }
            if t.elapsed() >= timeout {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if let Err(e) = ready.and_then(|w| watch(child, since, w)) {
            crate::log!("child session {child}: logon tasks not watched: {e}");
        }
    });
}

fn prepare(since: u64) -> Result<Watch, String> {
    let scheduler = scheduler_pid().ok_or("the Task Scheduler service's process is unknown")?;
    let own = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let (tasks, actions) = with_scheduler(|svc| Ok(logon_tasks(svc)))?;
    Ok(Watch::new(since, scheduler, tasks, actions, &own, &windir))
}

/// Run `f` with a Task Scheduler connection, on a thread of its own (COM's apartment is ours there).
fn with_scheduler<T: Send + 'static>(f: impl FnOnce(&ITaskService) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    std::thread::spawn(move || {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(|e| format!("COM: {e}"))?;
        let svc: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }.map_err(|e| format!("Task Scheduler: {e}"))?;
        let none = VARIANT::default();
        unsafe { svc.Connect(&none, &none, &none, &none) }.map_err(|e| format!("Task Scheduler: {e}"))?;
        f(&svc)
    })
    .join()
    .map_err(|_| "the Task Scheduler thread failed".to_string())?
}

/// When the user signed in to `session` (FILETIME), once Windows has it.
fn logon_time(session: u32) -> Option<u64> {
    use windows::Win32::System::RemoteDesktop::{WTSFreeMemory, WTSINFOW, WTSQuerySessionInformationW, WTSSessionInfo};
    unsafe {
        let mut buf = windows::core::PWSTR::null();
        let mut len = 0u32;
        WTSQuerySessionInformationW(None, session, WTSSessionInfo, &mut buf, &mut len).ok()?;
        let t = (len as usize >= std::mem::size_of::<WTSINFOW>()).then(|| (*(buf.0 as *const WTSINFOW)).LogonTime);
        WTSFreeMemory(buf.0.cast());
        t.filter(|t| *t > 0).map(|t| t as u64)
    }
}

fn watch(child: u32, since: u64, mut w: Watch) -> Result<(), String> {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // Its looks must not slow what the agent does meanwhile.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let scheduler = w.scheduler;
    let ms = |from: u64| crate::win::now_filetime().saturating_sub(from) / 10_000;
    crate::log!("child session {child}: watching {} logon tasks of the user, from {} ms after the sign-in began", w.tasks.len(), ms(since));
    let mut signed_in = false;
    let mut ended = 0;
    loop {
        if !signed_in && let Some(t) = logon_time(child) {
            w.anchor(t);
            signed_in = true;
            crate::log!("child session {child}: signed in {} ms after the sign-in began; watch ends {} s after that", t.saturating_sub(since) / 10_000, w.length().as_secs());
        }
        let at = w.since_anchor();
        if (signed_in && at >= w.length()) || crate::child::session_id() != Some(child) {
            break;
        }
        // Task Scheduler is not asked here: busy starting the sign-in's tasks, it answers in about a
        // second, while a script host that starts a program is gone in a fifth of that.
        let procs = task_processes(child, scheduler, &w);
        for (pid, why) in w.to_end(&procs) {
            let p = procs.iter().find(|p| p.pid == pid);
            let (exe, age) = (p.map(|p| p.exe.clone()).unwrap_or_default(), p.map(|p| ms(p.started)).unwrap_or(0));
            match end(pid) {
                Ok(()) => {
                    ended += 1;
                    crate::log!("child session {child}: ended pid {pid} ({exe}) {age} ms after it started, {why}");
                }
                Err(e) => crate::log!("child session {child}: could not end pid {pid} ({exe}) {age} ms after it started ({e}), {why}"),
            }
        }
        std::thread::sleep(if signed_in { w.pause(at) } else { FAST });
    }
    crate::log!("child session {child}: logon task watch over; {ended} processes ended");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 134_000_000_000_000_000;
    const SCHED: u32 = 100;

    fn at(secs: f64) -> u64 {
        (T as i64 + (secs * TICKS_PER_SEC as f64) as i64) as u64
    }

    fn proc(pid: u32, ppid: u32, secs: f64, exe: &str) -> Proc {
        Proc { pid, ppid, started: at(secs), exe: exe.into(), cmd: String::new() }
    }

    fn run(pid: u32, secs: f64, exe: &str, cmd: &str) -> Proc {
        Proc { cmd: cmd.into(), ..proc(pid, SCHED, secs, exe) }
    }

    fn watch() -> Watch {
        let tasks = HashMap::from([
            (r"\SWL-Guard".to_string(), Duration::ZERO),
            (r"\SWL-Alerts".to_string(), Duration::ZERO),
            (r"\PowerToys\Autorun for u".to_string(), Duration::from_secs(3)),
            (r"\Adobe Acrobat Update Task".to_string(), Duration::from_secs(720)),
        ]);
        let actions = vec![
            Action::new(r"\SWL-Guard", "wscript.exe", r#""C:\Users\u\swl-alerts\run-hidden-guard.vbs""#),
            Action::new(r"\SWL-Alerts", "wscript.exe", r#""C:\Users\u\swl-alerts\run-hidden.vbs""#),
            Action::new(r"\PowerToys\Autorun for u", r"C:\Users\u\AppData\Local\PowerToys\PowerToys.exe", ""),
            Action::new(r"\Adobe Acrobat Update Task", r"C:\Program Files (x86)\Common Files\Adobe\ARM\1.0\AdobeARM.exe", ""),
        ];
        Watch::new(T, SCHED, tasks, actions, r"D:\cua-mcp\cua-mcp.exe", r"C:\WINDOWS")
    }

    const GUARD_VBS: &str = r#""C:\WINDOWS\System32\wscript.exe" "C:\Users\u\swl-alerts\run-hidden-guard.vbs""#;
    const ADOBE: &str = r"C:\Program Files (x86)\Common Files\Adobe\ARM\1.0\AdobeARM.exe";

    #[test]
    fn a_task_is_known_by_its_program_and_arguments() {
        let mut w = watch();
        let procs = [
            run(41, 0.3, r"C:\WINDOWS\System32\wscript.exe", GUARD_VBS),
            run(42, 3.5, r"C:\Users\u\AppData\Local\PowerToys\PowerToys.exe", r#""C:\Users\u\AppData\Local\PowerToys\PowerToys.exe""#),
            run(43, 0.3, r"C:\WINDOWS\System32\wscript.exe", r#"wscript.exe "C:\Users\u\other.vbs""#),
        ];
        let ended = w.to_end(&procs);
        let why: Vec<&str> = ended.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(
            why,
            [r"logon task \SWL-Guard", r"logon task \PowerToys\Autorun for u"],
            "not the Alerts task, whose script name is a prefix; not a script of no logon task"
        );
    }

    #[test]
    fn a_copy_of_a_logon_task_and_all_it_started_are_ended() {
        let mut w = watch();
        let procs = [
            run(11, 0.4, r"C:\WINDOWS\System32\wscript.exe", GUARD_VBS),
            proc(12, 11, 0.5, r"C:\Users\u\AppData\Local\Programs\Python\pythonw.exe"),
            proc(13, 12, 0.6, r"C:\x\node.exe"),
        ];
        let mut ended: Vec<u32> = w.to_end(&procs).into_iter().map(|(p, _)| p).collect();
        ended.sort();
        assert_eq!(ended, [11, 12, 13]);
        // A process that started before the ended one under the same pid is not its child.
        assert!(w.to_end(&[proc(15, 11, 0.2, r"C:\x\older.exe")]).is_empty());
        // A grandchild that shows up later, its parent already ended and gone.
        let later = [proc(14, 13, 0.9, r"C:\x\helper.exe")];
        assert_eq!(w.to_end(&later).len(), 1);
        assert!(w.to_end(&later).is_empty(), "each process is ended once");
    }

    #[test]
    fn windows_tasks_cua_mcp_and_runs_not_made_by_the_sign_in_are_left_alone() {
        let mut w = watch();
        let procs = [
            run(21, 0.3, r"C:\WINDOWS\System32\taskhostw.exe", "taskhostw.exe -RegisterDevice"),
            run(22, 0.3, r"D:\cua-mcp\cua-mcp.exe", r#""D:\cua-mcp\cua-mcp.exe" session-agent --instance x"#),
            run(23, -60.0, r"C:\WINDOWS\System32\wscript.exe", GUARD_VBS),
            run(24, 5.0, ADOBE, ADOBE),
            run(25, 0.3, r"C:\WINDOWS\System32\powershell.exe", r"powershell.exe -File C:\x\time-task.ps1"),
            proc(26, 22, 1.0, r"C:\Program Files\WindowsApps\WinUIGallery.exe"),
        ];
        assert!(
            w.to_end(&procs).is_empty(),
            "a Windows task, cua-mcp's agent and an app it started, a run from before, a delayed task not due, a script no logon task runs"
        );
        // The delayed task's copy, when it is due.
        assert_eq!(w.to_end(&[run(27, 721.0, ADOBE, ADOBE)]).len(), 1);
    }

    #[test]
    fn a_batch_file_task_is_known_by_the_cmd_exe_that_runs_it() {
        let tasks = HashMap::from([(r"\Scan".to_string(), Duration::ZERO)]);
        let actions = vec![Action::new(r"\Scan", r"D:\x\watch.cmd", "")];
        let mut w = Watch::new(T, SCHED, tasks, actions, r"D:\cua-mcp\cua-mcp.exe", r"C:\WINDOWS");
        let procs = [
            run(51, 0.3, r"C:\WINDOWS\System32\cmd.exe", r#"C:\WINDOWS\system32\cmd.exe /c "D:\x\watch.cmd""#),
            run(52, 0.3, r"C:\WINDOWS\System32\cmd.exe", r#"C:\WINDOWS\system32\cmd.exe /c "D:\x\other.cmd""#),
        ];
        let ended: Vec<(u32, String)> = w.to_end(&procs);
        assert_eq!(ended, [(51, r"logon task \Scan".to_string())]);
    }

    #[test]
    fn a_task_this_user_cannot_read_is_ended_only_for_a_program_outside_windows() {
        let mut w = watch();
        let procs = [run(31, 0.5, r"C:\Program Files\AMD\CNext\CNext\cncmd.exe", "cncmd.exe startwithdelay"), run(32, 0.5, r"C:\WINDOWS\system32\rundll32.exe", "rundll32.exe x")];
        let ended: Vec<u32> = w.to_end(&procs).into_iter().map(|(p, _)| p).collect();
        assert_eq!(ended, [31]);
    }

    #[test]
    fn the_watch_looks_often_only_around_due_times_and_ends_after_the_last() {
        let w = watch();
        assert_eq!(w.pause(Duration::from_secs(2)), FAST, "right after the sign-in");
        assert_eq!(w.pause(Duration::from_secs(7)), FAST, "while the 3 s task may start");
        assert_eq!(w.pause(Duration::from_secs(9)), IDLE_AT_MOST, "past the 3 s task's window");
        assert_eq!(w.pause(Duration::from_secs(60)), IDLE_AT_MOST, "between due times it only checks the session");
        assert_eq!(w.pause(Duration::from_millis(718_500)), Duration::from_millis(500), "it wakes when the delayed task's window opens");
        assert_eq!(w.pause(Duration::from_secs(719)), FAST, "just before the delayed task");
        assert_eq!(w.length(), Duration::from_secs(750));
        let long = Watch::new(T, SCHED, HashMap::from([("\\x".into(), Duration::from_secs(7200))]), Vec::new(), "", r"C:\WINDOWS");
        assert_eq!(long.length(), WATCH_AT_MOST);
    }

    #[test]
    fn task_programs_read_with_their_environment_variables_filled_in() {
        let a = Action::new(r"\x", r"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe", r"-File  %NO_SUCH_VAR%\a.ps1");
        assert_eq!(a.exe, "powershell.exe");
        assert_eq!(a.args, r"-file %no_such_var%\a.ps1", "unknown variables stay, spaces collapse");
        let windir = std::env::var("SystemRoot").unwrap().to_lowercase();
        assert_eq!(Action::new(r"\x", "a.exe", r"%SystemRoot%\b").args, format!(r"{windir}\b"));
    }

    #[test]
    fn trigger_delays_and_trigger_users_read_as_task_scheduler_writes_them() {
        assert_eq!(iso_duration("PT15S"), Some(Duration::from_secs(15)));
        assert_eq!(iso_duration("PT2M"), Some(Duration::from_secs(120)));
        assert_eq!(iso_duration("P1DT1H30M"), Some(Duration::from_secs(86_400 + 5_400)));
        assert_eq!(iso_duration(""), Some(Duration::ZERO));
        assert_eq!(iso_duration("15S"), None);
        assert!(for_this_user("", "alice", "S-1-5-21-1"));
        assert!(for_this_user(r"WORKSTATION\alice", "alice", "S-1-5-21-1"));
        assert!(for_this_user("S-1-5-21-1", "alice", "S-1-5-21-1"));
        assert!(!for_this_user(r"WORKSTATION\admin", "alice", "S-1-5-21-1"));
    }
}
