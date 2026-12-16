//! Local fixture web shop for deterministic web scenarios.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};

const SHOP: &str = include_str!("shop.html");
static ORDERS: AtomicU64 = AtomicU64::new(1233);

const PRODUCTS: [(u32, &str, u32, &str); 6] = [
    (1, "Desk Lamp", 25, "lamp"),
    (2, "Floor Lamp", 60, "lamp"),
    (3, "Lamp Shade", 10, "lamp"),
    (4, "Office Chair", 120, "chair"),
    (5, "Bar Chair", 45, "chair"),
    (6, "Bookshelf", 80, "shelf"),
];

/// Start the shop on a free local port.
pub fn start() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind shop");
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || handle(c, port));
        }
    });
    port
}

fn handle(s: TcpStream, port: u16) {
    let Ok(mut w) = s.try_clone() else { return };
    let mut r = BufReader::new(s);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("/").to_string();
        let mut len = 0usize;
        let mut cookie = String::new();
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("cookie") {
                    cookie = v.trim().to_string();
                }
            }
        }
        let mut body = vec![0u8; len];
        if r.read_exact(&mut body).is_err() {
            return;
        }
        let (status, ctype, extra, out) = route(&method, &path, &cookie, port);
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nCache-Control: no-store\r\n\r\n",
            out.len()
        );
        if w.write_all(head.as_bytes()).and_then(|_| w.write_all(out.as_bytes())).is_err() {
            return;
        }
    }
}

