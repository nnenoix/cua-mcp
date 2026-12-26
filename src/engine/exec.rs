//! Step execution for act and skill replay: batching, name resolution, waits and settles.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::auth::elicit_unlocked;
use super::menu_chain::{self, MenuChains, Poll};
use super::{
    AuthScope, BatchItem, Content, DAction, DCond, DEFAULT_EXPECT_MS, DEFAULT_WAIT_MS, Driver, Engine, InputKind, Kind, NAME_WAIT_MS,
    NEW_TEXT_MAX, Pointer, READ_STEP_MAX, SETTLE_MS, TRANSITION_MS, TargetInfo, ToolOutput, app_wait, arg_str, compact_read_text,
    dedup_consecutive_read, lock_or_recover, names,
};
use crate::config::Isolate;
use crate::model::{self, Delta, Snapshot};
use crate::session::Session;
use crate::steps::{self, Action, Button, Chord, ElemRef, Expect, Mods, Point, Step, TypeMode};

/// Whether a step may run inside an isolated target's agent batch: a plain action by id or pixel
/// with nothing to wait for, look up, record or confirm between it and the next step.
pub(crate) fn batchable(kind: Kind, step: &Step, recording: bool) -> bool {
    matches!(kind, Kind::Session(_))
        && !recording
        && step.expect.is_none()
        && step.if_text.is_none()
        && step.if_not_text.is_none()
        && !step.optional
        && step.repeat.is_none()
        && step.until.is_none()
        && step.name_ref().is_none()
        && step.to_name_ref().is_none()
        && match &step.action {
            Action::Click { .. }
            | Action::Drag { .. }
            | Action::MouseDown { .. }
            | Action::MouseUp { .. }
            | Action::Wheel { .. }
            | Action::ScrollTo { .. }
            | Action::Key { .. } => true,
            Action::Hover { .. } => step.timeout_ms.is_none(),
            Action::Type { mode: TypeMode::Insert | TypeMode::Keys, clear, .. } => !clear,
            _ => false,
        }
}

/// A step needs no settle when the next one follows on causally (field to field, or after a
/// hover, scroll or key that changes nothing the next step depends on).
/// Hotkeys that commonly open a modal popup, search box, or dropdown (F3, Shift+A, Ctrl+Shift+P,
/// Ctrl+F, Enter, Escape) must settle before the next step in a batch runs so typing doesn't race.
fn is_opening_key(chords: &[Chord]) -> bool {
    chords.iter().any(|c| {
        !c.mods.is_empty()
            || (c.key.starts_with('F') && c.key.len() >= 2 && c.key[1..].chars().all(|d| d.is_ascii_digit()))
            || matches!(c.key.as_str(), "Enter" | "Escape" | "ContextMenu")
    })
}

fn settle_skippable(step: &Step, next: Option<&Step>) -> bool {
    next.is_some_and(|nxt| {
        step.expect.is_none()
            && match (&step.action, &nxt.action) {
                (Action::Type { submit: None, .. }, Action::Type { .. }) => true,
                (Action::Hover { .. }, _) => true,
                (Action::KeyDown { .. } | Action::KeyUp { .. } | Action::MouseDown { .. } | Action::MouseUp { .. }, _) => true,
                (
                    Action::Drag { .. },
                    Action::KeyUp { .. } | Action::MouseUp { .. } | Action::Drag { .. } | Action::WaitFor { .. },
                ) => true,
                (Action::Key { chords }, _) => !is_opening_key(chords),
                (Action::ScrollTo { .. } | Action::Wheel { .. }, _) if !matches!(&nxt.action, Action::Read { .. } | Action::Parse { .. }) => true,
                _ => false,
            }
    })
}

/// How long a step settles after acting, unless the next one needs no settle or `timeout_ms` is 0.
fn step_settle(step: &Step, skip: bool) -> Option<Duration> {
    if skip || step.timeout_ms == Some(0) {
        return None;
    }
    let default_ms = match &step.action {
        Action::Key { chords } if is_opening_key(chords) => 2_200,
        _ => SETTLE_MS,
    };
    Some(Duration::from_millis(step.timeout_ms.unwrap_or(default_ms).min(SETTLE_MS * 4)))
}

/// Steps an agent batch ran: steps `from..from + done` are done; `failed` is the error of step
/// `from + done`, handled from there as that step's own failure.
struct Batched {
    done: usize,
    failed: Option<String>,
}

pub(super) const AFTER_PERFORM_PREFIX: &str = "\0performed:";

/// How long a step looks for the element it names, and how often.
#[derive(Clone, Copy)]
struct NameWait {
    timeout: Duration,
    poll: Poll,
}

impl NameWait {
    fn of(step: &Step, poll: Poll) -> NameWait {
        // `timeout_ms: 0` opts out of post-action settle while keeping normal name-mount resolution.
        let ms = match step.timeout_ms {
            None | Some(0) => NAME_WAIT_MS,
            Some(t) => t,
        };
        NameWait { timeout: Duration::from_millis(ms), poll }
    }
}

/// How long a `select` waits for its named group to render before clicking a lone choice
/// labelled like the option instead.
const CHOICE_GRACE: Duration = Duration::from_millis(300);

/// The one element of `snap` named `name` (exactly, else as part of its name or as its value);
/// None when there is none, an error when several match. Prefers a unique semantic control over a
/// generic `click` wrapper sharing the same label (common in SPAs like Gmail). Strips trailing
/// truncation ellipses (`…` / `...`) after exact match so clipped labels from `observe` still hit.
pub(super) fn named(snap: &Snapshot, name: &str) -> Result<Option<u32>, String> {
    let want = name.trim().to_lowercase();
    if let Some(found) = one_named(name, snap.elements.iter().filter(|e| e.name.to_lowercase() == want).collect())? {
        return Ok(Some(found));
    }
    let stripped = names::strip_ellipsis(&want);
    let needle = if stripped.is_empty() { want.as_str() } else { stripped };
    if needle != want
        && let Some(found) = one_named(name, snap.elements.iter().filter(|e| e.name.to_lowercase() == needle).collect())?
    {
        return Ok(Some(found));
    }
    one_named(
        name,
        snap.elements
            .iter()
            .filter(|e| {
                e.name.to_lowercase().contains(needle)
                    || e.value.as_deref().is_some_and(|v| {
                        let lv = v.to_lowercase();
                        lv == want || lv == needle
                    })
            })
            .collect(),
    )
}

/// The one element of the candidates for `name`: None when there are none, the only semantic
/// control among several, the unique `Input` when a Win32 ComboBox + its child Edit share a label
/// (e.g. `#32770` File Open/Save `"Имя файла:"` / `"File name:"`), else an error listing them.
pub(super) fn one_named(name: &str, v: Vec<&model::Element>) -> Result<Option<u32>, String> {
    match v.as_slice() {
        [one] => Ok(Some(one.id)),
        [] => Ok(None),
        many => {
            let semantic: Vec<&model::Element> = many.iter().copied().filter(|e| e.role != model::Role::Click).collect();
            if semantic.len() == 1 {
                return Ok(Some(semantic[0].id));
            }
            if semantic.len() == 2
                && semantic.iter().any(|e| e.role == model::Role::Combo)
                && let Some(inp) = semantic.iter().find(|e| e.role == model::Role::Input)
            {
                return Ok(Some(inp.id));
            }
            Err(format!(
                "name \"{name}\" matches {} elements: {}; use an id",
                many.len(),
                many.iter().take(6).map(|e| format!("[{}] {} \"{}\"", e.id, e.role.code(), e.name)).collect::<Vec<_>>().join(", ")
            ))
        }
    }
}

/// A step failed because the element it names is not (or no longer) on screen.
pub(super) fn element_missing(err: &str) -> bool {
    err.contains("no visible element named")
        || err.contains("no visible UIA or OCR label named")
        || err.contains("element is gone")
}

/// Security, policy, or cancellation refusals must never be swallowed by `optional: true`.
fn is_non_skippable_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("cancelled")
        || low.contains("denied")
        || low.contains("confirmation")
        || low.contains("allow_captcha")
        || low.contains("auth allow")
        || low.contains("upload allow")
        || low.contains("allowlist")
        || low.contains("refused focus-risking")
}

/// Most of the page's elements went away and nothing took their place: a view is loading.
pub fn looks_like_transition(before: &Snapshot, after: &Snapshot) -> bool {
    let b = before.elements.len();
    if b < 3 {
        return false;
    }
    let old: HashSet<u32> = before.elements.iter().map(|e| e.id).collect();
    let added = after.elements.iter().filter(|e| !old.contains(&e.id)).count();
    let kept = after.elements.len() - added;
    added == 0 && kept * 2 <= b
}

/// Lines of visible text that appeared (confirmations, errors), minus element names already listed.
pub fn new_text(before: &str, after: &str, snap: &Snapshot) -> Option<String> {
    let old: HashSet<&str> = before.lines().map(str::trim).collect();
    let names: HashSet<&str> = snap.elements.iter().map(|e| e.name.as_str()).collect();
    let mut seen = HashSet::new();
    let lines: Vec<&str> = after
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !old.contains(l) && !names.contains(l) && seen.insert(*l))
        .collect();
    (!lines.is_empty()).then(|| model::clip(&lines.join(" | "), NEW_TEXT_MAX))
}

struct StepLocks<'a, 'b> {
    // Field drop order is top-to-bottom: `lock_guard` drops before `child_guard`.
    lock_guard: Option<std::sync::MutexGuard<'a, ()>>,
    child_guard: Option<std::sync::MutexGuard<'b, ()>>,
    op_lock: &'a Mutex<()>,
    child_lane: &'b Mutex<()>,
}

impl<'a, 'b> StepLocks<'a, 'b> {
    fn new(op_lock: &'a Mutex<()>, child_lane: &'b Mutex<()>, is_child: bool) -> Self {
        // Strict lock order: child_lane -> op_lock.
        let child_guard = is_child.then(|| lock_or_recover(child_lane));
        let lock_guard = Some(lock_or_recover(op_lock));
        Self { lock_guard, child_guard, op_lock, child_lane }
    }

    fn ensure_child(&mut self) {
        if self.child_guard.is_none() {
            let _ = self.lock_guard.take();
            self.child_guard = Some(lock_or_recover(self.child_lane));
            self.lock_guard = Some(lock_or_recover(self.op_lock));
        }
    }

    fn without_locks_and_slot<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let had_child = self.child_guard.is_some();
        let _ = self.lock_guard.take();
        let _ = self.child_guard.take();
        let r = crate::workers::without_slot(f);
        if had_child {
            self.child_guard = Some(lock_or_recover(self.child_lane));
        }
        self.lock_guard = Some(lock_or_recover(self.op_lock));
        r
    }
}

impl Engine {
    // ---------- act ----------

    #[cfg(test)]
    pub(super) fn tool_act(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        self.tool_act_sess(session, None, args)
    }

