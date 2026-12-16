//! Tool calls of one process run in at most `LIMIT` slots at once (the PC-load rule: two working
//! threads per process); the others wait their turn in arrival order. A call that waits for the
//! user gives its slot back for the wait. Spawned calls run on worker threads that stay for the
//! next call: up to `limit` of them wait parked, and more start only while calls wait for the user.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use serde::Serialize;

/// Tool calls that may run at once in one process.
pub const LIMIT: usize = 2;

/// The slots the tool calls of this process run in.
pub static POOL: Pool = Pool::new(LIMIT);

pub struct Pool {
    base_limit: AtomicUsize,
    game_cap: AtomicBool,
    state: Mutex<State>,
    turn: Condvar,
}

struct State {
    active: usize,
    peak: usize,
    /// The calls waiting for a slot, first come first served.
    queue: VecDeque<Place>,
    next: u64,
    /// Worker threads parked with no call, counted from the moment one is started.
    idle: usize,
}

/// A place in the line: a call `spawn` left for a worker, or a thread that waits for its own turn.
struct Place {
    n: u64,
    call: Option<Call>,
}

struct Call {
    name: String,
    run: Box<dyn FnOnce() + Send>,
}

impl State {
    fn line_up(&mut self, call: Option<Call>) -> u64 {
        let n = self.next;
        self.next += 1;
        self.queue.push_back(Place { n, call });
        n
    }

    /// The front of the line takes a free slot.
    fn admit(&mut self) -> Option<Call> {
        self.active += 1;
        self.peak = self.peak.max(self.active);
        self.queue.pop_front().and_then(|p| p.call)
    }
}

/// What `cua/status` shows of the pool; `peak` counts since start or the last `cua/stats` reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Stats {
    pub active: usize,
    pub peak: usize,
    pub limit: usize,
    pub queued: usize,
}

impl Pool {
    pub const fn new(limit: usize) -> Pool {
        Pool {
            base_limit: AtomicUsize::new(limit),
            game_cap: AtomicBool::new(false),
            state: Mutex::new(State { active: 0, peak: 0, queue: VecDeque::new(), next: 0, idle: 0 }),
            turn: Condvar::new(),
        }
    }

    pub fn effective_limit(&self) -> usize {
        let base = self.base_limit();
        if self.is_game_capped() { base.min(LIMIT) } else { base }
    }

    pub fn base_limit(&self) -> usize {
        self.base_limit.load(Ordering::Relaxed).clamp(1, 12)
    }

    pub fn is_game_capped(&self) -> bool {
        self.game_cap.load(Ordering::Relaxed)
    }

    /// Update the configured worker concurrency ceiling (1..=12); kicks queued work if capacity rose.
    pub fn set_base_limit(&'static self, n: usize) {
        let clamped = n.clamp(1, 12);
        let prev = self.base_limit.swap(clamped, Ordering::SeqCst);
        if prev != clamped {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let staffed = self.staff(&mut s);
            drop(s);
            self.turn.notify_all();
            no_worker(staffed);
        }
    }

    /// Cap concurrency back to `LIMIT` (2) while a game or full-screen app owns the foreground.
    pub fn set_game_cap(&'static self, active: bool) {
        let prev = self.game_cap.swap(active, Ordering::SeqCst);
        if prev != active && !active {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let staffed = self.staff(&mut s);
            drop(s);
            self.turn.notify_all();
            no_worker(staffed);
        }
    }

    /// A place in the line, taken where the call arrives (the reader thread): never blocks.
    pub fn enqueue(&'static self) -> Ticket {
        let n = self.state.lock().unwrap_or_else(|e| e.into_inner()).line_up(None);
        Ticket { pool: self, n, waiting: true }
    }

    /// Run `f` on a worker thread once a slot is free, in arrival order.
    pub fn spawn(&'static self, name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = s.line_up(Some(Call { name: name.into(), run: Box::new(f) }));
        let refused = match self.staff(&mut s) {
            Ok(()) => None,
            Err(e) => Some((e, s.queue.iter().position(|p| p.n == n).and_then(|i| s.queue.remove(i)))),
        };
        drop(s);
        self.turn.notify_all();
        // A refused call is dropped out of the lock: what it holds may call the pool.
        refused.map_or(Ok(()), |(e, _call)| Err(e))
    }

    pub fn stats(&self) -> Stats {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Stats { active: s.active, peak: s.peak, limit: self.effective_limit(), queued: s.queue.len() }
    }