fn route(method: &str, path: &str, cookie: &str, port: u16) -> (&'static str, &'static str, &'static str, String) {
    if path.starts_with("/api/products") {
        let q = path.split_once("q=").map(|(_, q)| q.split('&').next().unwrap_or("")).unwrap_or("");
        let q = q.replace("%20", " ").to_lowercase();
        let items: Vec<String> = PRODUCTS
            .iter()
            .filter(|(_, n, _, t)| q.is_empty() || n.to_lowercase().contains(&q) || t.contains(q.as_str()))
            .map(|(id, n, p, _)| format!("{{\"id\":{id},\"name\":\"{n}\",\"price\":{p}}}"))
            .collect();
        return ("200 OK", "application/json", "", format!("[{}]", items.join(",")));
    }
    if path.starts_with("/api/fail") {
        return ("500 Internal Server Error", "application/json", "", r#"{"error":"db down"}"#.to_string());
    }
    if method == "POST" && path.starts_with("/api/order") {
        let n = ORDERS.fetch_add(1, Ordering::SeqCst) + 1;
        return ("200 OK", "application/json", "", format!("{{\"order\":{n}}}"));
    }
    if path.starts_with("/layout") {
        let html = r#"<!doctype html><html><body style="margin:0;font:16px sans-serif">
<button style="position:absolute;left:20px;top:20px;width:100px;height:40px">Save</button>
<button style="position:absolute;left:70px;top:25px;width:100px;height:40px">Cancel</button>
<div style="position:absolute;left:20px;top:120px;width:36px;overflow:hidden;white-space:nowrap">Very long clipped label text</div>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/debug") {
        let html = r#"<!doctype html><html><body style="font:18px sans-serif;padding:24px">
<button id="boom" onclick="console.warn('SOFT_WARN'); console.error('SAVE_FAILED'); fetch('/api/fail'); setTimeout(() => { throw new Error('BOOM_UNCAUGHT'); }, 0); document.getElementById('st').textContent='TRIGGERED';">Trigger Error</button>
<div id="st">idle</div>
<input id="up" type="file" aria-label="Attachment" onchange="document.getElementById('fname').textContent='UPLOADED:' + (this.files[0] ? this.files[0].name : 'none')">
<div id="fname">none</div>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/oopif-inner") {
        let html = r#"<!doctype html><html><body style="margin:0;padding:12px;font:18px sans-serif">
<button id="ib" style="width:180px;height:44px" onclick="this.textContent='OOPIF_TRUSTED:' + event.isTrusted">CrossOriginBtn</button>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/oopif") {
        let html = format!(
            r#"<!doctype html><html><body style="margin:0;padding:20px;font:18px sans-serif">
<h1>Outer Page</h1>
<iframe src="http://localhost:{port}/oopif-inner" style="width:360px;height:120px;border:1px solid #999"></iframe>
</body></html>"#
        );
        return ("200 OK", "text/html; charset=utf-8", "", html);
    }
    if path.starts_with("/idb-login") {
        let html = r#"<!doctype html><html><head><title>IndexedDB Sign In</title></head><body style="font:24px sans-serif;padding:40px">
<div id="st">writing</div>
<script>
const r = indexedDB.open('cua_test_db', 1);
r.onupgradeneeded = () => r.result.createObjectStore('kv');
r.onsuccess = () => {
  const tx = r.result.transaction('kv', 'readwrite');
  tx.objectStore('kv').put('SECRET_TOKEN_42', 'token');
  tx.oncomplete = () => { document.getElementById('st').textContent = 'IDB_SAVED'; };
};
</script>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "Set-Cookie: idb_session=ok; Path=/; HttpOnly\r\n", html.to_string());
    }
    if path.starts_with("/idb-secret") {
        let authed = cookie.contains("idb_session=ok");
        let html = if authed {
            r#"<!doctype html><html><head><title>IndexedDB Verified</title></head><body style="background:#fff;color:#000;font:bold 40px sans-serif;padding:60px">
<div id="status">INDEXEDDB VERIFIED</div>
<div id="tok">loading</div>
<script>
const r = indexedDB.open('cua_test_db', 1);
r.onupgradeneeded = () => r.result.createObjectStore('kv');
r.onsuccess = () => {
  const tx = r.result.transaction('kv', 'readonly');
  const g = tx.objectStore('kv').get('token');
  g.onsuccess = () => { document.getElementById('tok').textContent = g.result || 'NO_IDB'; };
};
</script>
</body></html>"#
        } else {
            r#"<!doctype html><html><head><title>IndexedDB Denied</title></head><body style="background:#fff;color:#000;font:bold 40px sans-serif;padding:60px">
<div>IDB DENIED</div>
</body></html>"#
        };
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/admin-login") {
        let html = r#"<!doctype html><html><body style="font:28px sans-serif;padding:40px">
<script>localStorage.setItem('admin_role', 'SUPERADMIN');</script>
<h1>Admin Sign In Complete</h1>
<a href="/secret-admin">Open Admin</a>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "Set-Cookie: admin_session=ok; Path=/; HttpOnly\r\n", html.to_string());
    }
    if path.starts_with("/secret-admin") {
        let authed = cookie.contains("admin_session=ok");
        let html = if authed {
            r#"<!doctype html><html><body style="background:#fff;color:#000;font:bold 40px sans-serif;padding:60px">
<div id="status">ADMIN VERIFIED</div>
<div id="role"></div>
<script>document.getElementById('role').textContent = localStorage.getItem('admin_role') || 'NO_ROLE';</script>
</body></html>"#
        } else {
            r#"<!doctype html><html><body style="background:#fff;color:#000;font:bold 40px sans-serif;padding:60px">
<div>ACCESS DENIED</div>
</body></html>"#
        };
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/stealth") {
        let html = r#"<!doctype html><html><head><title>Stealth Probe</title></head><body>
<div id="probe">running</div>
<button id="logbtn" onclick="console.warn('MANUAL_CONSOLE_OK'); document.getElementById('clicked').textContent='YES'">Log</button>
<div id="clicked">no</div>
<script>
let runtimeTrapFired = false;
const err = new Error();
Object.defineProperty(err, 'stack', { get() { runtimeTrapFired = true; return ''; } });
console.debug(err);
const wd = navigator.webdriver === true;
const ua = navigator.userAgent || '';
const headlessUa = ua.includes('HeadlessChrome');
const brands = (navigator.userAgentData && navigator.userAgentData.brands) ? navigator.userAgentData.brands.map(b => b.brand).join(',') : '';
const headlessBrand = brands.includes('HeadlessChrome');
document.getElementById('probe').textContent =
  'RUNTIME_TRAP=' + runtimeTrapFired +
  ' WEBDRIVER=' + wd +
  ' HEADLESS_UA=' + headlessUa +
  ' HEADLESS_BRAND=' + headlessBrand;
</script></body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "", html.to_string());
    }
    if path.starts_with("/asset/banner.svg") {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><rect width="40" height="40" fill="#2563eb"/></svg>"##;
        return ("200 OK", "image/svg+xml", "", svg.to_string());
    }
    if path.starts_with("/api/mockable") {
        return ("200 OK", "application/json", "", r#"{"source":"real"}"#.to_string());
    }
    if path.starts_with("/api/cookies") {
        let safe = cookie.replace('"', "\\\"");
        return ("200 OK", "application/json", "", format!(r#"{{"cookie":"{safe}"}}"#));
    }
    if path.starts_with("/net-test") {
        let html = r#"<!doctype html><html><head><title>Net Test</title></head><body>
<img id="img" src="/asset/banner.svg" onload="document.getElementById('imgst').textContent='IMG_LOADED'" onerror="document.getElementById('imgst').textContent='IMG_BLOCKED'">
<div id="imgst">pending</div>
<button id="fetchbtn" onclick="fetch('/api/mockable').then(r=>r.text()).then(t=>document.getElementById('res').textContent='FETCH:'+t)">Fetch Mockable</button>
<div id="res">idle</div>
<button id="ckbtn" onclick="fetch('/api/cookies').then(r=>r.text()).then(t=>document.getElementById('ck').textContent='CK:'+t)">Check Cookies</button>
<div id="ck">idle</div>
</body></html>"#;
        return ("200 OK", "text/html; charset=utf-8", "Set-Cookie: seed_ck=hello; Path=/\r\n", html.to_string());
    }
    ("200 OK", "text/html; charset=utf-8", "", SHOP.to_string())
}