    pub(super) fn tool_act_sess(&self, session: u64, elicit: Option<&Session>, args: &Value) -> Result<ToolOutput, String> {
        let default_id = arg_str(args, "target_id");
        let steps = steps::parse_steps(args.get("steps").unwrap_or(&Value::Null))?;
        let rev = args.get("rev").and_then(Value::as_u64);
        let parallel = args.get("parallel").and_then(Value::as_bool).unwrap_or(false);

        let mut step_targets: Vec<String> = Vec::with_capacity(steps.len());
        for (i, s) in steps.iter().enumerate() {
            let tid = s
                .target_id
                .as_deref()
                .or(default_id)
                .ok_or_else(|| format!("step {}: act needs target_id (top-level or on each step)", i + 1))?;
            step_targets.push(tid.to_string());
        }
        let first_id = &step_targets[0];
        if step_targets.iter().all(|t| t == first_id) {
            let out = self.run_steps(session, elicit, first_id, rev, &steps, true)?;
            let mut content = vec![Content::Text(out.text)];
            for (data, mime) in out.images {
                content.push(Content::Image { data, mime });
            }
            return Ok(ToolOutput { content, is_error: out.failed.is_some() });
        }

        if parallel {
            // Group steps by distinct target_id (preserving order within each target) and run all
            // target lanes concurrently; child_lane automatically serializes isolate:child targets.
            let mut groups: Vec<(String, Vec<Step>)> = Vec::new();
            for (step, tid) in steps.into_iter().zip(step_targets) {
                if let Some((_, list)) = groups.iter_mut().find(|(t, _)| t == &tid) {
                    list.push(step);
                } else {
                    groups.push((tid, vec![step]));
                }
            }
            if groups.len() > 12 {
                return Err("parallel act accepts at most 12 distinct targets".into());
            }
            let next = std::sync::atomic::AtomicUsize::new(0);
            let out_slots: Mutex<Vec<Option<Result<RunOutcome, String>>>> =
                Mutex::new((0..groups.len()).map(|_| None).collect());
            let workers = groups.len().min(crate::workers::POOL.effective_limit().max(2));
            crate::workers::without_slot(|| {
                std::thread::scope(|s| {
                    for _ in 0..workers {
                        let next = &next;
                        let out_slots = &out_slots;
                        let groups = &groups;
                        s.spawn(move || loop {
                            let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= groups.len() {
                                break;
                            }
                            let (tid, grp_steps) = &groups[idx];
                            let grp_rev = if default_id == Some(tid.as_str()) { rev } else { None };
                            let res = self.run_steps(session, elicit, tid, grp_rev, grp_steps, true);
                            lock_or_recover(out_slots)[idx] = Some(res);
                        });
                    }
                });
            });
            let results: Vec<Result<RunOutcome, String>> = out_slots
                .into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .into_iter()
                .map(|r| r.unwrap_or_else(|| Err("act worker panicked".into())))
                .collect();
            let mut combined = String::new();
            let mut images = Vec::new();
            let mut any_error = false;
            for (i, ((tid, _), res)) in groups.into_iter().zip(results).enumerate() {
                if i > 0 {
                    combined.push_str("\n---\n");
                }
                match res {
                    Ok(o) => {
                        if o.failed.is_some() {
                            any_error = true;
                        }
                        let _ = writeln!(combined, "[{tid}]");
                        combined.push_str(o.text.trim_end());
                        for (data, mime) in o.images {
                            images.push(Content::Image { data, mime });
                        }
                    }
                    Err(e) => {
                        any_error = true;
                        let _ = write!(combined, "[{tid}]\nerror: {e}");
                    }
                }
            }
            let mut content = vec![Content::Text(combined)];
            content.extend(images);
            return Ok(ToolOutput { content, is_error: any_error });
        }

        // Sequential multi-target run: split into contiguous same-target runs in exact step order.
        let mut runs: Vec<(String, Vec<Step>)> = Vec::new();
        for (step, tid) in steps.into_iter().zip(step_targets) {
            if let Some((last_tid, list)) = runs.last_mut()
                && last_tid == &tid
            {
                list.push(step);
            } else {
                runs.push((tid, vec![step]));
            }
        }
        let mut combined = String::new();
        let mut images = Vec::new();
        let mut any_error = false;
        let mut used_rev = false;
        for (i, (tid, run_steps)) in runs.into_iter().enumerate() {
            if i > 0 {
                combined.push_str("\n---\n");
            }
            let run_rev = if !used_rev && default_id == Some(tid.as_str()) {
                used_rev = true;
                rev
            } else {
                None
            };
            match self.run_steps(session, elicit, &tid, run_rev, &run_steps, true) {
                Ok(o) => {
                    let failed = o.failed.is_some();
                    let _ = writeln!(combined, "[{tid}]");
                    combined.push_str(o.text.trim_end());
                    for (data, mime) in o.images {
                        images.push(Content::Image { data, mime });
                    }
                    if failed {
                        any_error = true;
                        break;
                    }
                }
                Err(e) => {
                    any_error = true;
                    let _ = write!(combined, "[{tid}]\nerror: {e}");
                    break;
                }
            }
        }
        let mut content = vec![Content::Text(combined)];
        content.extend(images);
        Ok(ToolOutput { content, is_error: any_error })
    }

    /// Navigate to a learned screen using the shortest BFS click/select path in `self.graph`.
    pub fn goto_screen(&self, session: u64, elicit: Option<&Session>, id: &str, query: &str) -> Result<ToolOutput, String> {
        let (info, d) = self.resolve(id)?;
        let (_, cur) = self.snap(id, &info, d.as_ref(), false)?;
        let app_key = crate::graph::app_key_of(&cur.location, &info.app);
        let (edges, dest) = self.graph.find_path(&app_key, &cur, query, false)?;
        if edges.is_empty() {
            return Ok(ToolOutput::text(format!("already on '{}'", dest.title)));
        }
        let mut steps = crate::graph::edges_to_steps(&edges);
        for s in steps.iter_mut().skip(1) {
            if s.timeout_ms.is_none() {
                s.timeout_ms = Some(5_000);
            }
        }
        let out = self.run_steps(session, elicit, id, None, &steps, false)?;
        let mut text = format!("goto '{}' ({} hops)\n{}", dest.title, steps.len(), out.text);
        // Only forget an edge when the page actually rendered a different UI (never on an empty/loading slow page).
        let page_loaded = self
            .latest(id)
            .is_none_or(|snap| !snap.elements.is_empty() && !looks_like_transition(&cur, &snap));
        if page_loaded
            && let Some(e) = out.failed.as_deref().filter(|f| element_missing(f)).and(edges.get(out.done))
            && steps.len() == edges.len()
            && self.graph.prune_edge(&app_key, &e.from, &e.to, &e.op, e.name.as_deref())
        {
            let _ = writeln!(text, "note: forgot the learned step {} \"{}\" (no such element now)", e.op, e.name.as_deref().unwrap_or(""));
        }
        let mut content = vec![Content::Text(text)];
        for (data, mime) in out.images {
            content.push(Content::Image { data, mime });
        }
        Ok(ToolOutput { content, is_error: out.failed.is_some() })
    }