    pub fn reset_peak(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.peak = s.active;
    }

    /// Start a worker for each queued call that may take a free slot now but finds no parked
    /// worker to run it. Whoever frees a slot or a place in the line calls this.
    fn staff(&'static self, s: &mut State) -> std::io::Result<()> {
        let free = self.effective_limit().saturating_sub(s.active);
        let runnable = s.queue.iter().take(free).filter_map(|p| p.call.as_ref());
        let unstaffed: Vec<String> = runnable.skip(s.idle).map(|c| c.name.clone()).collect();
        for name in unstaffed {
            std::thread::Builder::new().name(name).spawn(move || self.work())?;
            s.idle += 1;
        }
        Ok(())
    }

    /// A worker thread: runs queued calls as their turn comes and parks between them; it leaves
    /// when it finds `limit` others parked.
    fn work(&'static self) {
        loop {
            let call = self.next_call();
            let held = run_holding(Permit { pool: self }, call);
            if !self.finished(held) {
                return;
            }
        }
    }

    /// Wait, parked, until a call `spawn` queued is first in line and a slot is free; take both.
    fn next_call(&'static self) -> Box<dyn FnOnce() + Send> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !(s.active < self.effective_limit() && s.queue.front().is_some_and(|p| p.call.is_some())) {
            s = self.turn.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.idle -= 1;
        let call = s.admit();
        drop(s);
        // The next in line may take another free slot.
        self.turn.notify_all();
        call.expect("the front of the line was a call").run
    }

    /// A worker's call returned: free the slot it still holds and park, or leave when `limit`
    /// others are parked. True if the worker stays.
    fn finished(&'static self, held: bool) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if held {
            s.active -= 1;
        }
        let stay = s.idle < self.effective_limit();
        if stay {
            s.idle += 1;
        }
        let staffed = self.staff(&mut s);
        drop(s);
        self.turn.notify_all();
        no_worker(staffed);
        stay
    }

    fn release(&'static self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.active -= 1;
        let staffed = self.staff(&mut s);
        drop(s);
        self.turn.notify_all();
        no_worker(staffed);
    }
}

/// A queued call found no thread to run it: it waits for the next freed slot to try again.
fn no_worker(staffed: std::io::Result<()>) {
    if let Err(e) = staffed {
        crate::log!("workers: no thread for a queued call: {e}");
    }
}

/// Run a worker's call holding `slot`. True if it still holds the slot when it returns: a call
/// may give the slot up (`without_slot`) and panic before it gets one back.
fn run_holding(slot: Permit, call: Box<dyn FnOnce() + Send>) -> bool {
    HELD.with(|h| *h.borrow_mut() = Some(slot));
    // A panicking call must not take its worker, a share of the pool, along with it.
    let _ = catch_unwind(AssertUnwindSafe(call));
    let slot = HELD.with(|h| h.borrow_mut().take());
    let held = slot.is_some();
    // `finished` frees it together with parking the worker, so no call sees the worker as busy.
    std::mem::forget(slot);
    held
}

/// A call's place in the line; dropping it unused gives the place up.
pub struct Ticket {
    pool: &'static Pool,
    n: u64,
    waiting: bool,
}

impl Ticket {
    /// Wait for a slot, then run `f` holding it; the slot is freed when `f` returns or panics.
    pub fn run<R>(self, f: impl FnOnce() -> R) -> R {
        let _held = Held::install(self.wait());
        f()
    }

    fn wait(mut self) -> Permit {
        let pool = self.pool;
        let mut s = pool.state.lock().unwrap_or_else(|e| e.into_inner());
        while !(s.active < pool.effective_limit() && s.queue.front().map(|p| p.n) == Some(self.n)) {
            s = pool.turn.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.admit();
        self.waiting = false;
        drop(s);
        // The next in line may take another free slot.
        pool.turn.notify_all();
        Permit { pool }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.waiting {
            let mut s = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            s.queue.retain(|p| p.n != self.n);
            // A call behind it may now take a free slot.
            let staffed = self.pool.staff(&mut s);
            drop(s);
            self.pool.turn.notify_all();
            no_worker(staffed);
        }
    }
}

/// A held slot; dropping it frees the slot.
struct Permit {
    pool: &'static Pool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.pool.release();
    }
}

