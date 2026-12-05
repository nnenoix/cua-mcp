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
    NEW_TEXT_MAX, Pointer, READ_STEP_MAX, SETTLE_MS, TRANSITION_MS, TargetInfo, ToolOutput, app_wait, arg_str, compact_read_text, names,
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
        && step.name_ref().is_none()
        && step.to_name_ref().is_none()
        && match &step.action {
            Action::Click { .. }
            | Action::Hover { .. }
            | Action::Drag { .. }
            | Action::MouseDown { .. }
            | Action::MouseUp { .. }
            | Action::Wheel { .. }
            | Action::ScrollTo { .. }
            | Action::Key { .. } => true,
            Action::Type { mode: TypeMode::Insert | TypeMode::Keys, clear, .. } => !clear,
            _ => false,
        }
}

/// A step needs no settle when the next one follows on causally (field to field, or after a
/// hover, scroll or key that changes nothing the next step depends on).
fn settle_skippable(step: &Step, next: Option<&Step>) -> bool {
    next.is_some_and(|nxt| {
        step.expect.is_none()
            && matches!(
                (&step.action, &nxt.action),
                (Action::Type { submit: None, .. }, Action::Type { .. })
                    | (Action::Key { .. } | Action::Hover { .. } | Action::ScrollTo { .. } | Action::Wheel { .. }, _)
            )
    })
}