    /// Execute steps on a target. Shared by `act` and skill replay.
    pub fn run_steps(&self, session: u64, elicit: Option<&Session>, id: &str, rev: Option<u64>, steps: &[Step], record: bool) -> Result<RunOutcome, String> {
        let (mut info, mut d) = self.resolve(id)?;
        let child_lane = self.child_lane.clone();
        let lock = self.op_lock(id);
        let mut locks = StepLocks::new(&lock, &child_lane, info.kind == Kind::Session(Isolate::Child));
        self.lease(session, id)?;
        let (now_rev, now) = self.snap(id, &info, d.as_ref(), false)?;
        let mut batch_ctx = BatchCtx::from_snapshot(&now);
        if let Some(r) = rev.filter(|r| *r != now_rev) {
            let stale_fallbacks = self.check_stale(id, r, now_rev, &now, steps)?;
            batch_ctx.stale_fallbacks = stale_fallbacks;
        }
        let mut done = 0usize;
        let mut failed: Option<String> = None;
        let mut notes: Vec<String> = Vec::new();
        let mut captured: Vec<(String, String)> = Vec::new();
        let mut images: Vec<(String, String)> = Vec::new();
        let mut held_keys: Vec<Chord> = Vec::new();
        let mut had_captcha_action = false;
        let recording = record && self.skills.is_recording(session);
        // Tag active user Chrome tab with this session's group so target="_blank" child popups
        // spawned by this act batch land directly in the session's named group (never moving user-owned tabs).
        if info.kind == Kind::User {
            let grp = self.resolve_session_group(session, None, Some(&info.app), None);
            d.assign_tab_group(&info.handle, &grp, false);
        }
        // Pages report what text appeared (a confirmation, an error) along with the element changes.
        // When an act batch only scrolls one container, scope `new text` to that container so live
        // sidebar chatter (typing indicators, unread counts) does not pollute the scroll response.
        let web = matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp);
        let has_reads = steps.iter().any(|s| matches!(s.action, Action::Read { .. } | Action::Eval { .. } | Action::Parse { .. }));
        let scroll_scope_ptr: Option<Pointer> = if web && !has_reads {
            let mut anchor: Option<Pointer> = None;
            let mut ok = false;
            for st in steps {
                match &st.action {
                    Action::WaitFor { .. } | Action::WaitSettle { .. } | Action::Assert { .. } => {}
                    Action::Wheel { at: Some(p), .. } => {
                        if let Ok(resolved) = self.resolve_point_with_fallback(id, p, &batch_ctx) {
                            match &anchor {
                                None => {
                                    anchor = Some(resolved);
                                    ok = true;
                                }
                                Some(prev) if *prev == resolved => {}
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok { anchor } else { None }
        } else {
            None
        };
        let text_before = if web && !has_reads {
            match scroll_scope_ptr.as_ref() {
                Some(p) => d.text_at(&info.handle, p).ok(),
                None => d.text(&info.handle).ok(),
            }
        } else {
            None
        };
        let desktop = matches!(info.kind, Kind::Window | Kind::Session(_));
        let os_before = d.desktop_state(&info.handle);
        let mut delivered_notes: Vec<String> = Vec::new();
        let pixel_first = desktop && crate::profile::is_pixel_only_tree(&now.elements);
        batch_ctx.pixel_first = pixel_first;
        let mut frame_before = if pixel_first && !has_reads { d.capture(&info.handle).ok() } else { None };
        let mut step_frame = frame_before.clone();
        // Batches may start again from `batch_from` (not at the step a batch stopped at).
        let mut batch_from = 0usize;
        // A batch's failure, handed to the step it stopped at as that step's first attempt.
        let mut carried: Option<String> = None;
        let mut menus = MenuChains::plan(info.kind, recording, steps, &now);
        let mut i = 0usize;
        while let Some(step) = steps.get(i) {
            if crate::workers::is_cancelled() {
                failed = Some(format!("step {}/{} {} cancelled by client", i + 1, steps.len(), step.op.name()));
                break;
            }
            if i >= batch_from
                && let Some(b) = self.run_batched(id, &info, d.as_ref(), steps, i, recording, !held_keys.is_empty(), &menus)
            {
                for s in &steps[i..i + b.done] {
                    match &s.action {
                        Action::MouseDown { at, button, mods, warp } => {
                            if let Ok(ptr) = self.resolve_point(id, at) {
                                batch_ctx.held_mouse = Some((ptr, *button, *mods, *warp));
                            }
                        }
                        Action::MouseUp { .. } => batch_ctx.held_mouse = None,
                        _ => {}
                    }
                }
                done += b.done;
                batch_from = i + b.done + 1;
                carried = b.failed;
                if b.done > 0 {
                    i += b.done;
                    continue;
                }
            }
            if step.if_text.is_some() || step.if_not_text.is_some() {
                let vis = self.visible_text_for_guard(id, &info, d.as_ref());
                let cond_ok = step.if_text.as_ref().is_none_or(|t| vis.contains(&t.to_lowercase()))
                    && step.if_not_text.as_ref().is_none_or(|t| !vis.contains(&t.to_lowercase()));
                if !cond_ok {
                    done += 1;
                    notes.push(format!("step {}: skipped (condition false)", i + 1));
                    if recording {
                        let locs: HashMap<u32, String> =
                            step.all_ids().into_iter().filter_map(|e| self.locator_of(id, e).map(|l| (e, l))).collect();
                        self.skills.record_step(session, id, &info, step, &|e| locs.get(&e).cloned());
                    }
                    i += 1;
                    continue;
                }
            }
            // Parse owns its repeat loop so the first view always survives, even if until is already true.
            let parsing = matches!(step.action, Action::Parse { .. });
            let until = step.until.as_ref().filter(|_| !parsing);
            let max_iters = if parsing { 1 } else { step.repeat.unwrap_or(if until.is_some() { 10 } else { 1 }) };
            let is_transition_until = matches!(until, Some(Expect::Changed | Expect::PixelChanged(_)));
            if let Some(u) = until
                && !is_transition_until
                && self.check_until(id, &info, d.as_ref(), u, 0).unwrap_or(false)
            {
                done += 1;
                notes.push(format!("step {}: until already met (0 repeats)", i + 1));
                i += 1;
                continue;
            }
            // On pixel-first (OpenGL/GPU) windows, compute connected-component diff before pull-based
            // named steps and before standalone Type steps (so popup OCR scopes cleanly and dropped
            // typing inside a multi-step batch can still be detected and auto-escalated).
            let step_is_type = matches!(
                step.action,
                Action::Type { into: None, mode: TypeMode::Insert | TypeMode::Keys, .. }
            );
            let pre_type_frame = if pixel_first && step_is_type { d.capture(&info.handle).ok() } else { None };
            if pixel_first
                && i > 0
                && (step.name_ref().is_some() || step.to_name_ref().is_some())
                && let (Some(prev), Ok(cur)) = (step_frame.as_ref(), d.capture(&info.handle))
            {
                let d_mid = crate::vision::diff::compute(prev, &cur);
                if let Some(p) = d_mid.primary_popup(cur.width, cur.height) {
                    self.profiles.set_last_dirty(id, p.padded(&cur, 10));
                }
                step_frame = Some(cur);
            }
            // Skip blind quiet settle only on causally-safe mid-batch transitions (form field -> form field,
            // or non-mutating hover/scroll/key); keep adaptive settle before clicks/selects after search/sort.
            let skip_settle = settle_skippable(step, steps.get(i + 1));
            let (poll, leads_on) = (menus.poll(i), menus.leads_on(i));
            let mut attempt = |cur_info: &TargetInfo, cur_d: &dyn Driver, locks: &mut StepLocks<'_, '_>, ctx: &mut BatchCtx| {
                let mut ocr_note: Option<String> = None;
                let web_canvas_only = matches!(cur_info.kind, Kind::Tab | Kind::User | Kind::AppCdp)
                    && self.latest(id).is_some_and(|s| s.elements.is_empty());
                let allow_ocr = (matches!(cur_info.kind, Kind::Window | Kind::Session(_)) || web_canvas_only)
                    && matches!(
                        step.action,
                        Action::Click { .. }
                            | Action::Hover { .. }
                            | Action::Drag { .. }
                            | Action::MouseDown { .. }
                            | Action::MouseUp { .. }
                            | Action::Wheel { .. }
                            | Action::Read { .. }
                    );
                let resolved = match step.name_ref() {
                    Some(name) => self
                        .resolve_name_or_ocr(id, cur_info, cur_d, name, step.select_option(), NameWait::of(step, poll), allow_ocr)
                        .map(|r| match r {
                            ResolvedName::Id(e) => {
                                // The item found shows whether the click before it opened a menu (a split button may not).
                                if let Some(snap) = self.latest(id) {
                                    menus.found(i, e, &snap);
                                }
                                step.with_id(e)
                            }
                            ResolvedName::Pixel(x, y, matched) => {
                                ocr_note = Some(format!("ocr \"{matched}\" -> {:.0},{:.0}", x, y));
                                step.with_pixel(x, y)
                            }
                        }),
                    None => Ok(step.clone()),
                }
                .and_then(|s| match s.to_name_ref() {
                    Some(name) => self
                        .resolve_name_or_ocr(id, cur_info, cur_d, name, None, NameWait::of(&s, poll), allow_ocr)
                        .map(|r| match r {
                            ResolvedName::Id(e) => s.with_to_id(e),
                            ResolvedName::Pixel(x, y, _) => s.with_to_pixel(x, y),
                        }),
                    None => Ok(s),
                });
                resolved.and_then(|s| {
                    let locs: HashMap<u32, String> = if recording {
                        s.all_ids().into_iter().filter_map(|e| self.locator_of(id, e).map(|l| (e, l))).collect()
                    } else {
                        HashMap::new()
                    };
                    // The chain's next step looks into the menu this click opens instead of waiting for quiet.
                    let opening = if leads_on { self.latest(id).and_then(|snap| menu_chain::opening(&s, &snap)) } else { None };
                    self.run_step(
                        session,
                        elicit,
                        id,
                        cur_info,
                        cur_d,
                        &s,
                        locks,
                        skip_settle || opening.is_some(),
                        recording,
                        &mut held_keys,
                        ctx,
                    )
                    .map(|mut res| {
                        if let Some(on) = ocr_note {
                            res.note = Some(match res.note {
                                Some(prev) => format!("{on}; {prev}"),
                                None => on,
                            });
                        }
                        (res, s, locs, opening)
                    })
                })
            };
            let mut outcome = Err("repeat count was 0".to_string());
            for rep in 0..max_iters {
                if rep > 0 && crate::workers::is_cancelled() {
                    outcome = Err("request cancelled".into());
                    break;
                }
                let base_fp = if matches!(until, Some(Expect::Changed)) {
                    d.fingerprint(&info.handle).ok()
                } else {
                    None
                };
                let base_px = match until {
                    Some(Expect::PixelChanged(reg)) => d.region_hash(&info.handle, *reg).ok().map(|h| (*reg, h)),
                    _ => None,
                };
                let mut iter_out = match carried.take() {
                    Some(e) => Err(e),
                    None => attempt(&info, d.as_ref(), &mut locks, &mut batch_ctx),
                };
                // Auto-promote a freshly launched hidden-desktop target (0 prior mutations) to child
                // session if the very first mutating action needs real keyboard/pointer/clipboard.
                if rep == 0
                    && let Err(ref e) = iter_out
                    && !e.starts_with(AFTER_PERFORM_PREFIX)
                    && Self::is_desktop_capability_refusal(e)
                    && self.can_auto_promote_to_child(id, info.kind)
                    && let Ok((new_info, new_drv)) = self.promote_in_place(id, Isolate::Child)
                {
                    info = new_info;
                    d = new_drv;
                    if info.kind == Kind::Session(Isolate::Child) {
                        locks.ensure_child();
                    }
                    let _ = self.snap(id, &info, d.as_ref(), false);
                    notes.push(format!("auto-promoted {id} to child session for real input"));
                    iter_out = attempt(&info, d.as_ref(), &mut locks, &mut batch_ctx);
                }
                // The page rendered the element again between finding it and acting (nothing was done):
                // a fresh look finds it again, by name, or for an id as the same role and name.
                if matches!(&iter_out, Err(e) if !e.starts_with(AFTER_PERFORM_PREFIX) && e.contains("element is gone"))
                    && self.snap(id, &info, d.as_ref(), false).is_ok()
                {
                    iter_out = attempt(&info, d.as_ref(), &mut locks, &mut batch_ctx);
                }
                match iter_out {
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                    Ok(ok_val) => {
                        if let Some(u) = until {
                            let poll_ms = match step.timeout_ms {
                                Some(0) => 40,
                                Some(ms) => ms.min(1_500),
                                None => 220,
                            };
                            let met = match u {
                                Expect::Changed => match base_fp {
                                    Some(fp0) => app_wait(|| {
                                        d.wait(&info.handle, &DCond::Changed(fp0), Duration::from_millis(poll_ms))
                                    })
                                    .unwrap_or(false),
                                    None => false,
                                },
                                Expect::PixelChanged(_) => match base_px {
                                    Some((reg, h0)) => app_wait(|| {
                                        Self::wait_pixel_changed(d.as_ref(), &info.handle, reg, h0, Duration::from_millis(poll_ms))
                                    })
                                    .unwrap_or(false),
                                    None => false,
                                },
                                other => self.check_until(id, &info, d.as_ref(), other, poll_ms).unwrap_or(false),
                            };
                            if met {
                                if rep > 0 {
                                    notes.push(format!("step {}: until met after {} repeats", i + 1, rep + 1));
                                }
                                outcome = Ok(ok_val);
                                break;
                            }
                            if rep + 1 == max_iters {
                                outcome = Err(format!("{AFTER_PERFORM_PREFIX}until not met after {max_iters} repeats"));
                                break;
                            }
                        } else {
                            outcome = Ok(ok_val);
                        }
                    }
                }
            }
            match outcome {
                Ok((res, step, locs, opening)) => {
                    done += 1;
                    menus.ran(i, opening);
                    if !matches!(
                        step.action,
                        Action::WaitFor { .. } | Action::WaitSettle { .. } | Action::Assert { .. } | Action::Read { .. }
                    ) {
                        self.reg.lock().unwrap().mutated.insert(id.to_string());
                    }
                    if res.captcha_action {
                        had_captcha_action = true;
                    }
                    if let Some(c) = res.captured {
                        captured.push(c);
                    }
                    let already_pasted = res.note.as_deref().is_some_and(|n| n.contains("learned clipboard paste"));
                    if let Some(n) = res.note {
                        notes.push(format!("step {}: {n}", i + 1));
                    }
                    if let Some(del) = res.delivery {
                        if os_before.is_some() {
                            delivered_notes.push(format!("#{} {del}", i + 1));
                        } else {
                            notes.push(format!("step {}: {del}", i + 1));
                        }
                    }
                    // Mid-batch verified text escalation: if `op:"type"` on a pixel-first child window
                    // produced zero visual change (e.g. non-layout Cyrillic/English chars dropped by
                    // GHOST/SDL), auto-escalate that step to isolated clipboard paste and remember it.
                    if pixel_first
                        && !already_pasted
                        && info.kind == Kind::Session(Isolate::Child)
                        && let Some(ref pre_t) = pre_type_frame
                        && let Action::Type { into: None, text: typed_text, mode: TypeMode::Insert | TypeMode::Keys, submit, .. } = &step.action
                        && !typed_text.trim().is_empty()
                        && let Ok(post_t) = d.capture(&info.handle)
                        && crate::vision::diff::compute(pre_t, &post_t).dirty_rect.is_none()
                    {
                        let saved_clip = d.clipboard_get().ok();
                        if d.clipboard_set(typed_text).is_ok()
                            && let Ok(paste_chord) = Chord::parse("Ctrl+v")
                            && d.perform(&info.handle, &DAction::Key { chord: paste_chord }).is_ok()
                        {
                            if let Some(sub) = submit {
                                let _ = d.perform(&info.handle, &DAction::Key { chord: sub.clone() });
                            }
                            app_wait(|| std::thread::sleep(Duration::from_millis(80)));
                            if let Some(old) = saved_clip {
                                let _ = d.clipboard_set(&old);
                            }
                            if let Ok(after_paste) = d.capture(&info.handle)
                                && crate::vision::diff::compute(pre_t, &after_paste).dirty_rect.is_some()
                            {
                                self.profiles.set_text_transport(&info.app, crate::profile::TextTransport::Paste);
                                notes.push(format!("step {}: auto-escalated type -> clipboard paste", i + 1));
                            }
                        }
                    }
                    if recording && !res.sensitive_input {
                        self.skills.record_step(session, id, &info, &step, &|e| locs.get(&e).cloned());
                    }
                }
                Err(e) => {
                    let e = self.map_keys(id, e);
                    if let Some((from, note)) = menus.replay_from(i, &e, || self.snap(id, &info, d.as_ref(), false).ok().map(|(_, snap)| snap)) {
                        done -= i - from;
                        notes.push(note);
                        i = from;
                        continue;
                    }
                    if step.optional && !is_non_skippable_error(&e) {
                        done += 1;
                        let clean_e = e.strip_prefix(AFTER_PERFORM_PREFIX).unwrap_or(&e);
                        notes.push(format!("step {}: skipped optional ({clean_e})", i + 1));
                        if recording {
                            let locs: HashMap<u32, String> =
                                step.all_ids().into_iter().filter_map(|eid| self.locator_of(id, eid).map(|l| (eid, l))).collect();
                            self.skills.record_step(session, id, &info, step, &|eid| locs.get(&eid).cloned());
                        }
                        i += 1;
                        continue;
                    }
                    failed = Some(if let Some(rest) = e.strip_prefix(AFTER_PERFORM_PREFIX) {
                        format!("step {}/{} {} done; {rest} (not retried)", i + 1, steps.len(), step.op.name())
                    } else {
                        format!("step {}/{} {} failed: {e}", i + 1, steps.len(), step.op.name())
                    });
                    break;
                }
            }
            i += 1;
        }
        // Release any keys left held by `key_down` (and any mouse button left held on batch error)
        // so neither error nor batch exit leaves sticky inputs.
        for chord in held_keys.iter().rev() {
            let _ = d.perform(&info.handle, &DAction::KeyUp { chord: chord.clone() });
        }
        if failed.is_some()
            && let Some((at, button, mods, warp)) = batch_ctx.held_mouse.take()
        {
            let _ = d.perform(&info.handle, &DAction::MouseUp { at, button, mods, warp });
        }
        if crate::workers::is_cancelled() {
            return Err("request cancelled".into());
        }
        // An expect can be met while the page is still loading; let it finish before the final look.
        if failed.is_none() && steps.last().is_some_and(|s| s.expect.is_some() || matches!(s.action, Action::WaitFor { .. })) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        }
        let mut post_snap: Option<(u64, Arc<Snapshot>)> = None;
        if failed.is_none() {
            if web && had_captcha_action {
                app_wait(|| d.settle_captcha(&info.handle, Duration::from_millis(3500)));
            }
            post_snap = self.await_transition(id, &info, d.as_ref(), &now);
            if web && d.has_file_chooser(&info.handle) {
                notes.push("note: file chooser opened (intercepted, no OS dialog) — send op=\"type\" without id/name with the absolute local file path to upload".into());
            }
        }
        let (rev2, snap2) = match post_snap {
            Some(s) => s,
            None => self.snap(id, &info, d.as_ref(), false)?,
        };
        if failed.is_none() && steps.len() == 1 {
            let step = &steps[0];
            let elem_name = step
                .ids()
                .first()
                .and_then(|eid| now.elements.iter().find(|e| e.id == *eid))
                .map(|e| e.name.as_str());
            let app_key = crate::graph::app_key_of(&now.location, &info.app);
            self.graph.record(&app_key, &now, &snap2, step, elem_name);
        }
        let mut text = String::new();
        match &failed {
            None => {
                let _ = writeln!(text, "done {done}/{}", steps.len());
            }
            Some(f) => {
                let _ = writeln!(text, "{f}");
            }
        }
        for n in &notes {
            let _ = writeln!(text, "{n}");
        }
        if let Some(ref ob) = os_before
            && let Some(oa) = d.desktop_state(&info.handle)
        {
            let os_line = super::format_act_os_summary(ob, &oa, &delivered_notes);
            let _ = writeln!(text, "{os_line}");
            self.last_act_os.lock().unwrap().insert(
                id.to_string(),
                super::LastActOs {
                    at: Instant::now(),
                    last_input_tick: oa.last_input_tick,
                    fg_hwnd: oa.fg_hwnd,
                    fg_app: oa.fg_app,
                    target_is_fg: oa.target_is_fg,
                },
            );
        }
        // On pixel-first (OpenGL/GPU) windows, compute connected-component pixel diff and run
        // scoped OCR strictly inside dense localized clusters (never across hollow multi-panel spans).
        let mut pixel_summary: Option<String> = None;
        if failed.is_none()
            && pixel_first
            && crate::profile::is_pixel_only_tree(&snap2.elements)
            && !has_reads
            && let Some(ref before_img) = frame_before
            && let Ok(after_img) = d.capture(&info.handle)
        {
            let pre = crate::vision::diff::precompute(before_img, &after_img);
            let mut diff = pre.finish(None);
            let mut ambient_only = false;
            let mut continuous_pct: Option<f32> = None;
            // If a wide or multi-cluster change occurred, sample one quiet 55ms frame to detect
            // continuous 60-FPS ambient motion (animated viewports, playheads, video playback) and
            // subtract those tiles so static UI popups/menus still isolate cleanly.
            if (diff.clusters.len() >= 2 || diff.changed_pct > 1.0)
                && !crate::workers::is_cancelled()
            {
                app_wait(|| std::thread::sleep(Duration::from_millis(55)));
                if let Ok(after2) = d.capture(&info.handle)
                    && let Some(ambient) = crate::vision::diff::ambient_motion(&after_img, &after2)
                {
                    let filtered = pre.finish(Some(&ambient.mask));
                    if filtered.clusters.is_empty() {
                        diff = filtered;
                        ambient_only = true;
                    } else if crate::vision::diff::is_continuous_animation(
                        ambient.moved_ratio,
                        &filtered,
                        after_img.width,
                        after_img.height,
                    ) {
                        diff = filtered;
                        continuous_pct = Some(ambient.moved_ratio * 100.0);
                    } else {
                        diff = filtered;
                    }
                }
            }
            if let Some(pct) = continuous_pct {
                self.profiles.set_last_dirty(id, None);
                let static_hint = match diff.clusters.first() {
                    Some(c) => format!(
                        "; top static diff {},{} {}x{} fill={:.0}%",
                        c.region.x,
                        c.region.y,
                        c.region.w,
                        c.region.h,
                        c.fill_ratio * 100.0
                    ),
                    None => "; 0% static diff".to_string(),
                };
                pixel_summary = Some(format!(
                    "pixel: continuous animation (~{pct:.0}% moving{static_hint}); use vision crop to verify"
                ));
            } else if ambient_only {
                self.profiles.set_last_dirty(id, None);
                pixel_summary = Some("pixel: no visual change (ambient animation)".into());
            } else {
                if let Some(popup) = diff.primary_popup(after_img.width, after_img.height) {
                    self.profiles.set_last_dirty(id, popup.padded(&after_img, 10));
                } else if diff.dirty_rect.is_some() {
                    self.profiles.set_last_dirty(id, None);
                }
                let mut cluster_texts = Vec::new();
                let mut budget = NEW_TEXT_MAX;
                for c in diff.clusters.iter().take(2) {
                    if !c.is_ocr_worthy(after_img.width, after_img.height) || budget < 40 {
                        continue;
                    }
                    if let Some(pad) = c.padded(&after_img, 8)
                        && let Ok(lines) = crate::vision::ocr_cached(id, &after_img, pad, &info.title)
                    {
                        let mut seen = HashSet::new();
                        let joined: Vec<String> = lines
                            .into_iter()
                            .map(|l| l.text.trim().to_string())
                            .filter(|t| !t.is_empty() && seen.insert(t.clone()))
                            .collect();
                        if !joined.is_empty() {
                            let clipped = model::clip(&joined.join(" | "), budget);
                            budget = budget.saturating_sub(clipped.chars().count() + 16);
                            cluster_texts.push((c.region, c.zone, clipped));
                        }
                    }
                }
                pixel_summary = Some(crate::vision::diff::format_summary(&diff, &after_img, &cluster_texts));
            }
            let _ = frame_before.take();
        }
        if has_reads && failed.is_none() {
            self.baselines.lock().unwrap().insert((session, id.to_string()), rev2);
            let _ = writeln!(
                text,
                "{id} rev {rev2} \"{}\" {} ({} elements)",
                model::clip(&snap2.title, 80).replace('"', "'"),
                model::clip(&snap2.location, 100),
                snap2.elements.len()
            );
        } else if let Some(ps) = pixel_summary {
            self.baselines.lock().unwrap().insert((session, id.to_string()), rev2);
            let _ = writeln!(
                text,
                "{id} rev {rev2} \"{}\" {}",
                model::clip(&snap2.title, 80).replace('"', "'"),
                model::clip(&snap2.location, 100),
            );
            let _ = writeln!(text, "{ps}");
        } else {
            text.push_str(&self.render_for(session, id, rev2, &snap2, false));
            let text_after = if web {
                match scroll_scope_ptr.as_ref() {
                    Some(p) => d.text_at(&info.handle, p),
                    None => d.text(&info.handle),
                }
            } else {
                Err(String::new())
            };
            if let (Some(b), Ok(a)) = (text_before, text_after)
                && let Some(t) = new_text(&b, &a, &snap2)
            {
                let _ = writeln!(text, "new text: {t}");
            }
        }
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(text, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, &info, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(text, "downloads: {}", dls.join(" | "));
        }
        if web {
            if let Some((summary, b64, mime)) = self.captcha_crop(&info, d.as_ref(), &snap2, had_captcha_action) {
                let _ = writeln!(text, "{summary}");
                images.push((b64, mime));
            } else if had_captcha_action && failed.is_none() {
                let passed = snap2.elements.iter().any(|e| {
                    e.flags.has(model::Flags::CHECKED)
                        && (e.name.to_lowercase().contains("robot")
                            || e.name.to_lowercase().contains("робот")
                            || e.name.to_lowercase().contains("human")
                            || e.name.to_lowercase().contains("человек"))
                });
                if passed {
                    let _ = writeln!(text, "captcha: passed");
                }
            }
        }
        Ok(RunOutcome { text, failed, done, rev: rev2, captured, images })
    }

    /// Run the batchable steps from `i` on in one agent round trip; None when fewer than two
    /// qualify. When no step follows, the batch's look stands in for the next snapshot.
    #[allow(clippy::too_many_arguments)]
    fn run_batched(
        &self,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        steps: &[Step],
        i: usize,
        recording: bool,
        keys_held: bool,
        menus: &MenuChains,
    ) -> Option<Batched> {
        let mut items = Vec::new();
        // How many items are queued once each step's actions are in.
        let mut ends = Vec::new();
        let paste_mode = self.profiles.text_transport(&info.app) == crate::profile::TextTransport::Paste;
        let pixel_first = self.latest(id).is_some_and(|s| crate::profile::is_pixel_only_tree(&s.elements));
        for (j, step) in steps.iter().enumerate().skip(i) {
            let needs_verified_type = (paste_mode || pixel_first)
                && matches!(step.action, Action::Type { into: None, mode: TypeMode::Insert | TypeMode::Keys, .. });
            if !batchable(info.kind, step, recording) || menus.leads_on(j) || needs_verified_type {
                break;
            }
            // An unknown id ends the batch; one by one, that step reports it.
            let Ok(more) = self.batch_items(id, step, step_settle(step, settle_skippable(step, steps.get(j + 1)))) else { break };
            items.extend(more);
            ends.push(items.len());
        }
        if ends.len() < 2 {
            return None;
        }
        let look = i + ends.len() == steps.len() && !keys_held;
        let out = d.perform_batch(&info.handle, &items, look);
        let done = ends.iter().take_while(|e| **e <= out.done).count();
        if out.done > 0 {
            self.reg.lock().unwrap().mutated.insert(id.to_string());
        }
        let step_start = if done == 0 { 0 } else { ends[done - 1] };
        let partial = out.done > step_start;
        let failed = out
            .failed
            .or_else(|| (out.done < items.len()).then(|| format!("the agent stopped after {} of {} actions", out.done, items.len())))
            .map(|e| if partial && !e.starts_with(AFTER_PERFORM_PREFIX) { format!("{AFTER_PERFORM_PREFIX}{e}") } else { e });
        match (&failed, out.snapshot) {
            // After a failure the step-by-step path may look again, or promote the target first.
            (None, Some(raw)) if look => self.views.lock().unwrap().entry(id.to_string()).or_default().primed = Some(raw),
            (Some(_), _) => {
                if let Some(n) = &out.note {
                    crate::log!("batch on {id}: {n}");
                }
            }
            _ => {}
        }
        Some(Batched { done, failed })
    }

    /// The driver actions of a batchable step, the step's settle after its last one (as `run_step`
    /// performs a key sequence or a type with a submit key).
    fn batch_items(&self, id: &str, step: &Step, settle: Option<Duration>) -> Result<Vec<BatchItem>, String> {
        let actions = match &step.action {
            Action::Click { at, button, count, mods, warp } => {
                vec![DAction::Click { at: self.resolve_point(id, at)?, button: *button, count: *count, mods: *mods, warp: *warp }]
            }
            Action::Hover { at, warp } => vec![DAction::Hover { at: self.resolve_point(id, at)?, warp: *warp }],
            Action::Drag { from, to, button, mods, duration_ms, relative, path, warp } => vec![DAction::Drag {
                from: self.resolve_point(id, from)?,
                to: self.resolve_point(id, to)?,
                button: *button,
                mods: *mods,
                duration_ms: *duration_ms,
                human: false,
                relative: *relative,
                path: path.clone(),
                warp: *warp,
            }],
            Action::MouseDown { at, button, mods, warp } => {
                vec![DAction::MouseDown { at: self.resolve_point(id, at)?, button: *button, mods: *mods, warp: *warp }]
            }
            Action::MouseUp { at, button, mods, warp } => {
                vec![DAction::MouseUp { at: self.resolve_point(id, at)?, button: *button, mods: *mods, warp: *warp }]
            }
            Action::Wheel { at, dx, dy, mods } => vec![DAction::Wheel {
                at: at.as_ref().map(|p| self.resolve_point(id, p)).transpose()?,
                dx: *dx,
                dy: *dy,
                mods: *mods,
            }],
            Action::ScrollTo { at } => vec![DAction::ScrollTo { key: self.resolve_ref(id, at)? }],
            Action::Type { into, text, mode, clear, submit } => {
                let into = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                let typed = DAction::Type { into, text: text.clone(), keystrokes: matches!(mode, TypeMode::Keys), clear: *clear };
                std::iter::once(typed).chain(submit.iter().map(|c| DAction::Key { chord: c.clone() })).collect()
            }
            Action::Key { chords } if !chords.is_empty() => chords.iter().map(|c| DAction::Key { chord: c.clone() }).collect(),
            _ => return Err(format!("{} does not run in a batch", step.op.name())),
        };
        let last = actions.len() - 1;
        let settle_ms = settle.map(|t| t.as_millis() as u64);
        Ok(actions.into_iter().enumerate().map(|(k, action)| BatchItem { action, settle_ms: settle_ms.filter(|_| k == last) }).collect())
    }

    /// After a click that emptied the page or navigated a master-detail view (URL/hash changed
    /// before the new pane rendered), wait (bounded) for the next view instead of returning mid-load.
    /// Returns the snapshot taken here when no wait was needed, avoiding a duplicate post-act snap.
    fn await_transition(&self, id: &str, info: &TargetInfo, d: &dyn Driver, before: &Snapshot) -> Option<(u64, Arc<Snapshot>)> {
        let (rev, after) = self.snap(id, info, d, false).ok()?;
        let empty_transition = looks_like_transition(before, &after);
        let nav_pending = !empty_transition
            && before.location != after.location
            && {
                let old: HashSet<u32> = before.elements.iter().map(|e| e.id).collect();
                after.elements.iter().all(|e| old.contains(&e.id))
            };
        if !empty_transition && !nav_pending {
            return Some((rev, after));
        }
        let Ok(fp) = d.fingerprint(&info.handle) else { return None };
        let wait_ms = if empty_transition {
            TRANSITION_MS
        } else if after.elements.is_empty() {
            2_500
        } else {
            700
        };
        if app_wait(|| d.wait(&info.handle, &DCond::Changed(fp), Duration::from_millis(wait_ms))).unwrap_or(false) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(if empty_transition { SETTLE_MS } else { 500 })));
            None
        } else {
            Some((rev, after))
        }
    }