thread_local! {
    /// The slot the call running on this thread holds.
    static HELD: RefCell<Option<Permit>> = const { RefCell::new(None) };
    /// Cancellation flag of the MCP tool call currently running on this thread.
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// JSON-RPC request id key (`id.to_string()`) of the tool call currently running on this thread.
    static REQ_KEY: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub struct CallContextGuard {
    prev_cancel: Option<Arc<AtomicBool>>,
    prev_req: Option<String>,
}

impl Drop for CallContextGuard {
    fn drop(&mut self) {
        CANCEL.with(|c| *c.borrow_mut() = self.prev_cancel.take());
        REQ_KEY.with(|r| *r.borrow_mut() = self.prev_req.take());
    }
}

/// Bind the current worker thread to a cancellation flag and request-id key until dropped.
pub fn install_call_context(cancel: Arc<AtomicBool>, req_key: String) -> CallContextGuard {
    let prev_cancel = CANCEL.with(|c| c.borrow_mut().replace(cancel));
    let prev_req = REQ_KEY.with(|r| r.borrow_mut().replace(req_key));
    CallContextGuard { prev_cancel, prev_req }
}

/// True when the active MCP client cancelled the tool call running on this thread (or closed its session).
pub fn is_cancelled() -> bool {
    CANCEL.with(|c| c.borrow().as_ref().is_some_and(|f| f.load(Ordering::Acquire)))
}

pub(crate) fn wait_reply<T>(
    rx: &std::sync::mpsc::Receiver<T>, timeout: std::time::Duration, cancellable: bool,
) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
    use std::sync::mpsc::RecvTimeoutError;
    if !cancellable { return rx.recv_timeout(timeout); }
    let start = std::time::Instant::now();
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        match rx.recv_timeout(left.min(std::time::Duration::from_millis(50))) {
            Err(RecvTimeoutError::Timeout) if !is_cancelled() && start.elapsed() < timeout => {}
            r => return r,
        }
    }
}

/// JSON-RPC id key of the tool call running on this thread (used to target HTTP SSE streams).
pub fn current_req_key() -> Option<String> {
    REQ_KEY.with(|r| r.borrow().clone())
}

struct Held;

impl Held {
    fn install(p: Permit) -> Held {
        HELD.with(|h| *h.borrow_mut() = Some(p));
        Held
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let p = HELD.with(|h| h.borrow_mut().take());
        drop(p);
    }
}

