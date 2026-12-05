//! Popup-menu chains of an act batch on a desktop target: an opener and the items of the menus it
//! opens, clicked with no pause between them, and run again once when a menu closed under them.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use super::exec::{AFTER_PERFORM_PREFIX, element_missing, named};
use super::{Kind, NAME_POLL};
use crate::model::{Element, Flags, Role, Snapshot};
use crate::steps::{Action, Button, Point, Step};

/// How often a chain step looks for an item of the menu the step before it just opened, and for
/// how long: a menu shows its items by then, and more full looks would only load the app.
const MENU_POLL: Duration = Duration::from_millis(2);
const MENU_POLL_FOR: Duration = Duration::from_millis(200);

/// How often a step looks for the element it names, by how long it has looked.
#[derive(Clone, Copy)]
pub(super) struct Poll {
    fast_for: Duration,
}

impl Poll {
    pub(super) fn every(self, looked: Duration) -> Duration {
        if looked < self.fast_for { MENU_POLL } else { NAME_POLL }
    }
}

/// The element a click lands on, as `snap` shows it.
fn clicked<'a>(step: &Step, snap: &'a Snapshot) -> Option<&'a Element> {
    let id = match &step.action {
        Action::Click { at: Point::Element(id), .. } => *id,
        Action::Click { at: Point::Named(name), .. } => named(snap, name).ok().flatten()?,
        _ => return None,
    };
    snap.get(id)
}

/// What else a click that opens a menu may do.
enum Opener {
    /// A menu item with a submenu, or a menu bar item: it opens its menu and runs nothing.
    Submenu,
    /// A drop-down button or a right-click: it may run an action instead (a split button does).
    MayAct,
}

/// The click opens a menu: a right-click, or a click on a closed menu item or drop-down button.
fn opens_menu(step: &Step, snap: &Snapshot) -> Option<Opener> {
    match step.action {
        Action::Click { button: Button::Right, count: 1, .. } => Some(Opener::MayAct),
        Action::Click { button: Button::Left, count: 1, .. } => match clicked(step, snap).filter(|e| e.flags.has(Flags::COLLAPSED))?.role {
            Role::Menu => Some(Opener::Submenu),
            Role::Button => Some(Opener::MayAct),
            _ => None,
        },
        _ => None,
    }
}

/// The menu elements `snap` shows.
fn menu_ids(snap: &Snapshot) -> HashSet<u32> {
    snap.elements.iter().filter(|e| e.role == Role::Menu).map(|e| e.id).collect()
}

/// A click that opens a menu, as it runs.
pub(super) struct Opening {
    /// Its menu surely opened, so running it again commits nothing.
    opened: bool,
    /// The menu elements shown before its click; any other is an item of a menu opened since.
    shown: HashSet<u32>,
}

/// The click opens a menu (`snap` shows its element before the click).
pub(super) fn opening(step: &Step, snap: &Snapshot) -> Option<Opening> {
    // A click that may act instead counts as opening a menu only once a new menu item shows.
    let opened = matches!(opens_menu(step, snap)?, Opener::Submenu);
    Some(Opening { opened, shown: menu_ids(snap) })
}

/// How a click after an opener goes on with its chain.
#[derive(PartialEq)]
enum Item {
    /// A menu item that opens a submenu, or a name only an open menu shows.
    More,
    /// A menu item that opens nothing: it commits.
    Last,
}

/// A left click by name on an item of a menu (shown or not yet open).
fn menu_item(step: &Step, snap: &Snapshot) -> Option<Item> {
    let Action::Click { at: Point::Named(name), button: Button::Left, count: 1, .. } = &step.action else { return None };
    match named(snap, name).ok()? {
        None => Some(Item::More),
        Some(id) => snap.get(id).filter(|e| e.role == Role::Menu).map(|e| if e.flags.has(Flags::COLLAPSED) { Item::More } else { Item::Last }),
    }
}