    fn check_stale(&self, id: &str, rev: u64, now_rev: u64, now: &Snapshot, steps: &[Step]) -> Result<HashMap<u32, (f64, f64)>, String> {
        let old = self
            .view_get(id, rev)
            .ok_or_else(|| format!("rev {rev} of {id} is too old; observe again"))?;
        let same_url = old.location == now.location;
        let mut stale_fallbacks = HashMap::new();
        for s in steps {
            let allow_coord_fallback = same_url && matches!(s.action, Action::Wheel { .. } | Action::Read { .. });
            for eid in s.ids() {
                let same = match (old.get(eid), now.get(eid)) {
                    (Some(o), Some(n)) => {
                        let role_ok = o.role == n.role;
                        let not_newly_disabled = o.flags.has(model::Flags::DISABLED) || !n.flags.has(model::Flags::DISABLED);
                        let (ocx, ocy) = o.rect.center();
                        let (ncx, ncy) = n.rect.center();
                        let near_same_slot = (ocx - ncx).abs() <= 160.0 && (ocy - ncy).abs() <= 80.0;
                        let name_ok = o.name == n.name || (same_url && near_same_slot);
                        if role_ok && not_newly_disabled && name_ok && o.name != n.name {
                            crate::log!(
                                "stale-tolerate {id} [{eid}] rev {rev}->{now_rev}: \"{}\" -> \"{}\"",
                                model::clip(&o.name, 40),
                                model::clip(&n.name, 40)
                            );
                        }
                        role_ok && not_newly_disabled && name_ok
                    }
                    _ => false,
                };
                if !same {
                    // For wheel/read on a live feed or chat on the same URL, a stale item id still
                    // sits inside the same scroll container: fall back to its old center coords.
                    if allow_coord_fallback && let Some(o) = old.get(eid) {
                        let (ocx, ocy) = o.rect.center();
                        stale_fallbacks.insert(eid, (ocx, ocy));
                        crate::log!(
                            "stale-fallback {id} [{eid}] rev {rev}->{now_rev} -> pixel ({ocx:.0},{ocy:.0})"
                        );
                        continue;
                    }
                    crate::log!("stale-reject {id} [{eid}] rev {rev}->{now_rev} same_url={same_url}");
                    let d = model::diff(&old, now);
                    return Err(stale_msg(id, rev, now_rev, eid, &d, now));
                }
            }
            if s.uses_pixels() && !old.layout_same(now) {
                return Err(format!("layout of {id} changed since rev {rev}; take vision or observe again before clicking pixels"));
            }
        }
        Ok(stale_fallbacks)
    }

