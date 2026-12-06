//! Unix session isolation adapter: on Linux, both `isolate: desktop` and `isolate: child` run
//! inside a private `Xvfb` + private `dbus-daemon` session with real `XTest` input and direct
//! `x11rb` pixel capture — no RDP child session or separate Windows logon agent is required.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::config::Isolate;
use crate::engine::{Driver, IsolateFactory};
use crate::master::Instance;

static ISOLATED: Mutex<Option<Arc<crate::desktop::DesktopDriver>>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentMode {
    Hidden,
    Child,
    Test,
}

pub fn status_agent() -> Value {
    ISOLATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(Value::Null, |d| d.status_json())
}

pub fn status_agents() -> Value {
    let v = status_agent();
    json!({"desktop": v, "child": v})
}

pub fn start_listener(_inst: Instance) {}

pub fn shutdown() -> bool {
    if let Some(d) = ISOLATED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        d.shutdown();
        return true;
    }
    false
}

pub fn session_factory(_inst: Instance) -> IsolateFactory {
    Box::new(|_mode: Isolate| {
        let mut g = ISOLATED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = g.as_ref() {
            return Ok(d.clone() as Arc<dyn Driver>);
        }
        let drv = Arc::new(crate::desktop::DesktopDriver::new_isolated()?);
        *g = Some(drv.clone());
        Ok(drv as Arc<dyn Driver>)
    })
}

pub fn run_agent(_inst: &Instance, _mode: AgentMode) -> i32 {
    eprintln!("session-agent is Windows-only; on Linux isolated targets run directly inside private Xvfb");
    0
}
