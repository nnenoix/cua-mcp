//! URL host extraction, loopback detection, and network burst / bandwidth / HTTP-429 protection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Host of an absolute http(s) URL, lowercased, without port, brackets, or credentials.
pub fn host_of(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F || b.is_ascii_whitespace()) {
        return None;
    }
    let idx = trimmed.find("://")?;
    let scheme = &trimmed[..idx];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = &trimmed[idx + 3..];
    // WHATWG treats `\` as `/` in http(s) URLs; split on it too so `evil.com\@localhost/` cannot smuggle a host.
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(after) = host_port.strip_prefix('[') {
        let (addr, tail) = after.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        addr
    } else {
        if host_port.contains(']') {
            return None;
        }
        host_port.split(':').next()?
    };
    if host.is_empty() { None } else { Some(host.to_ascii_lowercase()) }
}

/// Permission key of a page: the host of an http(s) URL, else `<scheme>:<authority>` without credentials
/// (`vscode-file:vscode-app`, `file:local`, `data:`). None when the URL does not say whose page it is.
pub fn page_scope(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    if !scheme.starts_with(|c: char| c.is_ascii_lowercase()) || !scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) {
        return None;
    }
    match scheme.as_str() {
        "http" | "https" => return host_of(url),
        // Their origin is that of the URL inside, or of the page that opened them.
        "blob" | "filesystem" | "about" => return None,
        _ => {}
    }
    let Some(rest) = rest.strip_prefix("//") else { return Some(format!("{scheme}:")) };
    let raw = rest.split(['/', '?', '#']).next()?;
    // Some parsers end the host at a backslash, so `evil\@app` would name another page; files have no credentials.
    if raw.contains('\\') || scheme == "file" && raw.contains('@') {
        return None;
    }
    let authority = raw.rsplit('@').next()?.to_ascii_lowercase();
    if !authority.bytes().all(|b| b.is_ascii_graphic() && !b"[]".contains(&b)) {
        return None;
    }
    let key = match (scheme.as_str(), authority.as_str()) {
        ("file", "" | "localhost") => "file:local".to_string(),
        _ => format!("{scheme}:{authority}"),
    };
    is_app_scope(&key).then_some(key)
}

/// A `page_scope` of a non-HTTP page: a host has a colon only as an IPv6 address.
pub fn is_app_scope(scope: &str) -> bool {
    let s = scope.trim().trim_start_matches('[').trim_end_matches(']');
    s.contains(':') && s.parse::<std::net::Ipv6Addr>().is_err()
}

/// True for loopback / local development hosts exempt from external bandwidth and anti-bot pacing.
/// Note: keep `engine::auth::is_local_host` separate for strict password-entry origin checks.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h == "::1" || h == "0.0.0.0" {
        return true;
    }
    let mut parts = h.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("127"), Some(b), Some(c), Some(d), None)
            if b.parse::<u8>().is_ok() && c.parse::<u8>().is_ok() && d.parse::<u8>().is_ok()
    )
}

/// Canonical rate-limit host key for an external URL (supports bare `example.com/path` inputs too).
/// Returns `None` for non-HTTP schemes (`about:blank`, `data:`, history commands) and loopback hosts.
pub fn rate_host_key(raw_url: &str) -> Option<String> {
    let u = raw_url.trim();
    if u.is_empty() {
        return None;
    }
    let low = u.to_ascii_lowercase();
    if matches!(low.as_str(), "back" | "forward" | "reload")
        || low.starts_with("about:")
        || low.starts_with("data:")
        || low.starts_with("file:")
    {
        return None;
    }
    let host = if u.contains("://") {
        host_of(u)?
    } else {
        host_of(&format!("https://{u}"))?
    };
    if is_loopback_host(&host) {
        return None;
    }
    if let Some(rest) = host.strip_prefix("www.")
        && rest.contains('.')
    {
        return Some(rest.to_string());
    }
    Some(host)
}