/// How long a step settles after acting, unless the next one needs no settle.
fn step_settle(step: &Step, skip: bool) -> Option<Duration> {
    (!skip).then(|| Duration::from_millis(step.timeout_ms.unwrap_or(SETTLE_MS).min(SETTLE_MS * 4)))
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
        NameWait { timeout: Duration::from_millis(step.timeout_ms.unwrap_or(NAME_WAIT_MS)), poll }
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
/// control among several, else an error listing them.
pub(super) fn one_named(name: &str, v: Vec<&model::Element>) -> Result<Option<u32>, String> {
    match v.as_slice() {
        [one] => Ok(Some(one.id)),
        [] => Ok(None),
        many => {
            let semantic: Vec<&model::Element> = many.iter().copied().filter(|e| e.role != model::Role::Click).collect();
            if semantic.len() == 1 {
                return Ok(Some(semantic[0].id));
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
    err.contains("no visible element named") || err.contains("element is gone")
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

impl Engine {
    // ---------- act ----------

    #[cfg(test)]
    pub(super) fn tool_act(&self, session: u64, args: &Value) -> Result<ToolOutput, String> {
        self.tool_act_sess(session, None, args)
    }

    pub(super) fn tool_act_sess(&self, session: u64, elicit: Option<&Session>, args: &Value) -> Result<ToolOutput, String> {
        let id = arg_str(args, "target_id").ok_or("act needs target_id")?;
        let steps = steps::parse_steps(args.get("steps").unwrap_or(&Value::Null))?;
        let rev = args.get("rev").and_then(Value::as_u64);
        let out = self.run_steps(session, elicit, id, rev, &steps, true)?;
        let mut content = vec![Content::Text(out.text)];
        for (data, mime) in out.images {
            content.push(Content::Image { data, mime });
        }
        Ok(ToolOutput { content, is_error: out.failed.is_some() })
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
        let steps = crate::graph::edges_to_steps(&edges);
        let out = self.run_steps(session, elicit, id, None, &steps, false)?;
        let mut text = format!("goto '{}' ({} hops)\n{}", dest.title, steps.len(), out.text);
        // A hop whose element is no longer there would fail every later goto the same way.
        if let Some(e) = out.failed.as_deref().filter(|f| element_missing(f)).and(edges.get(out.done))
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
        let lock = self.op_lock(id);
        let mut lock_guard = Some(lock.lock().unwrap());
        self.lease(session, id)?;
        let (now_rev, now) = self.snap(id, &info, d.as_ref(), false)?;
        if let Some(r) = rev.filter(|r| *r != now_rev) {
            self.check_stale(id, r, now_rev, &now, steps)?;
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
        // spawned by this act batch land directly in `cua #<session>` (never moving user-owned tabs).
        if info.kind == Kind::User {
            d.assign_tab_group(&info.handle, &Self::session_group(session), false);
        }
        // Pages report what text appeared (a confirmation, an error) along with the element changes.
        let web = matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp);
        let text_before = if web { d.text(&info.handle).ok() } else { None };
        // Batches may start again from `batch_from` (not at the step a batch stopped at).
        let mut batch_from = 0usize;
        // A batch's failure, handed to the step it stopped at as that step's first attempt.
        let mut carried: Option<String> = None;
        let mut menus = MenuChains::plan(info.kind, recording, steps, &now);
        let mut i = 0usize;
        while let Some(step) = steps.get(i) {
            if i >= batch_from
                && let Some(b) = self.run_batched(id, &info, d.as_ref(), steps, i, recording, !held_keys.is_empty())
            {
                done += b.done;
                batch_from = i + b.done + 1;
                carried = b.failed;
                if b.done > 0 {
                    i += b.done;
                    continue;
                }
            }
            // Skip blind quiet settle only on causally-safe mid-batch transitions (form field -> form field,
            // or non-mutating hover/scroll/key); keep adaptive settle before clicks/selects after search/sort.
            let skip_settle = settle_skippable(step, steps.get(i + 1));
            let (poll, leads_on) = (menus.poll(i), menus.leads_on(i));
            let mut attempt = |cur_info: &TargetInfo, cur_d: &dyn Driver| {
                let resolved = match step.name_ref() {
                    Some(name) => self.resolve_name(id, cur_info, cur_d, name, step.select_option(), NameWait::of(step, poll)).map(|e| {
                        // The item found shows whether the click before it opened a menu (a split button may not).
                        if let Some(snap) = self.latest(id) {
                            menus.found(i, e, &snap);
                        }
                        step.with_id(e)
                    }),
                    None => Ok(step.clone()),
                }
                .and_then(|s| match s.to_name_ref() {
                    Some(name) => self.resolve_name(id, cur_info, cur_d, name, None, NameWait::of(&s, poll)).map(|e| s.with_to_id(e)),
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
                    self.run_step(elicit, id, cur_info, cur_d, &s, &lock, &mut lock_guard, skip_settle || opening.is_some()).map(|res| (res, s, locs, opening))
                })
            };
            let mut outcome = match carried.take() {
                Some(e) => Err(e),
                None => attempt(&info, d.as_ref()),
            };
            // Auto-promote a freshly launched hidden-desktop target (0 prior mutations) to child
            // session if the very first mutating action needs real keyboard/pointer/clipboard.
            if let Err(ref e) = outcome
                && Self::is_desktop_capability_refusal(e)
                && self.can_auto_promote_to_child(id, info.kind)
                && let Ok((new_info, new_drv)) = self.promote_in_place(id, Isolate::Child)
            {
                info = new_info;
                d = new_drv;
                let _ = self.snap(id, &info, d.as_ref(), false);
                notes.push(format!("auto-promoted {id} to child session for real input"));
                outcome = attempt(&info, d.as_ref());
            }
            // The page rendered the element again between finding it and acting (nothing was done):
            // a fresh look finds it again, by name, or for an id as the same role and name.
            if matches!(&outcome, Err(e) if e.contains("element is gone")) && self.snap(id, &info, d.as_ref(), false).is_ok() {
                outcome = attempt(&info, d.as_ref());
            }
            match outcome {
                Ok((res, step, locs, opening)) => {
                    done += 1;
                    menus.ran(i, opening);
                    match &step.action {
                        Action::KeyDown { chord } if !held_keys.iter().any(|k| k.key.eq_ignore_ascii_case(&chord.key)) => {
                            held_keys.push(chord.clone());
                        }
                        Action::KeyUp { chord } => {
                            held_keys.retain(|k| !k.key.eq_ignore_ascii_case(&chord.key));
                        }
                        _ => {}
                    }
                    if !matches!(step.action, Action::WaitFor { .. } | Action::Assert { .. } | Action::Read { .. }) {
                        self.reg.lock().unwrap().mutated.insert(id.to_string());
                    }
                    if res.captcha_action {
                        had_captcha_action = true;
                    }
                    if let Some(c) = res.captured {
                        captured.push(c);
                    }
                    if let Some(n) = res.note {
                        notes.push(format!("step {}: {n}", i + 1));
                    }
                    if recording {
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
        // Release any keys left held by `key_down` so neither error nor batch exit leaves sticky keys.
        for chord in held_keys.iter().rev() {
            let _ = d.perform(&info.handle, &DAction::KeyUp { chord: chord.clone() });
        }
        // An expect can be met while the page is still loading; let it finish before the final look.
        if failed.is_none() && steps.last().is_some_and(|s| s.expect.is_some() || matches!(s.action, Action::WaitFor { .. })) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        }
        if failed.is_none() {
            if web && had_captcha_action {
                app_wait(|| d.settle_captcha(&info.handle, Duration::from_millis(3500)));
            }
            self.await_transition(id, &info, d.as_ref(), &now);
            if web && d.has_file_chooser(&info.handle) {
                notes.push("note: file chooser opened (intercepted, no OS dialog) — send op=\"type\" without id/name with the absolute local file path to upload".into());
            }
        }
        let (rev2, snap2) = self.snap(id, &info, d.as_ref(), false)?;
        if failed.is_none() && steps.len() == 1 {
            let step = &steps[0];
            let elem_name = step
                .all_ids()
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
        let has_reads = steps.iter().any(|s| matches!(s.action, Action::Read { .. }));
        if has_reads && failed.is_none() {
            self.baselines.lock().unwrap().insert((session, id.to_string()), rev2);
            let _ = writeln!(
                text,
                "{id} rev {rev2} \"{}\" {} ({} elements)",
                model::clip(&snap2.title, 80).replace('"', "'"),
                model::clip(&snap2.location, 100),
                snap2.elements.len()
            );
        } else {
            text.push_str(&self.render_for(session, id, rev2, &snap2, false));
            if let (Some(b), Ok(a)) = (text_before, if web { d.text(&info.handle) } else { Err(String::new()) })
                && let Some(t) = new_text(&b, &a, &snap2)
            {
                let _ = writeln!(text, "new text: {t}");
            }
        }
        let errs = self.take_errors_for(session, id, d.as_ref(), &info.handle);
        if !errs.is_empty() {
            let _ = writeln!(text, "errors: {}", errs.join(" | "));
        }
        let dls = self.take_downloads_for(session, info.kind, d.as_ref());
        if !dls.is_empty() {
            let _ = writeln!(text, "downloads: {}", dls.join(" | "));
        }
        if web {
            if let Some((summary, b64, mime)) = self.captcha_crop(&info, d.as_ref(), &snap2) {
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
    fn run_batched(&self, id: &str, info: &TargetInfo, d: &dyn Driver, steps: &[Step], i: usize, recording: bool, keys_held: bool) -> Option<Batched> {
        let mut items = Vec::new();
        // How many items are queued once each step's actions are in.
        let mut ends = Vec::new();
        for (j, step) in steps.iter().enumerate().skip(i) {
            if !batchable(info.kind, step, recording) {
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
        if done > 0 {
            self.reg.lock().unwrap().mutated.insert(id.to_string());
        }
        let failed = out.failed.or_else(|| (out.done < items.len()).then(|| format!("the agent stopped after {} of {} actions", out.done, items.len())));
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
            Action::Click { at, button, count, mods } => {
                vec![DAction::Click { at: self.resolve_point(id, at)?, button: *button, count: *count, mods: *mods }]
            }
            Action::Hover { at } => vec![DAction::Hover { at: self.resolve_point(id, at)? }],
            Action::Drag { from, to, button, mods, duration_ms } => vec![DAction::Drag {
                from: self.resolve_point(id, from)?,
                to: self.resolve_point(id, to)?,
                button: *button,
                mods: *mods,
                duration_ms: *duration_ms,
            }],
            Action::MouseDown { at, button, mods } => vec![DAction::MouseDown { at: self.resolve_point(id, at)?, button: *button, mods: *mods }],
            Action::MouseUp { at, button, mods } => vec![DAction::MouseUp { at: self.resolve_point(id, at)?, button: *button, mods: *mods }],
            Action::Wheel { at, dx, dy, mods } => vec![DAction::Wheel {
                at: at.as_ref().map(|p| self.resolve_point(id, p)).transpose()?,
                dx: *dx,
                dy: *dy,
                mods: *mods,
            }],
            Action::ScrollTo { at } => vec![DAction::ScrollTo { key: self.resolve_ref(id, at)? }],
            Action::Type { into, text, mode, submit, .. } => {
                let into = into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?;
                let typed = DAction::Type { into, text: text.clone(), keystrokes: matches!(mode, TypeMode::Keys) };
                std::iter::once(typed).chain(submit.iter().map(|c| DAction::Key { chord: c.clone() })).collect()
            }
            Action::Key { chords } if !chords.is_empty() => chords.iter().map(|c| DAction::Key { chord: c.clone() }).collect(),
            _ => return Err(format!("{} does not run in a batch", step.op.name())),
        };
        let last = actions.len() - 1;
        let settle_ms = settle.map(|t| t.as_millis() as u64);
        Ok(actions.into_iter().enumerate().map(|(k, action)| BatchItem { action, settle_ms: settle_ms.filter(|_| k == last) }).collect())
    }

    /// After a click that emptied the page, wait (bounded) for the next view instead of returning
    /// the "Loading…" state.
    fn await_transition(&self, id: &str, info: &TargetInfo, d: &dyn Driver, before: &Snapshot) {
        let Ok((_, after)) = self.snap(id, info, d, false) else { return };
        if !looks_like_transition(before, &after) {
            return;
        }
        let Ok(fp) = d.fingerprint(&info.handle) else { return };
        if app_wait(|| d.wait(&info.handle, &DCond::Changed(fp), Duration::from_millis(TRANSITION_MS))).unwrap_or(false) {
            app_wait(|| d.settle(&info.handle, Duration::from_millis(SETTLE_MS)));
        }
    }

    fn check_stale(&self, id: &str, rev: u64, now_rev: u64, now: &Snapshot, steps: &[Step]) -> Result<(), String> {
        let old = self
            .view_get(id, rev)
            .ok_or_else(|| format!("rev {rev} of {id} is too old; observe again"))?;
        let same_url = old.location == now.location;
        for s in steps {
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
                    crate::log!("stale-reject {id} [{eid}] rev {rev}->{now_rev} same_url={same_url}");
                    let d = model::diff(&old, now);
                    return Err(stale_msg(id, rev, now_rev, eid, &d, now));
                }
            }
            if s.uses_pixels() && !old.layout_same(now) {
                return Err(format!("layout of {id} changed since rev {rev}; take vision or observe again before clicking pixels"));
            }
        }
        Ok(())
    }

    /// Find the one element whose name (or value) matches, on a fresh snapshot; an element not
    /// there yet (the app is still rendering) is looked for again until `wait` runs out. For a
    /// `select` whose group is no element (a fieldset of radios), `option` finds the one choice
    /// labelled like it.
    fn resolve_name(&self, id: &str, info: &TargetInfo, d: &dyn Driver, name: &str, option: Option<&str>, wait: NameWait) -> Result<u32, String> {
        let start = Instant::now();
        let (deadline, choice_from) = (start + wait.timeout, start + wait.timeout.min(CHOICE_GRACE));
        loop {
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

    fn wait_pixel_changed(d: &dyn Driver, handle: &str, region: Option<crate::vision::Region>, base: u64, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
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

    #[allow(clippy::too_many_arguments)]
    fn run_step<'a>(
        &self,
        elicit: Option<&Session>,
        id: &str,
        info: &TargetInfo,
        d: &dyn Driver,
        step: &Step,
        op_lock: &'a Mutex<()>,
        lock_guard: &mut Option<std::sync::MutexGuard<'a, ()>>,
        skip_settle: bool,
    ) -> Result<StepResult, String> {
        let h = info.handle.as_str();
        let mut step_note: Option<String> = None;
        let action = match &step.action {
            Action::WaitFor { cond: Expect::PixelChanged(region) } => {
                let base = d.region_hash(h, *region)?;
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                return if app_wait(|| Self::wait_pixel_changed(d, h, *region, base, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err(format!("pixels did not change within {t}ms"))
                };
            }
            Action::WaitFor { cond } => {
                let c = self.resolve_cond(id, cond, d, h)?;
                let t = step.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                return if app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    Ok(StepResult::default())
                } else {
                    Err(format!("not met within {t}ms"))
                };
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
            Action::Read { label } => {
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
                let raw = d.text(h)?;
                let body = compact_read_text(&raw, READ_STEP_MAX);
                let tag = label.as_deref().unwrap_or(info.title.as_str());
                let var = label.clone().unwrap_or_else(|| "last_read".into());
                return Ok(StepResult { note: Some(format!("read [{tag}]\n{body}")), captured: Some((var, body)), ..StepResult::default() });
            }
            Action::Clipboard { text: None, .. } => {
                let val = if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    d.selection_text(h)?
                } else {
                    d.clipboard_get()?
                };
                let clipped = model::clip(&val, READ_STEP_MAX);
                return Ok(StepResult { note: Some(format!("clipboard: {clipped}")), captured: Some(("clipboard".into(), val)), ..StepResult::default() });
            }
            Action::Clipboard { text: Some(t), paste } => {
                if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    if *paste {
                        DAction::Type { into: None, text: t.clone(), keystrokes: false }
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
            Action::Click { at, button, count, mods } => {
                DAction::Click { at: self.resolve_point(id, at)?, button: *button, count: *count, mods: *mods }
            }
            Action::Hover { at } => DAction::Hover { at: self.resolve_point(id, at)? },
            Action::Drag { from, to, button, mods, duration_ms } => DAction::Drag {
                from: self.resolve_point(id, from)?,
                to: self.resolve_point(id, to)?,
                button: *button,
                mods: *mods,
                duration_ms: *duration_ms,
            },
            Action::MouseDown { at, button, mods } => {
                DAction::MouseDown { at: self.resolve_point(id, at)?, button: *button, mods: *mods }
            }
            Action::MouseUp { at, button, mods } => {
                DAction::MouseUp { at: self.resolve_point(id, at)?, button: *button, mods: *mods }
            }
            Action::Type { into, text, mode: TypeMode::PasteFile | TypeMode::DropFile, .. } => {
                if !matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    return Err("paste_file/drop_file works on browser tabs only".into());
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
                if !matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
                    return Err("gen_password/saved_password works on browser tabs only".into());
                }
                let host = d.page_host(h).unwrap_or_default();
                if host.trim().is_empty() {
                    return Err("gen_password/saved_password requires a page with a host".into());
                }
                self.require_auth_grant(elicit, &host, AuthScope::Password, Some((op_lock, lock_guard)))?;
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
                DAction::Type { into: into_key, text: pw, keystrokes: false }
            }
            Action::Type { into, text, mode, .. } => DAction::Type {
                into: into.as_ref().map(|r| self.resolve_ref(id, r)).transpose()?,
                text: text.clone(),
                keystrokes: matches!(mode, TypeMode::Keys),
            },
            Action::Key { chords } => DAction::Key {
                chord: chords.first().cloned().ok_or("key op has no chords")?,
            },
            Action::KeyDown { chord } => DAction::KeyDown { chord: chord.clone() },
            Action::KeyUp { chord } => DAction::KeyUp { chord: chord.clone() },
            Action::ScrollTo { at } => DAction::ScrollTo { key: self.resolve_ref(id, at)? },
            Action::Wheel { at, dx, dy, mods } => DAction::Wheel {
                at: at.as_ref().map(|p| self.resolve_point(id, p)).transpose()?,
                dx: *dx,
                dy: *dy,
                mods: *mods,
            },
            Action::Select { at, option } => match self.option_choice(id, at, option) {
                // A click would turn a checked box off.
                Some(el) if el.role == model::Role::Check && el.flags.has(model::Flags::CHECKED) => {
                    return Ok(StepResult { note: Some(format!("check \"{}\" already checked", model::clip(&el.name, 60))), ..StepResult::default() });
                }
                Some(el) => {
                    step_note = Some(format!("selected {} \"{}\"", el.role.code(), model::clip(&el.name, 60)));
                    DAction::Click { at: Pointer::Key(self.resolve_ref(id, at)?), button: Button::Left, count: 1, mods: Mods::default() }
                }
                None => DAction::Select { key: self.resolve_ref(id, at)?, option: option.clone() },
            },
            Action::Navigate { url } => DAction::Navigate { url: url.clone() },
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
        if matches!(info.kind, Kind::Tab | Kind::User | Kind::AppCdp) {
            let host = d.page_host(h).unwrap_or_default();
            let mut upload_files: Option<Vec<String>> = None;
            let mut is_pw = false;
            match &action {
                DAction::InjectFile { files, .. } => upload_files = Some(files.clone()),
                DAction::Type { into, text, .. } => {
                    if d.has_file_chooser(h) {
                        upload_files = Some(crate::web::parse_upload_paths(text)?);
                    } else if into.is_some() || !self.password_already_allowed(elicit, &host) {
                        match d.input_kind(h, into.as_deref()) {
                            InputKind::File => upload_files = Some(crate::web::parse_upload_paths(text)?),
                            InputKind::Password => is_pw = true,
                            InputKind::Normal => {}
                        }
                    }
                }
                DAction::Key { .. } | DAction::KeyDown { .. }
                    if !self.password_already_allowed(elicit, &host) && d.input_kind(h, None) == InputKind::Password =>
                {
                    is_pw = true;
                }
                _ => {}
            }
            if let Some(files) = upload_files {
                let host_label = if host.trim().is_empty() { info.app.clone() } else { host.clone() };
                let host_key = host_label.trim().to_ascii_lowercase();
                let Some(sess) = elicit else {
                    return Err(format!("file upload blocked: no active session to confirm upload to {host_label}"));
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
                    let mut g = self.upload_grants.lock().unwrap();
                    g.retain(|_, exp| *exp > now);
                    !dirs.is_empty() && dirs.iter().all(|dir| g.get(&(sess.id, host_key.clone(), dir.clone())).is_some_and(|exp| *exp > now))
                };
                if !all_granted {
                    let msg = format!("Allow uploading {} to {host_label}?", files.join(", "));
                    match elicit_unlocked(sess, &msg, Duration::from_secs(120), Some((op_lock, lock_guard))) {
                        Ok(true) => {
                            let ttl = self.cfg.auth_grant_secs;
                            if ttl > 0 {
                                let exp = Instant::now() + Duration::from_secs(ttl);
                                let mut g = self.upload_grants.lock().unwrap();
                                for dir in dirs {
                                    g.insert((sess.id, host_key.clone(), dir), exp);
                                }
                            }
                        }
                        Ok(false) => return Err(format!("the user declined uploading to {host_label}")),
                        Err(e) => return Err(format!("file upload blocked: {e}")),
                    }
                }
            }
            if is_pw {
                self.require_auth_grant(elicit, &host, AuthScope::Password, Some((op_lock, lock_guard)))?;
            }
            let captcha_at = match &action {
                DAction::Click { at, .. } | DAction::MouseDown { at, .. } | DAction::Drag { from: at, .. } => Some(at),
                _ => None,
            };
            if let Some(at) = captcha_at
                && d.is_captcha_target(h, at)
            {
                self.require_auth_grant(elicit, &host, AuthScope::Captcha, Some((op_lock, lock_guard)))?;
                captcha_action = true;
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
        match &step.action {
            Action::Key { chords } => {
                for chord in chords {
                    d.perform(h, &DAction::Key { chord: chord.clone() })?;
                }
            }
            Action::Type {
                clear,
                submit,
                mode: TypeMode::Insert | TypeMode::Keys | TypeMode::GenPassword | TypeMode::SavedPassword,
                ..
            } => {
                if *clear {
                    if let DAction::Type { into: Some(k), .. } = &action {
                        let _ = d.perform(h, &DAction::Click { at: Pointer::Key(k.clone()), button: Button::Left, count: 1, mods: Mods::default() });
                    }
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Ctrl+a")? });
                    let _ = d.perform(h, &DAction::Key { chord: Chord::parse("Backspace")? });
                }
                d.perform(h, &action)?;
                if let Some(chord) = submit {
                    d.perform(h, &DAction::Key { chord: chord.clone() })?;
                }
            }
            // One action and nothing to wait for: an agent performs and settles in one round trip.
            _ if cond.is_none() && pixel_wait.is_none() => {
                d.perform_and_settle(h, &action, settle)?;
                return Ok(StepResult { note: step_note, captured: None, captcha_action });
            }
            _ => d.perform(h, &action)?,
        }
        if let Some((region, base)) = pixel_wait {
            let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
            if !app_wait(|| Self::wait_pixel_changed(d, h, region, base, Duration::from_millis(t)))? {
                return Err(format!("{AFTER_PERFORM_PREFIX}pixels did not change within {t}ms"));
            }
            return Ok(StepResult { note: step_note, captured: None, captcha_action });
        }
        match cond {
            Some(c) => {
                let t = step.timeout_ms.unwrap_or(DEFAULT_EXPECT_MS);
                if !app_wait(|| d.wait(h, &c, Duration::from_millis(t)))? {
                    return Err(format!("{AFTER_PERFORM_PREFIX}expect not met within {t}ms"));
                }
            }
            None => {
                if let Some(t) = settle {
                    app_wait(|| d.settle(h, t));
                }
            }
        }
        Ok(StepResult { note: step_note, captured: None, captcha_action })
    }
}

#[derive(Default)]
struct StepResult {
    note: Option<String>,
    captured: Option<(String, String)>,
    captcha_action: bool,
}

pub struct RunOutcome {
    pub text: String,
    pub failed: Option<String>,
    pub done: usize,
    pub rev: u64,
    pub captured: Vec<(String, String)>,
    pub images: Vec<(String, String)>,
}

/// Actions on the user's visible desktop that can show a popup menu or steal focus from a game.
fn action_risks_focus(action: &DAction) -> bool {
    matches!(
        action,
        DAction::Click { button: Button::Right, .. }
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