/// Run `f` (a wait for the user) without this thread's slot, then wait for a slot again. On a
/// thread that holds no slot it just runs `f`. Hold no lock across it that running calls may wait
/// on: they would keep the slots this call queues for.
pub fn without_slot<R>(f: impl FnOnce() -> R) -> R {
    let Some(p) = HELD.with(|h| h.borrow_mut().take()) else { return f() };
    let pool = p.pool;
    drop(p);
    let r = f();
    let again = pool.enqueue().wait();
    HELD.with(|h| *h.borrow_mut() = Some(again));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn pool(limit: usize) -> &'static Pool {
        Box::leak(Box::new(Pool::new(limit)))
    }

    /// A worker frees its slot just after its call reports back: wait for that.
    fn settled(p: &Pool) -> Stats {
        for _ in 0..200 {
            if p.stats().active == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        p.stats()
    }

    #[test]
    fn six_concurrent_calls_run_at_most_two_at_once_and_all_complete() {
        let p = pool(2);
        let now = &*Box::leak(Box::new(AtomicUsize::new(0)));
        let most = &*Box::leak(Box::new(AtomicUsize::new(0)));
        let (tx, rx) = mpsc::channel();
        for i in 0..6 {
            let tx = tx.clone();
            p.spawn("test-call", move || {
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                now.fetch_sub(1, Ordering::SeqCst);
                tx.send(i).unwrap();
            })
            .unwrap();
        }
        let mut done: Vec<i32> = (0..6).map(|_| rx.recv_timeout(Duration::from_secs(10)).expect("a call never finished")).collect();
        done.sort();
        assert_eq!(done, [0, 1, 2, 3, 4, 5]);
        assert_eq!(most.load(Ordering::SeqCst), 2, "at most two at once, and two did overlap");
        assert_eq!(settled(p), Stats { active: 0, peak: 2, limit: 2, queued: 0 });
        p.reset_peak();
        assert_eq!(p.stats().peak, 0);
    }

    #[test]
    fn a_ready_reply_accepts_even_an_unrepresentable_deadline() {
        let (tx, rx) = mpsc::channel();
        tx.send(7).unwrap();
        assert_eq!(wait_reply(&rx, Duration::MAX, true), Ok(7));
    }

    #[test]
    fn cancellation_interrupts_a_ten_minute_wait() {
        let cancel = Arc::new(AtomicBool::new(false));
        let _ctx = install_call_context(cancel.clone(), "long".into());
        let (_tx, rx) = std::sync::mpsc::channel::<()>();
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel.store(true, Ordering::Release);
        });
        assert!(wait_reply(&rx, Duration::from_secs(600), true).is_err());
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_call_waiting_for_the_user_does_not_hold_a_slot() {
        let p = pool(1);
        let (answer, wait) = mpsc::channel::<bool>();
        let (asked, asking) = mpsc::channel();
        let (back, returned) = mpsc::channel();
        p.spawn("waits-for-user", move || {
            let r = without_slot(|| {
                asked.send(()).unwrap();
                wait.recv().unwrap()
            });
            back.send(r).unwrap();
        })
        .unwrap();
        asking.recv_timeout(Duration::from_secs(5)).unwrap();
        let (tx, rx) = mpsc::channel();
        p.spawn("other-call", move || tx.send(42).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(42), "the only slot was held by a call waiting for the user");
        answer.send(true).unwrap();
        assert_eq!(returned.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert_eq!(settled(p).active, 0);
    }

    #[test]
    fn a_call_that_resumes_after_the_user_waits_for_a_free_slot() {
        let p = pool(1);
        let (answer, wait) = mpsc::channel::<()>();
        let (asked, asking) = mpsc::channel();
        let (resumed, resuming) = mpsc::channel();
        p.spawn("waits-for-user", move || {
            without_slot(|| {
                asked.send(()).unwrap();
                wait.recv().unwrap()
            });
            resumed.send(()).unwrap();
        })
        .unwrap();
        asking.recv_timeout(Duration::from_secs(5)).unwrap();
        let (go, hold) = mpsc::channel::<()>();
        let (started, starting) = mpsc::channel();
        p.spawn("busy-call", move || {
            started.send(()).unwrap();
            hold.recv().unwrap();
        })
        .unwrap();
        starting.recv_timeout(Duration::from_secs(5)).unwrap();
        answer.send(()).unwrap();
        assert!(resuming.recv_timeout(Duration::from_millis(200)).is_err(), "resumed while the only slot was taken");
        go.send(()).unwrap();
        resuming.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_panicking_call_frees_its_slot() {
        let p = pool(1);
        let t = p.enqueue();
        let r = std::thread::spawn(move || t.run(|| panic!("tool blew up"))).join();
        assert!(r.is_err());
        assert_eq!(p.stats().active, 0);
        assert_eq!(p.enqueue().run(|| 7), 7);
    }

    #[test]
    fn waiting_calls_start_in_arrival_order() {
        let p = pool(1);
        let (go, hold) = mpsc::channel::<()>();
        let (started, starting) = mpsc::channel();
        p.spawn("blocker", move || {
            started.send(()).unwrap();
            hold.recv().unwrap();
        })
        .unwrap();
        starting.recv_timeout(Duration::from_secs(5)).unwrap();
        let tickets: Vec<Ticket> = (0..3).map(|_| p.enqueue()).collect();
        assert_eq!(p.stats().queued, 3);
        let (tx, rx) = mpsc::channel();
        // Threads start in reverse order; the line still decides who runs first.
        for (i, t) in tickets.into_iter().enumerate().rev() {
            let tx = tx.clone();
            std::thread::spawn(move || t.run(|| tx.send(i).unwrap()));
        }
        std::thread::sleep(Duration::from_millis(50));
        go.send(()).unwrap();
        let order: Vec<usize> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
        assert_eq!(order, [0, 1, 2]);
    }

    #[test]
    fn twenty_calls_reuse_at_most_two_threads() {
        let p = pool(2);
        let (tx, rx) = mpsc::channel();
        let on_thread = |tx: mpsc::Sender<std::thread::ThreadId>| move || tx.send(std::thread::current().id()).unwrap();
        let mut ids = std::collections::HashSet::new();
        for _ in 0..10 {
            p.spawn("one-by-one", on_thread(tx.clone())).unwrap();
            ids.insert(rx.recv_timeout(Duration::from_secs(5)).expect("a call never ran"));
        }
        for _ in 0..10 {
            p.spawn("batch", on_thread(tx.clone())).unwrap();
        }
        for _ in 0..10 {
            ids.insert(rx.recv_timeout(Duration::from_secs(5)).expect("a call never ran"));
        }
        assert!(ids.len() <= 2, "20 calls ran on {} threads", ids.len());
        let s = settled(p);
        assert_eq!((s.active, s.queued), (0, 0));
    }

    #[test]
    fn a_panicking_spawned_call_frees_its_slot_and_its_thread_serves_the_next() {
        let p = pool(1);
        let (tx, rx) = mpsc::channel();
        let before = tx.clone();
        p.spawn("before", move || before.send(std::thread::current().id()).unwrap()).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        p.spawn("blows-up", || panic!("tool blew up")).unwrap();
        p.spawn("after", move || tx.send(std::thread::current().id()).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(first), "the call after a panic ran elsewhere or never");
        assert_eq!(settled(p).active, 0);
    }

    /// Sends on its channel when the thread that holds it ends.
    struct OnExit(mpsc::Sender<()>);

    impl Drop for OnExit {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    thread_local! {
        static EXIT: RefCell<Option<OnExit>> = const { RefCell::new(None) };
    }

    #[test]
    fn a_thread_added_while_a_call_waits_for_the_user_leaves_the_pool_at_its_size() {
        let p = pool(1);
        let (answer, wait) = mpsc::channel::<()>();
        let (asked, asking) = mpsc::channel();
        let (exited, exit) = mpsc::channel();
        let (ids, id) = mpsc::channel();
        let first = ids.clone();
        p.spawn("waits-for-user", move || {
            EXIT.with(|e| *e.borrow_mut() = Some(OnExit(exited)));
            first.send(std::thread::current().id()).unwrap();
            without_slot(|| {
                asked.send(()).unwrap();
                wait.recv().unwrap()
            });
        })
        .unwrap();
        let waiter = id.recv_timeout(Duration::from_secs(5)).unwrap();
        asking.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = ids.clone();
        p.spawn("meanwhile", move || second.send(std::thread::current().id()).unwrap()).unwrap();
        let added = id.recv_timeout(Duration::from_secs(5)).expect("the call made while the only slot's call waits never ran");
        assert_ne!(added, waiter);
        answer.send(()).unwrap();
        exit.recv_timeout(Duration::from_secs(5)).expect("two threads stay for a pool of one");
        p.spawn("later", move || ids.send(std::thread::current().id()).unwrap()).unwrap();
        assert_eq!(id.recv_timeout(Duration::from_secs(5)), Ok(added), "the thread that stayed runs the next call");
    }

    #[test]
    fn a_dropped_ticket_gives_its_place_up() {
        let p = pool(1);
        let first = p.enqueue();
        let second = p.enqueue();
        drop(first);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || second.run(|| tx.send(p.stats().queued).unwrap()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(0), "the place behind a dropped ticket never came up");
    }

    #[test]
    fn adaptive_limit_scales_up_and_caps_to_two_during_game() {
        let p = pool(2);
        p.set_base_limit(4);
        assert_eq!(p.effective_limit(), 4);
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let (tx, rx) = mpsc::channel();
        for _ in 0..4 {
            let b = barrier.clone();
            let t = tx.clone();
            p.spawn("scale4", move || {
                b.wait();
                t.send(()).unwrap();
            })
            .unwrap();
        }
        for _ in 0..4 {
            rx.recv_timeout(Duration::from_secs(3)).expect("all 4 calls must run concurrently when limit=4");
        }
        assert_eq!(settled(p).active, 0);

        // With game cap active, effective limit drops back to LIMIT (2) and peak concurrency never exceeds 2.
        p.set_game_cap(true);
        assert_eq!(p.effective_limit(), LIMIT);
        p.reset_peak();
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        for _ in 0..4 {
            let a = active.clone();
            let m = max_seen.clone();
            let t = tx.clone();
            p.spawn("capped", move || {
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                a.fetch_sub(1, Ordering::SeqCst);
                t.send(()).unwrap();
            })
            .unwrap();
        }
        for _ in 0..4 {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        assert!(max_seen.load(Ordering::SeqCst) <= 2, "game cap leaked >2 concurrent calls");
        p.set_game_cap(false);
        assert_eq!(p.effective_limit(), 4);
    }
}