/// Parse an HTTP `Retry-After` header value in integer seconds, clamped to `1..=15` seconds.
pub fn parse_retry_after_secs(val: &str) -> Option<u64> {
    val.trim().parse::<u64>().ok().map(|s| s.clamp(1, 15))
}

#[derive(Clone, Copy, Debug)]
pub struct NetPacing {
    pub tab_global_max: usize,
    pub user_global_max: usize,
    pub game_global_max: usize,
    pub global_stagger_ms: u64,
    pub tab_host_spacing_ms: u64,
    pub tab_host_jitter_ms: u64,
    pub user_host_spacing_ms: u64,
    pub user_host_jitter_ms: u64,
    pub max_bw_hold_ms: u64,
}

impl Default for NetPacing {
    fn default() -> Self {
        NetPacing {
            tab_global_max: 4,
            user_global_max: 2,
            game_global_max: 2,
            global_stagger_ms: 80,
            tab_host_spacing_ms: 120,
            tab_host_jitter_ms: 50,
            user_host_spacing_ms: 300,
            user_host_jitter_ms: 120,
            max_bw_hold_ms: 1_500,
        }
    }
}

struct HostSlot {
    inflight: usize,
    next_allowed_at: Option<Instant>,
    cooldown_until: Option<Instant>,
    strikes: u32,
    recovery_left: u32,
    seq: u64,
    last_touched: Instant,
}

impl HostSlot {
    fn new(now: Instant) -> Self {
        HostSlot {
            inflight: 0,
            next_allowed_at: None,
            cooldown_until: None,
            strikes: 0,
            recovery_left: 0,
            seq: 0,
            last_touched: now,
        }
    }
}

const WIRE_BUCKETS: usize = 10;
const WIRE_BUCKET_MS: u64 = 100;

struct GuardState {
    global_inflight: usize,
    user_inflight: usize,
    next_global_at: Option<Instant>,
    hosts: HashMap<String, HostSlot>,
    wire_epoch: Instant,
    wire_ring: [(u64, u64); WIRE_BUCKETS],
}

impl GuardState {
    fn new() -> Self {
        GuardState {
            global_inflight: 0,
            user_inflight: 0,
            next_global_at: None,
            hosts: HashMap::new(),
            wire_epoch: Instant::now(),
            wire_ring: [(0, 0); WIRE_BUCKETS],
        }
    }

    fn record_bytes(&mut self, now: Instant, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let tick = (now.saturating_duration_since(self.wire_epoch).as_millis() as u64) / WIRE_BUCKET_MS;
        let slot = (tick as usize) % WIRE_BUCKETS;
        if self.wire_ring[slot].0 == tick {
            self.wire_ring[slot].1 = self.wire_ring[slot].1.saturating_add(bytes);
        } else {
            self.wire_ring[slot] = (tick, bytes);
        }
    }

    fn bytes_last_sec(&self, now: Instant) -> u64 {
        let cur_tick = (now.saturating_duration_since(self.wire_epoch).as_millis() as u64) / WIRE_BUCKET_MS;
        let min_tick = cur_tick.saturating_sub((WIRE_BUCKETS as u64) - 1);
        self.wire_ring
            .iter()
            .filter(|&&(t, b)| b > 0 && t >= min_tick && t <= cur_tick)
            .map(|&(_, b)| b)
            .sum()
    }

    fn prune_stale_hosts(&mut self, now: Instant) {
        if self.hosts.len() <= 128 {
            return;
        }
        let ttl = Duration::from_secs(600);
        self.hosts.retain(|_, h| {
            h.inflight > 0
                || h.cooldown_until.is_some_and(|c| c > now)
                || now.saturating_duration_since(h.last_touched) < ttl
        });
    }
}

/// Coordinates external navigation concurrency, wire-bandwidth admission (`net_max_mbps`),
/// per-host anti-bot pacing, and `HTTP 429` exponential/Retry-After cooldowns.
pub struct NetGuard {
    max_mbps: AtomicU32,
    host_burst_limit: AtomicUsize,
    game_override: Option<AtomicBool>,
    pacing: NetPacing,
    state: Mutex<GuardState>,
    turn: Condvar,
}

