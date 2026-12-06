//! Unix compatibility stub for Windows Child Session lifecycle (`isolate: desktop` and `child`
//! on Linux both run inside isolated private `Xvfb` displays without needing an RDP child session).

use std::sync::Mutex;
use std::time::Duration;

pub static LIFECYCLE: Mutex<()> = Mutex::new(());

pub fn enabled() -> bool {
    true
}

pub fn session_id() -> Option<u32> {
    None
}

pub fn log_off(_timeout: Duration) -> bool {
    true
}