    /// Resolve a step's `name` via DOM/UIA first, falling back to pull-based local word-level OCR
    /// grounding on desktop/isolated windows when UIA has 0 elements (OpenGL/GPU) or misses a
    /// custom-drawn label (hybrid panels).
    #[allow(clippy::too_many_arguments)]
    fn resolve_name_or_ocr(
        &self,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        name: &str,
        option: Option<&str>,
        wait: NameWait,
        allow_ocr_pixel: bool,
    ) -> Result<ResolvedName, String> {
        if !allow_ocr_pixel {
            return self.resolve_name(id, info, d, name, option, wait).map(ResolvedName::Id);
        }
        let start = Instant::now();
        let (deadline, choice_from) = (start + wait.timeout, start + wait.timeout.min(CHOICE_GRACE));
        let mut last_snap: Option<Arc<Snapshot>> = None;
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            let skip_uia = self.profiles.is_pixel_first(&info.app);
            if !skip_uia {
                let (_, snap) = self.snap(id, info, d, false)?;
                if let Some(found) = named(&snap, name)? {
                    return Ok(ResolvedName::Id(found));
                }
                let now = Instant::now();
                if let Some(opt) = option.filter(|_| now >= choice_from)
                    && let Some(found) = names::choice_named(&snap, opt).map_err(|e| format!("no visible element named \"{name}\", and the option {e}"))?
                {
                    return Ok(ResolvedName::Id(found));
                }
                let try_ocr_now = crate::profile::is_pixel_only_tree(&snap.elements) || now >= deadline;
                last_snap = Some(snap);
                if try_ocr_now
                    && let Some(hit) = self.resolve_via_ocr(id, info, d, name)?
                {
                    return Ok(hit);
                }
            } else if let Some(hit) = self.resolve_via_ocr(id, info, d, name)? {
                return Ok(hit);
            }
            let now = Instant::now();
            if now >= deadline {
                if let Some(snap) = last_snap.as_ref().filter(|s| {
                    matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp)
                        || !crate::profile::is_pixel_only_tree(&s.elements)
                }) {
                    return Err(names::name_miss(snap, name, option));
                }
                return Err(format!("no visible UIA or OCR label named \"{name}\"; use vision mode=\"ocr\" or \"crop\""));
            }
            app_wait(|| std::thread::sleep(wait.poll.every(now - start)));
        }
    }

    /// Pull-based local OCR grounding: supports optional spatial zone prefix (`"top_bar:Render"`,
    /// `"right_panel:Samples"`, `"popup:Mesh"`), checks recent localized popup `dirty_rect` first,
    /// and reports zones in any disambiguation list.
    fn resolve_via_ocr(&self, id: &str, info: &TargetInfo, d: &dyn Driver, name: &str) -> Result<Option<ResolvedName>, String> {
        let Ok(frame) = d.capture(&info.handle) else { return Ok(None) };
        let full = crate::vision::Region { x: 0, y: 0, w: frame.width, h: frame.height };
        let zones = crate::vision::diff::detect_zones(&frame);
        let (want_zone, label) = crate::vision::ground::parse_zone_prefix(name);
        let pick_one = |hits: Vec<crate::vision::ground::OcrHit>| -> Result<Option<ResolvedName>, String> {
            match hits.as_slice() {
                [] => Ok(None),
                [one] => Ok(Some(ResolvedName::Pixel(one.cx, one.cy, one.text.clone()))),
                many => {
                    if many[0].score - many[1].score >= 0.06 {
                        return Ok(Some(ResolvedName::Pixel(many[0].cx, many[0].cy, many[0].text.clone())));
                    }
                    let list: Vec<String> = many
                        .iter()
                        .take(5)
                        .map(|h| {
                            let z = crate::vision::diff::zone_of_point(&zones, h.cx, h.cy);
                            format!("\"{}\" at {:.0},{:.0} [{z}]", model::clip(&h.text, 30), h.cx, h.cy)
                        })
                        .collect();
                    Err(format!(
                        "name \"{name}\" matches {} OCR labels: {}; scope with \"<zone>:{label}\" or use x,y",
                        many.len(),
                        list.join("; ")
                    ))
                }
            }
        };
        let quadrant_ocr = |base: crate::vision::Region| -> Result<Option<ResolvedName>, String> {
            if (base.w as u64) * (base.h as u64) <= 700_000 {
                return Ok(None);
            }
            let hw = base.w / 2;
            let hh = base.h / 2;
            let ov = 24u32;
            let quads = [
                crate::vision::Region { x: base.x, y: base.y, w: (hw + ov).min(base.w), h: (hh + ov).min(base.h) },
                crate::vision::Region {
                    x: base.x + hw.saturating_sub(ov),
                    y: base.y,
                    w: base.w - hw.saturating_sub(ov),
                    h: (hh + ov).min(base.h),
                },
                crate::vision::Region {
                    x: base.x,
                    y: base.y + hh.saturating_sub(ov),
                    w: (hw + ov).min(base.w),
                    h: base.h - hh.saturating_sub(ov),
                },
                crate::vision::Region {
                    x: base.x + hw.saturating_sub(ov),
                    y: base.y + hh.saturating_sub(ov),
                    w: base.w - hw.saturating_sub(ov),
                    h: base.h - hh.saturating_sub(ov),
                },
            ];
            let mut merged = Vec::new();
            for q in quads {
                if let Ok(ql) = crate::vision::ocr_cached(id, &frame, q, &info.title) {
                    for h in crate::vision::ground::find_text(&ql, label) {
                        let dup = merged.iter().any(|k: &crate::vision::ground::OcrHit| (k.cx - h.cx).abs() <= 16.0 && (k.cy - h.cy).abs() <= 12.0);
                        if !dup {
                            merged.push(h);
                        }
                    }
                }
            }
            merged.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.w.total_cmp(&b.w)));
            pick_one(merged)
        };
        if let Some(zname) = want_zone {
            let region = if zname == "popup" {
                self.profiles.recent_dirty(id).unwrap_or(full)
            } else {
                zones.iter().find(|z| z.name == zname).map_or(full, |z| z.region)
            };
            let Ok(lines) = crate::vision::ocr_cached(id, &frame, region, &info.title) else { return Ok(None) };
            if let Some(found) = pick_one(crate::vision::ground::find_text(&lines, label))? {
                return Ok(Some(found));
            }
            return quadrant_ocr(region);
        }
        if let Some(dirty) = self.profiles.recent_dirty(id)
            && let Ok(lines) = crate::vision::ocr_cached(id, &frame, dirty, &info.title)
            && let Some(found) = pick_one(crate::vision::ground::find_text(&lines, label))?
        {
            return Ok(Some(found));
        }
        let Ok(lines) = crate::vision::ocr_cached(id, &frame, full, &info.title) else { return Ok(None) };
        if let Some(found) = pick_one(crate::vision::ground::find_text(&lines, label))? {
            return Ok(Some(found));
        }
        quadrant_ocr(full)
    }

    /// Find the one element whose name (or value) matches, on a fresh snapshot; an element not
    /// there yet (the app is still rendering) is looked for again until `wait` runs out. For a
    /// `select` whose group is no element (a fieldset of radios), `option` finds the one choice
    /// labelled like it.
    fn resolve_name(&self, id: &str, info: &TargetInfo, d: &dyn Driver, name: &str, option: Option<&str>, wait: NameWait) -> Result<u32, String> {
        let start = Instant::now();
        let (deadline, choice_from) = (start + wait.timeout, start + wait.timeout.min(CHOICE_GRACE));
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            let (_, snap) = self.snap(id, info, d, false)?;
            if let Some(found) = named(&snap, name)? {
                return Ok(found);
            }
            let now = Instant::now();
            if let Some(opt) = option.filter(|_| now >= choice_from)
                && let Some(found) = names::choice_named(&snap, opt).map_err(|e| format!("no visible element named \"{name}\", and the option {e}"))?
            {
                return Ok(found);
            }
            if now >= deadline {
                return Err(names::name_miss(&snap, name, option));
            }
            app_wait(|| std::thread::sleep(wait.poll.every(now - start)));
        }
    }

    /// The target as last seen.
    fn latest(&self, id: &str) -> Option<Arc<Snapshot>> {
        self.views.lock().unwrap().get(id)?.latest().map(|(_, snap)| snap)
    }

    fn resolve_point(&self, id: &str, p: &Point) -> Result<Pointer, String> {
        Ok(match p {
            Point::Element(e) => Pointer::Key(self.key_of(id, *e)?),
            Point::Named(n) => return Err(format!("element \"{n}\" was not resolved")),
            Point::Pixel(x, y) => Pointer::Pixel(*x, *y),
        })
    }

    fn resolve_ref(&self, id: &str, r: &ElemRef) -> Result<String, String> {
        match r {
            ElemRef::Id(e) => self.key_of(id, *e),
            ElemRef::Name(n) => Err(format!("element \"{n}\" was not resolved")),
        }
    }

    /// The element a `select` targets when it is itself the option (a radio, tab, list option or
    /// checkbox labelled like it), as last seen: selecting it means clicking it.
    fn option_choice(&self, id: &str, at: &ElemRef, option: &str) -> Option<model::Element> {
        let ElemRef::Id(e) = at else { return None };
        let (_, snap) = self.views.lock().unwrap().get(id)?.latest()?;
        snap.get(*e).filter(|el| names::is_option_element(el, option)).cloned()
    }

    fn resolve_cond(&self, id: &str, e: &Expect, d: &dyn Driver, handle: &str) -> Result<DCond, String> {
        Ok(match e {
            Expect::Text(t) => DCond::Text(t.clone()),
            Expect::NoText(t) => DCond::NoText(t.clone()),
            Expect::Url(t) => DCond::Url(t.clone()),
            Expect::Title(t) => DCond::Title(t.clone()),
            Expect::Exists(n) => DCond::Exists(self.key_of(id, *n)?),
            Expect::Gone(n) => DCond::Gone(self.key_of(id, *n)?),
            Expect::Value(n, v) => DCond::Value(self.key_of(id, *n)?, v.clone()),
            Expect::Changed => DCond::Changed(d.fingerprint(handle)?),
            Expect::PixelChanged(_) => return Err("pixel_changed is handled at the frame level".into()),
        })
    }

    pub(super) fn visible_text_for_guard(&self, id: &str, info: &TargetInfo, d: &dyn Driver) -> String {
        let mut vis = d.text(&info.handle).unwrap_or_default().to_lowercase();
        let snap = self.snap(id, info, d, false).ok().map(|(_, s)| s);
        if let Some(ref s) = snap {
            for e in &s.elements {
                if !e.name.is_empty() {
                    vis.push('\n');
                    vis.push_str(&e.name.to_lowercase());
                }
                if let Some(ref v) = e.value
                    && !v.is_empty()
                {
                    vis.push('\n');
                    vis.push_str(&v.to_lowercase());
                }
            }
        }
        let pixel_only = match info.kind {
            Kind::Window | Kind::Session(_) => {
                snap.as_ref().is_none_or(|s| crate::profile::is_pixel_only_tree(&s.elements))
            }
            Kind::Tab | Kind::AppCdp => snap.as_ref().is_some_and(|s| s.elements.is_empty()),
            Kind::User => false,
        };
        if pixel_only
            && let Ok(frame) = d.capture(&info.handle)
        {
            let full = crate::vision::Region { x: 0, y: 0, w: frame.width, h: frame.height };
            if let Ok(lines) = crate::vision::ocr_cached(id, &frame, full, "") {
                for l in lines {
                    if !l.text.is_empty() {
                        vis.push('\n');
                        vis.push_str(&l.text.to_lowercase());
                    }
                }
            }
        }
        vis
    }

    pub(super) fn check_until(&self, id: &str, info: &TargetInfo, d: &dyn Driver, u: &Expect, wait_ms: u64) -> Result<bool, String> {
        let pixel_only = match info.kind {
            Kind::Window | Kind::Session(_) => {
                self.latest(id).is_some_and(|s| crate::profile::is_pixel_only_tree(&s.elements))
            }
            Kind::Tab | Kind::AppCdp => self.latest(id).is_some_and(|s| s.elements.is_empty()),
            Kind::User => false,
        };
        match u {
            Expect::Text(needle) => {
                if app_wait(|| d.wait(&info.handle, &DCond::Text(needle.clone()), Duration::from_millis(wait_ms)))? {
                    return Ok(true);
                }
                if pixel_only {
                    return Ok(self.visible_text_for_guard(id, info, d).contains(&needle.to_lowercase()));
                }
                Ok(false)
            }
            Expect::NoText(needle) => {
                if pixel_only {
                    return Ok(!self.visible_text_for_guard(id, info, d).contains(&needle.to_lowercase()));
                }
                app_wait(|| d.wait(&info.handle, &DCond::NoText(needle.clone()), Duration::from_millis(wait_ms)))
            }
            other => {
                let c = self.resolve_cond(id, other, d, &info.handle)?;
                app_wait(|| d.wait(&info.handle, &c, Duration::from_millis(wait_ms)))
            }
        }
    }

    pub(super) fn wait_pixel_changed(d: &dyn Driver, handle: &str, region: Option<crate::vision::Region>, base: u64, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if crate::workers::is_cancelled() {
                return Err("request cancelled".into());
            }
            if d.region_hash(handle, region)? != base {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(60).min(deadline - now));
        }
    }

    fn wait_timeout_diagnostic(&self, id: &str, info: &TargetInfo, d: &dyn Driver, cond: &Expect, t: u64) -> String {
        let snap = self.snap(id, info, d, false).ok().map(|(_, s)| s);
        match (cond, snap.as_ref()) {
            (Expect::Url(want), Some(s)) => {
                format!("url did not match '{}' within {t}ms (current: '{}')", model::clip(want, 60), model::clip(&s.location, 100))
            }
            (Expect::Title(want), Some(s)) => {
                format!("title did not match '{}' within {t}ms (current: '{}')", model::clip(want, 60), model::clip(&s.title, 80))
            }
            (Expect::Text(want), Some(s)) => {
                format!("text '{}' did not appear within {t}ms (page: '{}')", model::clip(want, 60), model::clip(&s.title, 60))
            }
            (Expect::NoText(want), Some(s)) => {
                format!("text '{}' still present after {t}ms (page: '{}')", model::clip(want, 60), model::clip(&s.title, 60))
            }
            (Expect::Gone(eid), Some(s)) => match s.get(*eid) {
                Some(el) => format!("element [{eid}] {} \"{}\" still visible after {t}ms", el.role.code(), model::clip(&el.name, 50)),
                None => format!("not met within {t}ms"),
            },
            (Expect::Exists(eid), Some(_)) => format!("element [{eid}] not visible within {t}ms"),
            (Expect::Value(eid, want), Some(s)) => match s.get(*eid) {
                Some(el) => format!(
                    "element [{eid}] value did not equal '{}' within {t}ms (current: '{}')",
                    model::clip(want, 40),
                    model::clip(el.value.as_deref().unwrap_or(""), 40)
                ),
                None => format!("element [{eid}] value did not equal '{}' within {t}ms (element not visible)", model::clip(want, 40)),
            },
            _ => format!("not met within {t}ms"),
        }
    }

    fn reverify_after_elicit(&self, session: u64, id: &str, d: &dyn Driver, h: &str, approved_host: &str) -> Result<(), String> {
        if !self.reg.lock().unwrap().entries.contains_key(id) {
            return Err(format!("aborted: target '{id}' was closed during user confirmation"));
        }
        self.lease(session, id)?;
        let cur_host = d.page_scope(h).unwrap_or_default();
        if !cur_host.trim().eq_ignore_ascii_case(approved_host.trim()) {
            return Err(format!(
                "aborted: page host changed during user confirmation (approved '{approved_host}', now '{cur_host}')"
            ));
        }
        Ok(())
    }

    /// Permission to run JavaScript on a live page; the scope the script must be bound to.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn authorize_eval<'a>(
        &self,
        session: u64,
        elicit: Option<&Session>,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        op_lock: &'a Mutex<()>,
        guard: &mut Option<std::sync::MutexGuard<'a, ()>>,
    ) -> Result<String, String> {
        let h = info.handle.as_str();
        let scope = d.page_scope(h).filter(|s| !s.is_empty()).ok_or("eval blocked: the page's URL names no site or app to allow")?;
        if self.eval_allowed(&scope) {
            return Ok(scope);
        }
        let app_page = crate::net::is_app_scope(&scope);
        if app_page && info.kind != Kind::AppCdp {
            return Err(format!("eval blocked: {scope} is not an http(s) page; allow it via: cua-mcp eval allow {scope}"));
        }
        let hint = format!("(or allow JS eval on this {} via: cua-mcp eval allow {scope})", if app_page { "app page" } else { "domain" });
        let grant = super::auth::grant_place(info.kind, &scope, h);
        let place = if app_page {
            let port = h.split_once(':').map_or(h, |(port, _)| port);
            let title = model::clip(&info.title, 60).replace('"', "'");
            format!("{scope}, page \"{title}\" of the desktop app on 127.0.0.1:{port}")
        } else {
            scope.clone()
        };
        let msg = format!("Allow the agent to execute page JavaScript with your signed-in permissions on {place}?");
        let sess = elicit.ok_or_else(|| format!("eval blocked {hint}"))?;
        self.confirm_host(sess, &self.eval_grants, &grant, &msg, op_lock, guard).map_err(|e| format!("eval blocked: {e} {hint}"))?;
        self.reverify_after_elicit(session, id, d, h, &scope)?;
        Ok(scope)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_step(
        &self,
        session: u64,
        elicit: Option<&Session>,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        step: &Step,
        locks: &mut StepLocks<'_, '_>,
        skip_settle: bool,
        recording: bool,
        held_keys: &mut Vec<Chord>,
        ctx: &mut BatchCtx,
    ) -> Result<StepResult, String> {
        let h = info.handle.as_str();
        let is_browser = matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp);
        let mut step_note: Option<String> = None;
        let mut pw_granted_host: Option<String> = None;
        let mut sensitive_input = false;
        let mut action = match &step.action {
            Action::WaitFor { cond: Expect::PixelChanged(region) } => {
                let base = d.region_hash(h, *region)?;
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                let ok = if t >= 200 {
                    locks.without_locks_and_slot(|| {
                        app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))
                    })?
                } else {
                    app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))?
                };
                return if ok {
                    Ok(StepResult::default())
                } else {
                    Err(format!("pixels did not change within {t}ms"))
                };
            }
            Action::WaitFor { cond } => {
                let c = self.resolve_cond(id, cond, d, h)?;
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                let ok = if t >= 200 {
                    locks.without_locks_and_slot(|| app_wait(|| d.wait(h, &c, Duration::from_millis(t))))?
                } else {
                    app_wait(|| d.wait(h, &c, Duration::from_millis(t)))?
                };
                return if ok {
                    Ok(StepResult::default())
                } else {
                    Err(self.wait_timeout_diagnostic(id, info, d, cond, t))
                };
            }
            Action::WaitSettle { ms } => {
                if *ms > 0 {
                    // Pixel-first windows emit zero UIA WinEvents so DesktopDriver::settle exits
                    // after SETTLE_FIRST (~80 ms); held keys/buttons also require the full pause.
                    if ctx.pixel_first || !held_keys.is_empty() || ctx.held_mouse.is_some() {
                        let dur = Duration::from_millis(*ms);
                        if *ms >= 200 {
                            locks.without_locks_and_slot(|| app_wait(|| sleep_cancellable(dur)))?;
                        } else {
                            app_wait(|| sleep_cancellable(dur))?;
                        }
                    } else {
                        locks.without_locks_and_slot(|| app_wait(|| d.settle(h, Duration::from_millis(*ms))));
                    }
                }
                return Ok(StepResult::default());
            }
            Action::Assert { cond: Expect::PixelChanged(_) } => {
                return Err("assert does not support pixel_changed; use wait_for or step expect".into());
            }
            Action::Assert { cond } => {
                let c = self.resolve_cond(id, cond, d, h)?;
                let t = step.timeout_ms.unwrap_or(0);
                return if app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err("assertion is false".into())
                };
            }
            Action::Parse { at, .. } => {
                let ptr = at.as_ref().map(|p| self.resolve_point_with_fallback(id, p, ctx)).transpose()?;
                let data = self.parse_batch(id, info, d, step, ptr)?;
                return Ok(StepResult {
                    note: Some(format!("parse: {data}")),
                    captured: Some(("last_read".into(), data.to_string())),
                    ..StepResult::default()
                });
            }
            Action::Eval { code, key } => {
                if !is_browser {
                    return Err("eval runs on browser/CDP targets (t*, u*, c*) only".into());
                }
                let scope = if info.kind == Kind::Tab {
                    None
                } else {
                    Some(self.authorize_eval(session, elicit, id, info, d, locks.op_lock, &mut locks.lock_guard)?)
                };
                let wait = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                let before = match &step.expect {
                    Some(Expect::PixelChanged(r)) => Some((*r, d.region_hash(h, *r)?)),
                    _ => None,
                };
                let timeout = Duration::from_millis(step.timeout_ms.filter(|n| *n > 0).unwrap_or(15_000));
                let value = d.eval_page(h, code, scope.as_deref(), timeout)?;
                if let Some(expect) = &step.expect {
                    let met = if let Some((r, hash)) = before {
                        Self::wait_pixel_changed(d, h, r, hash, Duration::from_millis(wait))?
                    } else {
                        self.check_until(id, info, d, expect, wait)?
                    };
                    if !met { return Err(format!("{AFTER_PERFORM_PREFIX}expect not met within {wait}ms")); }
                }
                let value: String = value.chars().take(4_000).collect();
                return Ok(StepResult {
                    note: Some(format!("eval: {value}")),
                    captured: Some((key.clone().unwrap_or_else(|| "last_read".into()), value)),
                    ..StepResult::default()
                });
            }
            Action::Read { label, at } => {
                if let Some(e) = &step.expect {
                    let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                    match e {
                        Expect::PixelChanged(region) => {
                            let base = d.region_hash(h, *region)?;
                            if !app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))? {
                                return Err(format!("pixels did not change within {t}ms"));
                            }
                        }
                        other => {
                            let c = self.resolve_cond(id, other, d, h)?;
                            if !app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                                return Err(format!("expect not met within {t}ms"));
                            }
                        }
                    }
                }
                let ptr = match at {
                    Some(p) => Some(self.resolve_point_with_fallback(id, p, ctx)?),
                    None => ctx.last_scroll_ptr.clone(),
                };
                let raw = match ptr.as_ref() {
                    Some(p) => d.text_at(h, p)?,
                    None => d.text(h)?,
                };
                let body = compact_read_text(&raw, READ_STEP_MAX);
                let shown = match ctx.last_read_body.as_deref() {
                    Some(prev) => dedup_consecutive_read(prev, &body),
                    None => body.clone(),
                };
                ctx.last_read_body = Some(body);
                let tag = label.as_deref().unwrap_or(info.title.as_str());
                let var = label.clone().unwrap_or_else(|| "last_read".into());
                return Ok(StepResult { note: Some(format!("read [{tag}]\n{shown}")), captured: Some((var, shown)), ..StepResult::default() });
            }
            Action::Clipboard { text: None, .. } => {
                let val = if is_browser {
                    d.selection_text(h)?
                } else {
                    d.clipboard_get()?
                };
                let clipped = model::clip_lines(&val, READ_STEP_MAX);
                return Ok(StepResult { note: Some(format!("clipboard: {clipped}")), captured: Some(("clipboard".into(), val)), ..StepResult::default() });
            }
            Action::Clipboard { text: Some(t), paste } => {
                if is_browser {
                    if *paste {
                        DAction::Type { into: None, text: t.clone(), keystrokes: false, clear: false }
                    } else {
                        return Err("browser tabs insert text directly with op=\"type\" (or clipboard with key=\"paste\") without touching your desktop clipboard".into());
                    }
                } else {
                    d.clipboard_set(t)?;
                    if *paste {
                        DAction::Key { chord: Chord::parse("Ctrl+v")? }
                    } else {
                        return Ok(StepResult { note: Some(format!("clipboard set ({} chars)", t.chars().count())), ..StepResult::default() });
                    }
                }
            }
            Action::Click { at, button, count, mods, warp } => {
                DAction::Click { at: self.resolve_point(id, at)?, button: *button, count: *count, mods: *mods, warp: *warp }
            }
            Action::Hover { at, warp } => DAction::Hover { at: self.resolve_point(id, at)?, warp: *warp },
            Action::Drag { from, to, button, mods, duration_ms, relative, path, warp } => DAction::Drag {
                from: self.resolve_point(id, from)?,
                to: self.resolve_point(id, to)?,
                button: *button,
                mods: *mods,
                duration_ms: *duration_ms,
                human: false,
                relative: *relative,
                path: path.clone(),
                warp: *warp,
            },
            Action::MouseDown { at, button, mods, warp } => {
                DAction::MouseDown { at: self.resolve_point(id, at)?, button: *button, mods: *mods, warp: *warp }
            }
            Action::MouseUp { at, button, mods, warp } => {
                DAction::MouseUp { at: self.resolve_point(id, at)?, button: *button, mods: *mods, warp: *warp }
            }
            Action::Type { into, text, mode: TypeMode::PasteFile | TypeMode::DropFile, .. } => {
                if !is_browser && info.kind != Kind::Session(Isolate::Child) {
                    return Err("paste_file/drop_file on desktop apps needs real input; use target isolate (child session)".into());
                }
                let files = crate::web::parse_upload_paths(text)?;
                let into_key = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                DAction::InjectFile {
                    into: into_key,
                    files,
                    drop: matches!(&step.action, Action::Type { mode: TypeMode::DropFile, .. }),
                }
            }
            Action::Type { into, text, mode: TypeMode::GenPassword | TypeMode::SavedPassword, .. } => {
                if !is_browser {
                    return Err("gen_password/saved_password works on browser tabs only".into());
                }
                let host = d.page_host(h).unwrap_or_default();
                if host.trim().is_empty() {
                    return Err("gen_password/saved_password requires a page with a host".into());
                }
                if self.require_auth_grant(elicit, &host, AuthScope::Password, Some((locks.op_lock, &mut locks.lock_guard)))? {
                    self.reverify_after_elicit(session, id, d, h, &host)?;
                }
                pw_granted_host = Some(host.trim().to_ascii_lowercase());
                let into_key = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                let pw = if matches!(&step.action, Action::Type { mode: TypeMode::GenPassword, .. }) {
                    let login = (!text.trim().is_empty()).then_some(text.as_str());
                    let url = (!info.app.trim().is_empty()).then_some(info.app.as_str());
                    let (pw, path) = crate::passwords::generate_and_save(&self.data_dir, &host, url, login)?;
                    step_note = Some(format!("password generated and saved to {} for {host}", path.display()));
                    pw
                } else {
                    let pw = crate::passwords::load_saved(&self.data_dir, &host)?;
                    step_note = Some(format!("saved password filled for {host}"));
                    pw
                };
                DAction::Type { into: into_key, text: pw, keystrokes: false, clear: false }
            }
            Action::Type { into, text, mode, clear, submit } => {
                // If this app was previously learned to drop direct typing (e.g. non-layout chars in
                // GHOST/SDL), use isolated clipboard paste directly and restore the prior clipboard.
                if into.is_none()
                    && info.kind == Kind::Session(Isolate::Child)
                    && self.profiles.text_transport(&info.app) == crate::profile::TextTransport::Paste
                    && !text.is_empty()
                {
                    if *clear {
                        if let Ok(ca) = Chord::parse("Ctrl+a") {
                            let _ = d.perform(h, &DAction::Key { chord: ca });
                        }
                        if let Ok(bs) = Chord::parse("Backspace") {
                            let _ = d.perform(h, &DAction::Key { chord: bs });
                        }
                    }
                    let saved = d.clipboard_get().ok();
                    d.clipboard_set(text)?;
                    let paste = DAction::Key { chord: Chord::parse("Ctrl+v")? };
                    d.perform(h, &paste)?;
                    if let Some(sub) = submit {
                        let _ = d.perform(h, &DAction::Key { chord: sub.clone() });
                    }
                    app_wait(|| std::thread::sleep(Duration::from_millis(50)));
                    if let Some(old) = saved {
                        let _ = d.clipboard_set(&old);
                    }
                    return Ok(StepResult { note: Some("typed via learned clipboard paste".into()), ..StepResult::default() });
                }
                DAction::Type {
                    into: into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?,
                    text: text.clone(),
                    keystrokes: matches!(mode, TypeMode::Keys),
                    clear: *clear && !is_browser,
                }
            }
            Action::Key { chords } => DAction::Key {
                chord: chords.first().cloned().ok_or("key op has no chords")?,
            },
            Action::KeyDown { chord } => DAction::KeyDown { chord: chord.clone() },
            Action::KeyUp { chord } => DAction::KeyUp { chord: chord.clone() },
            Action::ScrollTo { at } => {
                let key = self.resolve_ref(id, at)?;
                ctx.last_scroll_ptr = Some(Pointer::Key(key.clone()));
                DAction::ScrollTo { key }
            }
            Action::Wheel { at, dx, dy, mods } => {
                let resolved_at = at.as_ref().map(|p| self.resolve_point_with_fallback(id, p, ctx)).transpose()?;
                if let Some(p) = &resolved_at {
                    ctx.last_scroll_ptr = Some(p.clone());
                }
                DAction::Wheel { at: resolved_at, dx: *dx, dy: *dy, mods: *mods }
            }
            Action::Select { at, option } => match self.option_choice(id, at, option) {
                // A click would turn a checked box off.
                Some(el) if el.role == model::Role::Check && el.flags.has(model::Flags::CHECKED) => {
                    return Ok(StepResult { note: Some(format!("check \"{}\" already checked", model::clip(&el.name, 60))), ..StepResult::default() });
                }
                Some(el) => {
                    step_note = Some(format!("selected {} \"{}\"", el.role.code(), model::clip(&el.name, 60)));
                    DAction::Click { at: Pointer::Key(self.resolve_ref(id, at)?), button: Button::Left, count: 1, mods: Mods::default(), warp: false }
                }
                None => DAction::Select { key: self.resolve_ref(id, at)?, option: option.clone() },
            },
            Action::Navigate { url } => {
                let url = self.authorize_url(info.kind, url, session, elicit, Some((locks.op_lock, &mut locks.lock_guard)))?;
                if url.starts_with("file:") {
                    self.lease(session, id)?;
                }
                DAction::Navigate { url }
            }
        };
        // On the user's visible desktop, refuse actions that pop a native menu or risk focus while
        // a game or full-screen app is in front (unless vfocus handles input virtually).
        if info.kind == Kind::Window
            && !d.has_vfocus(h)
            && action_risks_focus(&action)
            && let Some(why) = (self.foreground_blocker)(&self.cfg.games)
        {
            return Err(format!("refused focus-risking action on your desktop while {why}; use an isolated target or vfocus instead"));
        }
        // Single-roundtrip classification for file uploads and password inputs (including `into: None`
        // activeElement), plus CAPTCHA confirmation.
        let mut captcha_action = false;
        if is_browser {
            let host = d.page_scope(h).unwrap_or_default();
            let place = super::auth::grant_place(info.kind, &host, h);
            let host_norm = host.trim().to_ascii_lowercase();
            if let Some(ref approved) = pw_granted_host
                && *approved != host_norm
            {
                return Err(format!(
                    "aborted: page host changed before password entry (approved '{approved}', now '{host}')"
                ));
            }
            let mut upload_files: Option<Vec<String>> = None;
            let mut is_pw = false;
            match &action {
                DAction::InjectFile { files, .. } => upload_files = Some(files.clone()),
                DAction::Type { into, text, .. } => {
                    if into.is_none() && d.has_file_chooser(h) {
                        upload_files = Some(crate::web::parse_upload_paths(text)?);
                    } else if into.is_some() || recording || !self.password_already_allowed(elicit, &place) {
                        match d.input_kind(h, into.as_deref()) {
                            InputKind::File => upload_files = Some(crate::web::parse_upload_paths(text)?),
                            InputKind::Password => is_pw = true,
                            InputKind::Normal => {}
                        }
                    }
                }
                DAction::Key { .. } | DAction::KeyDown { .. }
                    if (recording || !self.password_already_allowed(elicit, &place)) && d.input_kind(h, None) == InputKind::Password =>
                {
                    is_pw = true;
                }
                _ => {}
            }
            if is_pw
                && !super::auth::is_local_host(&host)
                && !matches!(&step.action, Action::Type { mode: TypeMode::GenPassword | TypeMode::SavedPassword, .. })
            {
                sensitive_input = true;
            }
            if let Some(files) = upload_files {
                let host_label = if host.trim().is_empty() || crate::net::is_app_scope(&host) { info.app.clone() } else { host.clone() };
                // Pages of different apps may have the same address.
                let host_key = if host_label == host { host_label.trim().to_ascii_lowercase() } else { format!("{place} {host_label}").to_ascii_lowercase() };
                if !self.upload_files_allowed(&files) {
                    let dir_hint = std::path::Path::new(&files[0])
                        .parent()
                        .map(|p| format!(" (or allow this directory via: cua-mcp upload allow \"{}\")", p.display()))
                        .unwrap_or_default();
                    let Some(sess) = elicit else {
                        return Err(format!("file upload blocked: no active session to confirm upload to {host_label}{dir_hint}"));
                    };
                    let dirs: Vec<String> = files
                        .iter()
                        .map(|f| {
                            std::path::Path::new(f)
                                .parent()
                                .map(|p| p.to_string_lossy().to_ascii_lowercase())
                                .unwrap_or_default()
                        })
                        .collect();
                    let now = Instant::now();
                    let all_granted = {
                        let mut g = lock_or_recover(&self.upload_grants);
                        g.retain(|_, exp| *exp > now);
                        !dirs.is_empty() && dirs.iter().all(|dir| g.get(&(sess.id, host_key.clone(), dir.clone())).is_some_and(|exp| *exp > now))
                    };
                    if !all_granted {
                        let msg = format!("Allow uploading {} to {host_label}?", files.join(", "));
                        match elicit_unlocked(sess, &msg, Duration::from_secs(120), Some((locks.op_lock, &mut locks.lock_guard))) {
                            Ok(true) => {
                                let ttl = self.cfg.auth_grant_secs;
                                if ttl > 0 {
                                    let exp = Instant::now() + Duration::from_secs(ttl);
                                    let mut g = lock_or_recover(&self.upload_grants);
                                    for dir in dirs {
                                        g.insert((sess.id, host_key.clone(), dir), exp);
                                    }
                                }
                                self.reverify_after_elicit(session, id, d, h, &host)?;
                            }
                            Ok(false) => return Err(format!("the user declined uploading to {host_label}{dir_hint}")),
                            Err(e) => return Err(format!("file upload blocked: {e}{dir_hint}")),
                        }
                    }
                }
            }
            if is_pw && pw_granted_host.as_deref() != Some(host_norm.as_str()) {
                if self.require_auth_grant(elicit, &place, AuthScope::Password, Some((locks.op_lock, &mut locks.lock_guard)))? {
                    self.reverify_after_elicit(session, id, d, h, &host)?;
                }
                pw_granted_host = Some(host_norm);
            }
            let captcha_at = match &action {
                DAction::Click { at, .. } | DAction::MouseDown { at, .. } | DAction::Drag { from: at, .. } => Some(at),
                _ => None,
            };
            if let Some(at) = captcha_at
                && d.is_captcha_target(h, at)
            {
                if self.require_auth_grant(elicit, &host, AuthScope::Captcha, Some((locks.op_lock, &mut locks.lock_guard)))? {
                    self.reverify_after_elicit(session, id, d, h, &host)?;
                }
                captcha_action = true;
                if let DAction::Drag { human, .. } = &mut action {
                    *human = true;
                }
            }
        }
        // Resolve `changed` or `pixel_changed` before acting so the baseline is the pre-action UI.
        let mut pixel_wait: Option<(Option<crate::vision::Region>, u64)> = None;
        let cond = match &step.expect {
            Some(Expect::PixelChanged(region)) => {
                pixel_wait = Some((*region, d.region_hash(h, *region)?));
                None
            }
            Some(e) => Some(self.resolve_cond(id, e, d, h)?),
            None => None,
        };
        if crate::hud::enabled()
            && let Some(m) = d.mark(h, &action) {
                crate::hud::show(m);
            }
        // Without an expect, a step settles after acting unless the next one needs no settle.
        let settle = step_settle(step, skip_settle);
        let mut delivery: Option<String> = None;
        match &step.action {
            Action::Key { chords } => {
                for (idx, chord) in chords.iter().enumerate() {
                    if idx > 0 && is_browser {
                        let cur_host = d.page_scope(h).unwrap_or_default();
                        let cur_norm = cur_host.trim().to_ascii_lowercase();
                        let place = super::auth::grant_place(info.kind, &cur_host, h);
                        let already_allowed = self.password_already_allowed(elicit, &place)
                            || pw_granted_host.as_deref() == Some(cur_norm.as_str());
                        if (recording || !already_allowed) && d.input_kind(h, None) == InputKind::Password {
                            sensitive_input = true;
                            if !already_allowed {
                                let elicited = self
                                    .require_auth_grant(elicit, &place, AuthScope::Password, Some((locks.op_lock, &mut locks.lock_guard)))
                                    .map_err(|e| format!("{AFTER_PERFORM_PREFIX}{e}"))?;
                                if elicited {
                                    self.reverify_after_elicit(session, id, d, h, &cur_host)
                                        .map_err(|e| format!("{AFTER_PERFORM_PREFIX}{e}"))?;
                                }
                                pw_granted_host = Some(cur_norm);
                            }
                        }
                    }
                    d.perform(h, &DAction::Key { chord: chord.clone() })
                        .map_err(|e| if idx > 0 { format!("{AFTER_PERFORM_PREFIX}{e}") } else { e })?;
                    merge_note(&mut delivery, d.take_action_note(h));
                }
            }
            Action::Type {
                clear,
                submit,
                mode: TypeMode::Insert | TypeMode::Keys | TypeMode::GenPassword | TypeMode::SavedPassword,
                ..
            } => {
                // Child desktop targets handle `clear` atomically inside `DAction::Type` (so Win32
                // `Edit` controls in #32770 dialogs use EM_SETSEL+EM_REPLACESEL without double-click).
                let driver_handles_clear = info.kind == Kind::Session(Isolate::Child)
                    && matches!(action, DAction::Type { clear: true, .. });
                if *clear && !driver_handles_clear {
                    if let DAction::Type { into: Some(k), .. } = &action {
                        let _ = d.perform(h, &DAction::Click { at: Pointer::Key(k.clone()), button: Button::Left, count: 1, mods: Mods::default(), warp: false });
                    }
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Ctrl+a")? });
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Backspace")? });
                }
                d.perform(h, &action)?;
                merge_note(&mut delivery, d.take_action_note(h));
                if let Some(chord) = submit {
                    d.perform(h, &DAction::Key { chord: chord.clone() })
                        .map_err(|e| format!("{AFTER_PERFORM_PREFIX}{e}"))?;
                    merge_note(&mut delivery, d.take_action_note(h));
                }
            }
            // One action and nothing to wait for: an agent performs and settles in one round trip.
            _ if cond.is_none() && pixel_wait.is_none() => {
                let _nav_permit = match &action {
                    DAction::Navigate { url } => Some(self.net_guard.acquire(url, info.kind == Kind::User, false)?),
                    _ => None,
                };
                d.perform_and_settle(h, &action, settle)?;
                drop(_nav_permit);
                if matches!(&step.action, Action::Hover { .. })
                    && let Some(ms) = step.timeout_ms
                    && ms > 0
                {
                    app_wait(|| std::thread::sleep(Duration::from_millis(ms.min(3_000))));
                }
                merge_note(&mut delivery, d.take_action_note(h));
                track_held_input(&action, held_keys, ctx);
                return Ok(StepResult { note: step_note, delivery, captured: None, captcha_action, sensitive_input });
            }
            _ => {
                let _nav_permit = match &action {
                    DAction::Navigate { url } => Some(self.net_guard.acquire(url, info.kind == Kind::User, false)?),
                    _ => None,
                };
                d.perform(h, &action)?;
                drop(_nav_permit);
                merge_note(&mut delivery, d.take_action_note(h));
                track_held_input(&action, held_keys, ctx);
            }
        }
        if let Some((region, base)) = pixel_wait {
            let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
            let met = app_wait(|| Self::wait_pixel_changed(d, h, region, base, Duration::from_millis(t)))
                .map_err(|e| format!("{AFTER_PERFORM_PREFIX}{e}"))?;
            if !met {
                return Err(format!("{AFTER_PERFORM_PREFIX}pixels did not change within {t}ms"));
            }
            return Ok(StepResult { note: step_note, delivery, captured: None, captcha_action, sensitive_input });
        }
        match cond {
            Some(c) => {
                let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                let met = app_wait(|| d.wait(h, &c, Duration::from_millis(t)))
                    .map_err(|e| format!("{AFTER_PERFORM_PREFIX}{e}"))?;
                if !met {
                    return Err(format!("{AFTER_PERFORM_PREFIX}expect not met within {t}ms"));
                }
            }
            None => {
                if let Some(t) = settle {
                    app_wait(|| d.settle(h, t));
                }
            }
        }
        Ok(StepResult { note: step_note, delivery, captured: None, captcha_action, sensitive_input })
    }

    fn resolve_point_with_fallback(&self, id: &str, p: &Point, ctx: &BatchCtx) -> Result<Pointer, String> {
        if let Point::Element(eid) = p {
            if let Some(&(x, y)) = ctx.stale_fallbacks.get(eid) {
                return Ok(Pointer::Pixel(x, y));
            }
            if let Ok(key) = self.key_of(id, *eid) {
                return Ok(Pointer::Key(key));
            }
            if let Some(&(x, y)) = ctx.initial_coords.get(eid) {
                return Ok(Pointer::Pixel(x, y));
            }
        }
        self.resolve_point(id, p)
    }
}