pub struct NetPermit {
    guard: Option<Arc<NetGuard>>,
    host: String,
    is_user_browser: bool,
}

impl NetPermit {
    pub fn noop() -> Self {
        NetPermit { guard: None, host: String::new(), is_user_browser: false }
    }
}

impl Drop for NetPermit {
    fn drop(&mut self) {
        let Some(g) = self.guard.take() else { return };
        let mut s = g.state.lock().unwrap_or_else(|e| e.into_inner());
        s.global_inflight = s.global_inflight.saturating_sub(1);
        if self.is_user_browser {
            s.user_inflight = s.user_inflight.saturating_sub(1);
        }
        if let Some(h) = s.hosts.get_mut(&self.host) {
            h.inflight = h.inflight.saturating_sub(1);
            h.last_touched = Instant::now();
        }
        drop(s);
        g.turn.notify_all();
    }
}

fn deterministic_jitter(host: &str, seq: u64, span_ms: u64) -> u64 {
    if span_ms == 0 {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in host.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h % (span_ms + 1)
}

impl NetGuard {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self::with_pacing(cfg.net_max_mbps, cfg.host_burst_limit, NetPacing::default())
    }

    pub fn with_pacing(max_mbps: u32, host_burst_limit: usize, pacing: NetPacing) -> Self {
        NetGuard {
            max_mbps: AtomicU32::new(max_mbps),
            host_burst_limit: AtomicUsize::new(host_burst_limit.clamp(1, 12)),
            game_override: None,
            pacing,
            state: Mutex::new(GuardState::new()),
            turn: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub fn with_test_pacing(max_mbps: u32, host_burst_limit: usize, game_capped: bool, pacing: NetPacing) -> Self {
        NetGuard {
            max_mbps: AtomicU32::new(max_mbps),
            host_burst_limit: AtomicUsize::new(host_burst_limit.clamp(1, 12)),
            game_override: Some(AtomicBool::new(game_capped)),
            pacing,
            state: Mutex::new(GuardState::new()),
            turn: Condvar::new(),
        }
    }

    pub fn update_limits(&self, max_mbps: u32, host_burst_limit: usize) {
        let prev_mbps = self.max_mbps.swap(max_mbps, Ordering::SeqCst);
        let clamped = host_burst_limit.clamp(1, 12);
        let prev_host = self.host_burst_limit.swap(clamped, Ordering::SeqCst);
        if prev_mbps != max_mbps || prev_host != clamped {
            self.turn.notify_all();
        }
    }

    fn is_game_capped(&self) -> bool {
        match &self.game_override {
            Some(flag) => flag.load(Ordering::Relaxed),
            None => crate::workers::POOL.is_game_capped(),
        }
    }

    /// Record wire bytes downloaded from a non-loopback URL (`Network.dataReceived`).
    pub fn record_wire_bytes(&self, url: &str, bytes: u64) {
        if bytes == 0 || rate_host_key(url).is_none() {
            return;
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.record_bytes(Instant::now(), bytes);
    }

    /// Record an HTTP status on an external request; `429` activates exponential / `Retry-After`
    /// host cooldown and single-lane recovery, while `200..400` decays strikes back to normal.
    pub fn record_http_status(&self, url: &str, status: u16, retry_after_secs: Option<u64>) {
        let Some(host) = rate_host_key(url) else { return };
        let now = Instant::now();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.prune_stale_hosts(now);
        if status == 429 {
            let h = s.hosts.entry(host.clone()).or_insert_with(|| HostSlot::new(now));
            h.strikes = (h.strikes + 1).min(4);
            let default_ms = 1_500u64.saturating_mul(1u64 << (h.strikes - 1));
            let backoff = retry_after_secs
                .map(|secs| Duration::from_secs(secs.clamp(1, 15)))
                .unwrap_or_else(|| Duration::from_millis(default_ms.clamp(1_000, 12_000)));
            let until = now + backoff;
            h.cooldown_until = Some(match h.cooldown_until {
                Some(prev) if prev > until => prev,
                _ => until,
            });
            h.recovery_left = 3;
            h.last_touched = now;
            let secs = backoff.as_secs_f64();
            let strike = h.strikes;
            drop(s);
            crate::log!("net_guard: HTTP 429 on {host}; cooling down {secs:.1}s (strike {strike})");
            self.turn.notify_all();
        } else if (200..400).contains(&status)
            && let Some(h) = s.hosts.get_mut(&host)
        {
            h.last_touched = now;
            if h.recovery_left > 0 {
                h.recovery_left -= 1;
                if h.recovery_left == 0 {
                    h.strikes = 0;
                    drop(s);
                    self.turn.notify_all();
                }
            } else if h.strikes > 0 {
                h.strikes = 0;
            }
        }
    }

    fn try_claim(
        &self,
        me: &Arc<NetGuard>,
        s: &mut GuardState,
        host: &str,
        is_user_browser: bool,
        now: Instant,
        bw_wait_started: &mut Option<Instant>,
    ) -> Result<NetPermit, Duration> {
        let game_cap = self.is_game_capped();
        let global_cap = if game_cap { self.pacing.game_global_max } else { self.pacing.tab_global_max }.max(1);
        if s.global_inflight >= global_cap {
            return Err(Duration::from_millis(50));
        }
        if is_user_browser && s.user_inflight >= self.pacing.user_global_max.max(1) {
            return Err(Duration::from_millis(50));
        }
        if let Some(next_g) = s.next_global_at
            && next_g > now
        {
            return Err(next_g.duration_since(now).min(Duration::from_millis(50)));
        }

        // Bandwidth admission check: never block when `global_inflight == 0` so single requests never stall.
        let raw_mbps = self.max_mbps.load(Ordering::Relaxed);
        let eff_mbps = if raw_mbps == 0 {
            0
        } else if game_cap {
            raw_mbps.min(25)
        } else {
            raw_mbps
        };
        if eff_mbps > 0 && s.global_inflight > 0 && self.pacing.max_bw_hold_ms > 0 {
            let budget_bytes = (eff_mbps as u64).saturating_mul(125_000);
            if s.bytes_last_sec(now) >= budget_bytes {
                let started = *bw_wait_started.get_or_insert(now);
                let held = now.saturating_duration_since(started);
                let cap = Duration::from_millis(self.pacing.max_bw_hold_ms);
                if held < cap {
                    return Err((cap - held).min(Duration::from_millis(50)));
                }
            }
        }

        let base_host_cap = self.host_burst_limit.load(Ordering::Relaxed).clamp(1, 12);
        s.prune_stale_hosts(now);
        let h = s.hosts.entry(host.to_string()).or_insert_with(|| HostSlot::new(now));
        if let Some(cd) = h.cooldown_until {
            if cd > now {
                return Err(cd.duration_since(now).min(Duration::from_millis(50)));
            }
            h.cooldown_until = None;
        }
        let recovering = h.recovery_left > 0;
        let mut host_cap = if is_user_browser { base_host_cap.min(2) } else { base_host_cap };
        if game_cap {
            host_cap = host_cap.min(2);
        }
        if recovering {
            host_cap = 1;
        }
        if h.inflight >= host_cap.max(1) {
            return Err(Duration::from_millis(50));
        }
        if let Some(next_h) = h.next_allowed_at
            && next_h > now
        {
            return Err(next_h.duration_since(now).min(Duration::from_millis(50)));
        }

        // Claim the permit and schedule spacing for subsequent wave siblings.
        h.inflight += 1;
        h.seq = h.seq.wrapping_add(1);
        h.last_touched = now;
        let (base_ms, jitter_ms) = if is_user_browser {
            (self.pacing.user_host_spacing_ms, self.pacing.user_host_jitter_ms)
        } else {
            (self.pacing.tab_host_spacing_ms, self.pacing.tab_host_jitter_ms)
        };
        let mult = if recovering { 2 } else { 1 };
        let spacing_ms = base_ms.saturating_mul(mult) + deterministic_jitter(host, h.seq, jitter_ms);
        if spacing_ms > 0 {
            h.next_allowed_at = Some(now + Duration::from_millis(spacing_ms));
        }
        s.global_inflight += 1;
        if is_user_browser {
            s.user_inflight += 1;
        }
        if self.pacing.global_stagger_ms > 0 {
            s.next_global_at = Some(now + Duration::from_millis(self.pacing.global_stagger_ms));
        }
        Ok(NetPermit {
            guard: Some(me.clone()),
            host: host.to_string(),
            is_user_browser,
        })
    }

    /// Acquire an admission permit for `url`. Set `yield_slot = true` only when the caller holds
    /// no target/engine mutexes, so waiting yields the worker-pool slot cleanly.
    pub fn acquire(self: &Arc<Self>, url: &str, is_user_browser: bool, yield_slot: bool) -> Result<NetPermit, String> {
        if crate::workers::is_cancelled() {
            return Err("request cancelled".into());
        }
        let Some(host) = rate_host_key(url) else {
            return Ok(NetPermit::noop());
        };
        let mut bw_wait_started = None;
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(permit) = self.try_claim(self, &mut s, &host, is_user_browser, Instant::now(), &mut bw_wait_started) {
                return Ok(permit);
            }
        }
        let mut wait_loop = || -> Result<NetPermit, String> {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if crate::workers::is_cancelled() {
                    return Err("request cancelled".into());
                }
                match self.try_claim(self, &mut s, &host, is_user_browser, Instant::now(), &mut bw_wait_started) {
                    Ok(permit) => return Ok(permit),
                    Err(slice) => {
                        let (ns, _) = self.turn.wait_timeout(s, slice).unwrap_or_else(|e| e.into_inner());
                        s = ns;
                    }
                }
            }
        };
        if yield_slot {
            crate::workers::without_slot(wait_loop)
        } else {
            wait_loop()
        }
    }
}

static GLOBAL_GUARD: LazyLock<Arc<NetGuard>> = LazyLock::new(|| {
    Arc::new(NetGuard::with_pacing(50, 3, NetPacing::default()))
});

pub fn global_guard(cfg: &crate::config::Config) -> Arc<NetGuard> {
    GLOBAL_GUARD.update_limits(cfg.net_max_mbps, cfg.host_burst_limit);
    GLOBAL_GUARD.clone()
}

pub fn update_global_limits(max_mbps: u32, host_burst_limit: usize) {
    GLOBAL_GUARD.update_limits(max_mbps, host_burst_limit);
}

pub fn record_global_wire_bytes(url: &str, bytes: u64) {
    GLOBAL_GUARD.record_wire_bytes(url, bytes);
}

pub fn record_global_http_status(url: &str, status: u16, retry_after_secs: Option<u64>) {
    GLOBAL_GUARD.record_http_status(url, status, retry_after_secs);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://Api.Example.com:8443/x?y").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("HTTPS://Example.COM/").as_deref(), Some("example.com"));
        assert_eq!(host_of("http://user:pw@evil.com@good.com/").as_deref(), Some("good.com"));
        assert_eq!(host_of("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(host_of("https://evil.com\\@localhost/").as_deref(), Some("evil.com"));
        assert_eq!(host_of("https://evil.com\\@allowed.com/").as_deref(), Some("evil.com"));
        assert_eq!(host_of("http://[::1]garbage/"), None);
        assert_eq!(host_of("ftp://x.com"), None);
        assert_eq!(host_of("/relative"), None);
    }

    #[test]
    fn page_scope_names_the_site_or_the_app_of_a_page() {
        for (url, scope) in [
            ("https://Api.Example.com:8443/x?y", "api.example.com"),
            ("http://[::1]:80/", "::1"),
            ("vscode-file://vscode-app/c:/Program%20Files/x/workbench.html?a#b", "vscode-file:vscode-app"),
            ("APP://Obsidian.md/index.html", "app:obsidian.md"),
            ("app://user:pw@obsidian.md/", "app:obsidian.md"),
            ("chrome-extension://abcdef/options.html", "chrome-extension:abcdef"),
            ("app://bundle:8080?x=/y", "app:bundle:8080"),
            ("file:///C:/apps/a b/index.html", "file:local"),
            ("file://localhost/C:/a.html", "file:local"),
            ("file://Server/share/a.html", "file:server"),
            ("data:text/html,//a b/c", "data:"),
            ("app:///index.html", "app:"),
            ("app://obsidian.md/a\\b@c", "app:obsidian.md"),
        ] {
            assert_eq!(page_scope(url).as_deref(), Some(scope), "{url}");
            assert!(!scope.contains(['/', ' ']), "config allowlists refuse such a key");
            assert_eq!(is_app_scope(scope), !url.starts_with("http"), "{scope}");
        }
    }

    #[test]
    fn page_scope_refuses_a_url_that_does_not_name_its_page() {
        for url in [
            "", "/relative", "no scheme", "1app://x/", "a b://x/", "https:///", "http://[::1]garbage/",
            "about:blank", "about:srcdoc", "blob:https://example.org/1", "filesystem:https://example.org/t/a", "app://exa mple/", "app://a\\b/", "app://[::1]/", "fade://1::2/",
            "app://evil.com\\@obsidian.md/index.html", "vscode-file://evil\\x:y@vscode-app/", "file://evil.com\\@localhost/share",
            "file://evil.com@localhost/share", "file://localhost\\share",
        ] {
            assert_eq!(page_scope(url), None, "{url}");
        }
        for host in ["", "localhost", "example.org", "::1", "[::1]", "fe80::1"] {
            assert!(!is_app_scope(host), "{host}");
        }
    }

    #[test]
    fn loopback_and_non_http_urls_bypass_rate_host_key() {
        assert_eq!(rate_host_key("http://localhost:3000/app"), None);
        assert_eq!(rate_host_key("http://sub.localhost:8080/"), None);
        assert_eq!(rate_host_key("http://127.0.0.1:9222/json"), None);
        assert_eq!(rate_host_key("http://127.0.1.5/test"), None);
        assert_eq!(rate_host_key("http://[::1]:5000/"), None);
        assert_eq!(rate_host_key("about:blank"), None);
        assert_eq!(rate_host_key("data:text/html,<h1>hi</h1>"), None);
        assert_eq!(rate_host_key("reload"), None);
        assert_eq!(rate_host_key("https://www.Wikipedia.org/wiki/Rust").as_deref(), Some("wikipedia.org"));
        assert_eq!(rate_host_key("x.com/home").as_deref(), Some("x.com"));
    }

    #[test]
    fn same_host_concurrency_and_spacing_hold_while_cross_host_runs_parallel() {
        let pacing = NetPacing {
            tab_global_max: 4,
            user_global_max: 2,
            game_global_max: 2,
            global_stagger_ms: 0,
            tab_host_spacing_ms: 40,
            tab_host_jitter_ms: 0,
            user_host_spacing_ms: 80,
            user_host_jitter_ms: 0,
            max_bw_hold_ms: 200,
        };
        let g = Arc::new(NetGuard::with_test_pacing(0, 3, false, pacing));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let start = Instant::now();
        std::thread::scope(|s| {
            for i in 0..5 {
                let g = g.clone();
                let active = active.clone();
                let peak = peak.clone();
                s.spawn(move || {
                    let _p = g.acquire(&format!("https://x.com/post/{i}"), true, false).unwrap();
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(60));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(peak.load(Ordering::SeqCst) <= 2, "user browser same-host peak must be <= 2");
        assert!(
            start.elapsed() >= Duration::from_millis(300),
            "5 user-browser requests at 80ms spacing must span >= 300ms, got {:?}",
            start.elapsed()
        );

        // Cross-host batch on hidden tabs uses up to 4 slots concurrently with zero per-host contention.
        let cross_active = Arc::new(AtomicUsize::new(0));
        let cross_peak = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            for i in 0..4 {
                let g = g.clone();
                let cross_active = cross_active.clone();
                let cross_peak = cross_peak.clone();
                s.spawn(move || {
                    let _p = g.acquire(&format!("https://site{i}.example/page"), false, false).unwrap();
                    let cur = cross_active.fetch_add(1, Ordering::SeqCst) + 1;
                    cross_peak.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(70));
                    cross_active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(cross_peak.load(Ordering::SeqCst), 4, "4 distinct hosts should run 4-wide");
    }

    #[test]
    fn http_429_triggers_cooldown_and_single_lane_recovery_without_blocking_other_hosts() {
        let pacing = NetPacing {
            tab_global_max: 4,
            user_global_max: 2,
            game_global_max: 2,
            global_stagger_ms: 0,
            tab_host_spacing_ms: 10,
            tab_host_jitter_ms: 0,
            user_host_spacing_ms: 10,
            user_host_jitter_ms: 0,
            max_bw_hold_ms: 100,
        };
        let g = Arc::new(NetGuard::with_test_pacing(0, 3, false, pacing));
        g.record_http_status("https://protected.example/a", 429, Some(1));

        // Another domain is completely unaffected (0ms wait).
        let t_other = Instant::now();
        let _other = g.acquire("https://clean.example/a", false, false).unwrap();
        assert!(t_other.elapsed() < Duration::from_millis(100));
        drop(_other);

        // Rate-limited domain waits out the 1s Retry-After cooldown and runs single-file during recovery.
        let t_cd = Instant::now();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            for i in 0..3 {
                let g = g.clone();
                let active = active.clone();
                let peak = peak.clone();
                s.spawn(move || {
                    let _p = g.acquire(&format!("https://protected.example/{i}"), false, false).unwrap();
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(35));
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(t_cd.elapsed() >= Duration::from_millis(900), "must honor 1s Retry-After cooldown");
        assert_eq!(peak.load(Ordering::SeqCst), 1, "recovery mode must serialize same-host concurrency to 1");

        // Three 200 responses clear recovery mode back to full host concurrency.
        for _ in 0..3 {
            g.record_http_status("https://protected.example/ok", 200, None);
        }
        let p1 = g.acquire("https://protected.example/r1", false, false).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        let p2 = g.acquire("https://protected.example/r2", false, false).unwrap();
        drop((p1, p2));
    }

    #[test]
    fn wire_bandwidth_budget_holds_parallel_bursts_but_never_stalls_sole_request() {
        let pacing = NetPacing {
            tab_global_max: 4,
            user_global_max: 2,
            game_global_max: 2,
            global_stagger_ms: 0,
            tab_host_spacing_ms: 0,
            tab_host_jitter_ms: 0,
            user_host_spacing_ms: 0,
            user_host_jitter_ms: 0,
            max_bw_hold_ms: 180,
        };
        // 10 Mbit/s = 1_250_000 bytes/sec budget.
        let g = Arc::new(NetGuard::with_test_pacing(10, 3, false, pacing));
        g.record_wire_bytes("https://media1.example/video.mp4", 2_000_000);

        // With 0 requests currently in flight, the first request enters immediately without stalling.
        let t0 = Instant::now();
        let p1 = g.acquire("https://media1.example/page", false, false).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50), "sole request must never stall on past wire bytes");

        // While p1 is in flight and wire bytes exceed 10 Mbit/s, a parallel second admission holds up to max_bw_hold_ms.
        let t1 = Instant::now();
        let p2 = g.acquire("https://media2.example/page", false, false).unwrap();
        assert!(t1.elapsed() >= Duration::from_millis(150), "parallel burst above budget must hold, got {:?}", t1.elapsed());
        drop((p1, p2));
    }
}
