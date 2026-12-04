//! Tool calls of one process run in at most `LIMIT` slots at once (the PC-load rule: two working
//! threads per process); the others wait their turn in arrival order. A call that waits for the
//! user gives its slot back for the wait.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};

use serde::Serialize;

/// Tool calls that may run at once in one process.
pub const LIMIT: usize = 2;

/// The slots the tool calls of this process run in.
pub static POOL: Pool = Pool::new(LIMIT);

pub struct Pool {
    limit: usize,
    state: Mutex<State>,
    turn: Condvar,
}

struct State {
    active: usize,
    peak: usize,
    /// Tickets of the calls waiting for a slot, first come first served.
    queue: VecDeque<u64>,
    next: u64,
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
        Pool { limit, state: Mutex::new(State { active: 0, peak: 0, queue: VecDeque::new(), next: 0 }), turn: Condvar::new() }
    }

    /// A place in the line, taken where the call arrives (the reader thread): never blocks.
    pub fn enqueue(&'static self) -> Ticket {
        let mut s = self.state.lock().unwrap();
        let n = s.next;
        s.next += 1;
        s.queue.push_back(n);
        Ticket { pool: self, n, waiting: true }
    }

    /// Run `f` on a new thread once a slot is free, in arrival order.
    pub fn spawn(&'static self, name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let ticket = self.enqueue();
        std::thread::Builder::new().name(name.into()).spawn(move || ticket.run(f)).map(|_| ())
    }

    pub fn stats(&self) -> Stats {
        let s = self.state.lock().unwrap();
        Stats { active: s.active, peak: s.peak, limit: self.limit, queued: s.queue.len() }
    }

    pub fn reset_peak(&self) {
        let mut s = self.state.lock().unwrap();
        s.peak = s.active;
    }

    fn release(&self) {
        self.state.lock().unwrap().active -= 1;
        self.turn.notify_all();
    }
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
        let mut s = pool.state.lock().unwrap();
        while !(s.active < pool.limit && s.queue.front() == Some(&self.n)) {
            s = pool.turn.wait(s).unwrap();
        }
        s.queue.pop_front();
        s.active += 1;
        s.peak = s.peak.max(s.active);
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
            self.pool.state.lock().unwrap().queue.retain(|&n| n != self.n);
            self.pool.turn.notify_all();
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
    fn a_dropped_ticket_gives_its_place_up() {
        let p = pool(1);
        let first = p.enqueue();
        let second = p.enqueue();
        drop(first);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || second.run(|| tx.send(p.stats().queued).unwrap()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(0), "the place behind a dropped ticket never came up");
    }
}