#[derive(Default)]
struct BatchCtx {
    /// Element centers recorded from the initial snapshot for mid-batch scroll/read fallback.
    initial_coords: HashMap<u32, (f64, f64)>,
    /// Element centers from an older `rev` when a wheel/read target disappeared on the same URL.
    stale_fallbacks: HashMap<u32, (f64, f64)>,
    /// Last scroll pointer in this batch; unanchored `op: "read"` inherits it automatically.
    last_scroll_ptr: Option<Pointer>,
    /// Pre-dedup compacted text of the previous `op: "read"` in this batch.
    last_read_body: Option<String>,
    /// Desktop target has a pixel-only UIA tree (0 interactive controls, 0 WinEvents).
    pixel_first: bool,
    /// A `mouse_down` step currently held down in this batch (auto-released on batch error).
    held_mouse: Option<(Pointer, Button, Mods, bool)>,
}

impl BatchCtx {
    fn from_snapshot(snap: &Snapshot) -> Self {
        let initial_coords = snap.elements.iter().map(|e| (e.id, e.rect.center())).collect();
        Self { initial_coords, ..Self::default() }
    }
}

fn sleep_cancellable(dur: Duration) -> Result<(), String> {
    let deadline = Instant::now() + dur;
    loop {
        if crate::workers::is_cancelled() {
            return Err("request cancelled".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline - now));
    }
}