/// Spans of the steps that click through popup menus on a desktop target: an opener, then the
/// items of the menus it opens, found by name; an item that opens nothing ends its span.
pub(super) fn menu_chains(kind: Kind, steps: &[Step], snap: &Snapshot) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    if !matches!(kind, Kind::Window | Kind::Session(_)) {
        return spans;
    }
    let mut i = 0;
    while i < steps.len() {
        let mut end = i + 1;
        if opens_menu(&steps[i], snap).is_some() {
            while let Some(item) = steps.get(end).and_then(|s| menu_item(s, snap)) {
                end += 1;
                if item == Item::Last {
                    break;
                }
            }
            if end - i > 1 {
                spans.push(i..end);
            }
        }
        i = end;
    }
    spans
}

struct Chain {
    steps: Range<usize>,
    replayed: bool,
}

/// The menu chains of a batch as it runs: how their steps opened menus, which chain ran again.
pub(super) struct MenuChains {
    chains: Vec<Chain>,
    ran: Vec<Option<Opening>>,
}

impl MenuChains {
    pub(super) fn plan(kind: Kind, recording: bool, steps: &[Step], snap: &Snapshot) -> MenuChains {
        // A recording logs each step as it runs; a replayed one would be logged twice.
        let spans = if recording { Vec::new() } else { menu_chains(kind, steps, snap) };
        MenuChains { chains: spans.into_iter().map(|steps| Chain { steps, replayed: false }).collect(), ran: steps.iter().map(|_| None).collect() }
    }

    fn chain_of(&self, i: usize) -> Option<&Chain> {
        self.chains.iter().find(|c| c.steps.contains(&i))
    }

    /// The steps of `i`'s chain before it, when there are any.
    fn before(&self, i: usize) -> Option<Range<usize>> {
        self.chain_of(i).filter(|c| c.steps.start < i).map(|c| c.steps.start..i)
    }

    /// The step after `i` clicks an item of the menu `i` may open.
    pub(super) fn leads_on(&self, i: usize) -> bool {
        self.chain_of(i).is_some_and(|c| i + 1 < c.steps.end)
    }

    /// Every step of `i`'s chain before it clicked a menu open, so `i` clicks an item of an open menu.
    fn in_open_menu(&self, i: usize) -> bool {
        self.before(i).is_some_and(|r| self.ran[r].iter().all(Option::is_some))
    }

    /// How often step `i` looks for the element it names.
    pub(super) fn poll(&self, i: usize) -> Poll {
        Poll { fast_for: if self.in_open_menu(i) { MENU_POLL_FOR } else { Duration::ZERO } }
    }

    pub(super) fn ran(&mut self, i: usize, opening: Option<Opening>) {
        self.ran[i] = opening;
    }

    /// Step `i` found `item` in `snap`: a menu item the step before did not see shows that its click opened a menu.
    pub(super) fn found(&mut self, i: usize, item: u32, snap: &Snapshot) {
        let new_menu_item = |o: &Opening| snap.get(item).is_some_and(|e| e.role == Role::Menu && !o.shown.contains(&e.id));
        if self.before(i).is_some()
            && let Some(o) = self.ran[i - 1].as_mut()
            && new_menu_item(o)
        {
            o.opened = true;
        }
    }

    /// Step `i` found no item because a click closed its menu: run once more from the chain's
    /// first step (and say so), provided every step before `i` surely opened a menu (so none
    /// commits twice) and a fresh `look` shows their menus closed (else the item's name is wrong).
    pub(super) fn replay_from(&mut self, i: usize, err: &str, look: impl FnOnce() -> Option<Arc<Snapshot>>) -> Option<(usize, String)> {
        let steps = self.before(i)?;
        let missing = !err.starts_with(AFTER_PERFORM_PREFIX) && element_missing(err);
        let opened = self.ran[steps.clone()].iter().all(|r| r.as_ref().is_some_and(|o| o.opened));
        if !missing || !opened || self.chain_of(i)?.replayed {
            return None;
        }
        let shown_before = &self.ran[steps.start].as_ref()?.shown;
        if !look().is_some_and(|snap| menu_ids(&snap).is_subset(shown_before)) {
            return None;
        }
        self.chains.iter_mut().find(|c| c.steps.contains(&i))?.replayed = true;
        Some((steps.start, format!("menu chain retried from step {} (step {}'s item was not there)", steps.start + 1, i + 1)))
    }
}