fn track_held_input(action: &DAction, held_keys: &mut Vec<Chord>, ctx: &mut BatchCtx) {
    match action {
        DAction::KeyDown { chord } if !held_keys.iter().any(|k| k.key.eq_ignore_ascii_case(&chord.key)) => {
            held_keys.push(chord.clone());
        }
        DAction::KeyUp { chord } => {
            held_keys.retain(|k| !k.key.eq_ignore_ascii_case(&chord.key));
        }
        DAction::MouseDown { at, button, mods, warp } => {
            ctx.held_mouse = Some((at.clone(), *button, *mods, *warp));
        }
        DAction::MouseUp { .. } => ctx.held_mouse = None,
        _ => {}
    }
}

#[derive(Clone, Debug)]
enum ResolvedName {
    Id(u32),
    Pixel(f64, f64, String),
}

fn merge_note(dst: &mut Option<String>, extra: Option<String>) {
    let Some(e) = extra.filter(|s| !s.is_empty()) else {
        return;
    };
    match dst {
        Some(prev) if !prev.is_empty() => {
            prev.push_str("; ");
            prev.push_str(&e);
        }
        _ => *dst = Some(e),
    }
}

#[derive(Default)]
struct StepResult {
    note: Option<String>,
    delivery: Option<String>,
    captured: Option<(String, String)>,
    captcha_action: bool,
    sensitive_input: bool,
}

pub struct RunOutcome {
    pub text: String,
    pub failed: Option<String>,
    pub done: usize,
    pub rev: u64,
    pub captured: Vec<(String, String)>,
    pub images: Vec<(String, String)>,
}

/// Actions on the user's visible desktop that can show a popup menu, warp the cursor, or steal focus from a game.
fn action_risks_focus(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Click { button: Button::Right, .. }
            | DAction::Click { warp: true, .. }
            | DAction::Hover { .. }
            | DAction::Drag { .. }
            | DAction::MouseDown { .. }
            | DAction::MouseUp { .. }
    )
}

fn stale_msg(id: &str, rev: u64, now_rev: u64, eid: u32, d: &Delta, now: &Snapshot) -> String {
    format!(
        "element [{eid}] changed or is gone since rev {rev}; nothing was done. Current changes:\n{}",
        model::format_delta(id, rev, now_rev, d, now)
    )
}
