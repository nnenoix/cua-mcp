# cua-mcp

**Single-binary background computer-use and stealth browser-use MCP server for Windows 11 and Linux (Beta).**

Built in Rust with zero runtime dependencies (no Node.js, no Python, no VM). Plug it into **Claude Code**, **Codex**, **Cursor**, **Antigravity**, or any MCP client over `stdio` or Streamable HTTP to drive Chrome/Edge tabs, Electron/CEF apps, Win32/WPF/Qt/WinUI or X11/Xvfb desktop apps, network interception, and local vision/OCR in parallel — **without stealing your keyboard focus or mouse cursor**.

![cua-mcp v0.4.0 demo](assets/demo.gif)

## Benchmarks (v0.4.0, measured)

| Metric | `cua-mcp` v0.4.0 (Win11 parked) | `cua-mcp` v0.4.0 (Linux WSL2) | Typical Browser/Desktop MCP |
| :--- | :--- | :--- | :--- |
| MCP tool schema | **6 flat tools · 5,213 B (~1,738 tok)** | **6 flat tools · 5,213 B (~1,738 tok)** | 25–30+ tools (~15–20k tok) |
| 20-step shop checkout (`cua-bench web`) | **5 calls · 2,219 tok total · 4.9 s** | **5 calls · 2,219 tok total · 4.5 s** | 15–25 calls · 40–100k+ tok |
| `observe` delta latency (`n=100`) | **p50 1.26 ms · p95 1.51 ms** | **p50 1.92 ms · p95 2.28 ms** | 150–800 ms (full AX / PNG) |
| `act` step latency (`n=50`) | **p50 2.56 ms · p95 3.08 ms** | **p50 3.79 ms · p95 3.98 ms** | 100–500 ms per single action |
| Hidden desktop `observe` (`n=50`) | **p50 0.19 ms · p95 0.25 ms** | Xvfb/X11 isolated | Steals foreground window |
| Focus / mouse interference | **0 violations (FocusWatchdog)** | **0 violations (private Xvfb)** | Hijacks cursor & focus |
| Local ONNX UI detect (`ui-detector.onnx`, CPU) | **p50 22 ms · p95 25 ms · 0 B VRAM** | INT8 CPU · 0 B VRAM | Cloud VLM round-trip |
| Idle memory / VRAM | **35.0 MB WS (7.9 MB priv) · 0 B VRAM** | **7.7 MB RSS · 0 B VRAM** | 150–400 MB Node/Python |
| 1,000-call concurrency & crash recovery | **992/992 ok (34 s) · 8/8 crash recovery · 0 leaks** | **200/200 ok · 0 FD leak** | Drops session on crash |
| Default stealth (`cua-bench stealth`) | **Lazy `Runtime.enable` · `RUNTIME_TRAP=false`** | **Lazy `Runtime.enable` · `RUNTIME_TRAP=false`** | Eager `Runtime.enable` |

## Why cua-mcp

Most computer-use setups either stream full-screen screenshots and hijack your physical cursor, or wrap Playwright with 25+ MCP tools that burn tens of thousands of tokens on schemas and full DOM dumps while firing CDP detection traps. `cua-mcp` ships as one native Rust binary:

- **Zero focus steal on Windows 11 & Linux**: on Windows, agent browsers live on an invisible desktop (`cua-web-<pid>`) and desktop apps run on a hidden desktop (`isolate: desktop`) or real-input Windows Child Session (`isolate: child`) with hardware GPU capture; on Linux, both `chrome_mode: "parked"` and isolated desktop targets run inside private `Xvfb` + `dbus-daemon` displays via pure-Rust `x11rb` (`XTest` input + `GetImage` capture, working even under read-only `/tmp/.X11-unix` in WSLg via abstract Unix sockets).
- **6 flat MCP tools (~1.7k tokens total schema)**: no `oneOf`/`anyOf`/`$ref`, delta-diff DOM/UIA snapshots (`observe` p95 < 2 ms), structured DOM extraction (`observe mode="parse"`), and 5–15 batched actions per `act` call with inline `expect`, `if_text`, `repeat`/`until`, and `read` checks.
- **Stealth CDP by default & real Chrome with your cookies**: both agent tabs (`t*`) and live user Chrome tabs (`u*`) keep `Runtime.enable` lazy by default (no `Error.stack` serialization trap; `observe mode=console` activates `Runtime.enable` lazily on demand), execute in an anonymous isolated world (`worldName: ""`), strip `HeadlessChrome` from UA + Client Hints, and tunnel live Chrome CDP over the bundled MV3 Native Messaging extension (`v0.3.10`) with zero open TCP ports, zero "Allow" dialogs, and automatic `chrome.debugger` detach on idle.
- **Network interception, mocking & cookie control**: `net` supports `block` (abort resource types like `image`/`font`/`media`/`stylesheet` or URL globs via non-blocking CDP `Fetch.enable`), `mock` (return custom status/headers/body stubs), `cookies` (`list`/`set`/`delete`/`clear`, gated by consent on non-local live User Chrome tabs), response body/JSON-path inspection (`net get filter="json:data.items.0"`), and in-tab `fetch`.
- **Flight Recorder & built-in observability**: `cua-mcp trace [--last N] [--out trace.html]` builds a self-contained searchable dark-mode HTML timeline from redacted `logs/tools.jsonl` (with engine vs app-wait waterfall bars, KPI summary, and error filters), alongside 8 MB auto-rotated logs, `cua-mcp logs`, `cua-mcp doctor`, and zero-downtime `cua-mcp restart`.
- **Local Vision, CAPTCHA aids & Zero-Token Skills**: WinRT OCR on Windows / `tesseract` (`eng+rus`) on Linux, connected-component `boxes`, pure-Rust WebP/JPEG `crop`, local ONNX UI detection (`ui-detector.onnx` INT8 CPU 0-VRAM with 4K/5K SAHI tiling in a 20 s auto-unloading helper), ruled/Set-of-Mark CAPTCHA crops with biometric slider drag physics (once explicitly allowed for the session), and JSON `skill` replay at 0 tokens per step.

## Quick Start (Windows 11)

Download `cua-mcp-v0.4.0-windows-x86_64.zip` from [Releases](https://github.com/nnenoix/cua-mcp/releases), or build from source (Rust 1.85+, edition 2024):

```powershell
cargo build --release --workspace
$bin = "$env:LOCALAPPDATA\cua-mcp\bin"
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item target\release\cua-mcp.exe $bin\
Copy-Item target\release\cua_vfocus.dll $bin\   # optional: only for opt-in target vfocus
```

Install the silent MV3 Chrome/Edge bridge (recommended so agents can use your live logged-in Chrome tabs without opening port 9222 or clicking "Allow remote debugging"):

```powershell
& "$env:LOCALAPPDATA\cua-mcp\bin\cua-mcp.exe" extension install
```

Then open `chrome://extensions` (or `edge://extensions`), enable **Developer mode**, click **Load unpacked**, and select `%LOCALAPPDATA%\cua-mcp\extension`. Verify setup with:

```powershell
& "$env:LOCALAPPDATA\cua-mcp\bin\cua-mcp.exe" doctor
```

### Connect an MCP Client

Clients run `cua-mcp.exe stdio`, a lightweight proxy sharing one detached `master` process across all your editors/CLIs (surviving chat restarts and auto-reconnecting across `cua-mcp restart`).

**Claude Code**

```powershell
claude mcp add -s user cua -- "$env:LOCALAPPDATA\cua-mcp\bin\cua-mcp.exe" stdio
```

**Codex (`~/.codex/config.toml`)**

```toml
[mcp_servers.cua]
command = 'C:\Users\<you>\AppData\Local\cua-mcp\bin\cua-mcp.exe'
args = ["stdio"]
```

**Cursor / Antigravity / Claude Desktop (`mcp_config.json`)**

```json
{
  "mcpServers": {
    "cua": {
      "command": "C:\\Users\\<you>\\AppData\\Local\\cua-mcp\\bin\\cua-mcp.exe",
      "args": ["stdio"]
    }
  }
}
```

**Streamable HTTP**: run `cua-mcp token` to get the loopback URL (`http://127.0.0.1:47821/mcp`) and Bearer token.

## Quick Start (Linux — Beta, x86_64 / arm64)

> **Beta status**: verified end-to-end on Ubuntu 24.04 (WSL2) across Chrome `headless`/`parked`, MV3 Native Messaging manifests, isolated X11/Xvfb GUI apps, `tesseract` OCR, network interception, and local ONNX `vision detect`. Native control/PipeWire capture of already-running Wayland-only host windows outside `Xvfb` is not yet implemented.

Download `cua-mcp-v0.4.0-linux-x86_64.tar.gz` from [Releases](https://github.com/nnenoix/cua-mcp/releases), or build from source (requires Rust 1.85+, Chrome/Chromium, `xvfb` for parked/isolated GUI, and optionally `tesseract-ocr` + `libonnxruntime.so` + `~/.local/share/cua-mcp/models/ui-detector.onnx`):

```bash
cargo build --release --bin cua-mcp
install -Dm755 target/release/cua-mcp ~/.local/bin/cua-mcp
cua-mcp extension install
cua-mcp doctor
```

Linux transport uses user-only `0700`/`0600` Unix domain sockets under `$XDG_RUNTIME_DIR/cua-mcp/*.sock` with `flock` ownership and `SO_PEERCRED` same-UID verification; saved passwords in `~/.local/share/cua-mcp/passwords.json` are encrypted with `ChaCha20Poly1305` (`0600` key file).

## The 6 Tools

| Tool | Purpose |
| :--- | :--- |
| `target` | `list`, `open_url` (`url` or batch `urls[]`, `browser: "user"`, `read: true`), `launch` / `isolate` (`app` or batch `apps[]` up to 8, `desktop` or `child`, or promote existing target), `close` (`target_id` or `target_ids[]`), `resize`, `user`, `attach_cdp` (local Electron/CEF apps), `allow_captcha`, `vfocus` / `vfocus_detach` |
| `observe` | Compact interactive tree (`[12] btn "Save"`) for one `target_id` or up to 12 parallel `target_ids[]` across main DOM, cross-origin OOPIF & same-site iframes, closed Shadow DOM, Flutter Web semantics, and zero-screenshot pixel grounding on `<canvas>`/DirectX/OpenGL apps with `rev` tokens, delta diffs, and inline `errors:` / `downloads:`; `mode="parse"` for structured JSON extraction; `mode="styles"` for computed styles/fonts; `mode="layout"` for overlap/overflow audits; `mode="console"` to lazily enable `Runtime.enable` and read full console + network errors |
| `act` | Batched steps (single target or multi-target via per-step `target_id` + `parallel: true`) with single-turn control flow (`if_text`, `if_not_text`, `optional`, `repeat` + `until`, `timeout_ms: 0` zero-settle): `click`, `dblclick`, `rclick`, `mclick`, `hover`, `drag`, `mouse_down`, `mouse_up`, `type`, `key`, `key_down`, `key_up`, `scroll`, `select`, `navigate` (`url`/`back`/`forward`/`reload`), `wait_for`, `assert`, `read`, `parse`, `eval`, `clipboard`. Full 104+ keyboard, 5-button mouse, headless file-chooser interception (`paste_file`/`drop_file`/OS chooser), and inline CAPTCHA Set-of-Mark / ruled crops |
| `vision` | Clipped `crop` (WebP or direct CDP JPEG, `max_side=256..1920`), `ocr` (WinRT OCR on Windows / `tesseract` on Linux), `boxes` (connected-component detector), and `detect` (DETR/YOLO ONNX via ONNX Runtime C API `INT8` 0-VRAM CPU + automatic 4K/5K tiling in a 20 s auto-unloading helper). Cached per frame pixel hash |
| `net` | Tab network history (`list`, `get` with `json:` path extraction, search, and SSE/WebSocket capture), in-tab `fetch` with tab cookies (allowlisted, elicitation for non-GET), `block` (abort resource types or URL globs via CDP `Fetch.enable`), `mock` (intercept and return custom status/headers/body stubs), `cookies` (`list`/`set`/`delete`/`clear`, consent-gated on non-local live User Chrome tabs), and `downloads` |
| `skill` | Record and replay multi-target workflows by stable locators at 0 tokens per step, with `{{var}}` substitution from `read`/`clipboard`, `if_text`/`if_not_text` guards, `optional` steps, `parallel` group fan-out, and `action="goto"` shortest learned route BFS |

Target ID prefixes: `t*` agent Chrome tab, `u*` user Chrome/Edge tab, `w*` desktop window, `s*` isolated desktop/child window, `c*` local Electron/CEF CDP window.

### Extracting structured data

On `t*`, `u*` and `c*`, `observe` with `mode="parse"` reads the current DOM in the anonymous isolated world without changing scroll position or requiring page JS evaluation permission:

```json
{"target_id":"t1","mode":"parse","find":"article | id=@data-id, name=h2, url=a@href, price=.price, when=time@datetime"}
```

Omit `find` for a structured overview (URL, title, metadata, JSON-LD, embedded JSON, microdata, tables, items, links), or pass `meta`, `json`, `links:<q>`, `media:<q>`, `tables:<sel>`, `items`, or any CSS selector with optional `| col=sel@attr` projection. For virtualized feeds, run `act` with `op="parse"` and `repeat` + `key="up"|"down"` + `until` to scroll and deduplicate rows in a single call.

For captured API payloads, use `net` with `{"target_id":"t1","action":"get","n":7,"filter":"json:data.items.0"}`.

### Network blocking, mocking & cookies

```json
{"target_id":"t1","action":"block","filter":"image,font,media"}
{"target_id":"t1","action":"mock","url":"*/api/pricing*","n":200,"body":"{\"plan\":\"pro\"}"}
{"target_id":"t1","action":"cookies","filter":"set","headers":"{\"session\":\"abc\"}"}
```

Pass `filter="list"` to inspect active rules or `filter="clear"` to remove them and disable CDP `Fetch` interception. Cookie values and mock payloads are automatically redacted from `logs/tools.jsonl` and `cua-mcp trace` output.

## Browser Modes & Stealth

- **Lazy `Runtime.enable` & anonymous isolated world by default**: both agent tabs (`t*`) and user Chrome tabs (`u*`) run without calling `Runtime.enable` during attach or navigation (including OOPIF subframes) and install the DOM helper in an anonymous isolated world (`worldName: ""`). Anti-bot `Error.stack` / `console.debug` CDP traps do not fire (`cua-bench stealth`). Calling `observe mode="console"` activates `Runtime.enable` lazily for that tab when full JS console history is needed.
- **User Chrome/Edge (`browser: "user"`, `u*`)**: prioritizes the MV3 Native Messaging CDP bridge (`extension install`, v0.3.10), falling back to `DevToolsActivePort` if the extension is not loaded. Opens inactive background tabs (`active: false`) inside a collapsed task-named tab group, closes agent-opened tabs on session exit, shares real cookies/IndexedDB/extensions, pipelines curved pointer glide & drag via `Cua.mouseBatch`, tracks `chrome.downloads`, injects no DOM overlay by default (`page_overlay: false`), and auto-detaches `chrome.debugger` on idle (`bridge_detach_secs`, default `60`) while archiving network/console history.
- **Agent Chrome (`t*`)**: launches Chrome/Edge with a dedicated profile, `--disable-blink-features=AutomationControlled`, clean `HeadlessChrome`-free UA + Client Hints, and pre-populated `Local State` (`password_manager.os_password_blank`) so Chromium never triggers Windows Event 4625 empty-password logon lockouts. In `parked` mode (default on Windows), windows live on an invisible desktop `cua-web-<pid>`. Run `cua-mcp browser login [url]` once to sign in visibly to the persistent agent profile.

## Windows 11 Isolation

- **Hidden Desktop (`isolate: "desktop"`, default)**: zero setup, runs apps on a hidden desktop inside your session, auto-isolates single-instance app profiles (VS Code, Chrome, Telegram, Discord, Claude, etc.) when another copy is already running, and cleans up the entire process tree via a Windows Job Object on exit.
- **Child Session (`isolate: "child"`)**: full isolated Windows session with real `SendInput` (hotkeys, drag/hover, custom controls, UWP/Store apps, OpenGL/DirectX/WGC capture, isolated clipboard) that auto-logs off after `child_idle_secs` (default 300 s). Enable once with `cua-mcp child enable`; suppress duplicate Explorer startup entries and logon scheduled tasks automatically.
- **Sharing your mouse & opt-in `vfocus`**: before an agent click on a user-desktop window, `cua-mcp` checks mouse buttons and cursor velocity every 2 ms (at most 220 ms, no hooks) and yields while you click or drag. For stubborn unprotected windows, opt-in `cua_vfocus.dll` virtualizes `GetCursorPos`/`GetMessagePos`/`SetCapture` (never injected while a game or anti-cheat runs).
- **Zero-config Electron/CEF CDP & Game Protection**: apps launched with `cua-mcp`'s throwaway profile automatically expose loopback `--remote-debugging-port=0` for `target attach_cdp` (`c*`). Transparent HUD auto-hides and background workers/bandwidth auto-cap whenever a fullscreen app or listed game (`dota2.exe`, `cs2.exe`) runs.

## CLI Reference

```powershell
cua-mcp doctor                                 # check OS setup, Chrome, MV3 bridge, master, isolation, ONNX, logs
cua-mcp trace [--last N] [--out trace.html]    # generate self-contained HTML Flight Recorder from logs/tools.jsonl
cua-mcp logs [--tail N] [--errors] [--slow MS] # inspect structured JSONL tool traces + p50/p95/max latency
cua-mcp restart                                # graceful zero-downtime master restart (live MCP proxies auto-reconnect)
cua-mcp extension install [--id <ext_id>]      # write MV3 extension + register Chrome/Edge Native Messaging host
cua-mcp browser login [url]                    # open persistent agent Chrome profile visibly for one-time sign-in
cua-mcp child status | enable | login | forget | gpu-status | gpu-enable
cua-mcp auth list | allow <host> | remove <host>
cua-mcp upload list | allow <dir> | remove <dir>
cua-mcp net list | allow <host> | remove <host>
cua-mcp captcha list | allow [session_id] | revoke [session_id]
cua-mcp workers [1..12]                        # show or live-update workers_limit in config.json (hot-reloaded within 2s)
cua-mcp cdp                                    # discover local loopback Electron/CEF CDP endpoints
cua-mcp token                                  # print Streamable HTTP URL and Bearer token
```

## Configuration

Optional `%LOCALAPPDATA%\cua-mcp\config.json` (Windows) or `~/.local/share/cua-mcp/config.json` (Linux), overridable via `CUA_*` env vars:

| Field | Default | Description |
| :--- | :--- | :--- |
| `chrome_mode` | `"parked"` | `"parked"` (invisible desktop / private Xvfb) or `"headless"` |
| `chrome_path` | auto | Explicit Chrome/Edge executable path |
| `isolate` | `"desktop"` | Default isolation backend: `"desktop"` or `"child"` |
| `launch_isolated` | `true` | Route `target launch` into isolation by default |
| `workers_limit` | `2` | Concurrent worker lanes (`1..=12`, `CUA_WORKERS_LIMIT`; auto-capped to `2` while games/fullscreen run) |
| `net_max_mbps` | `50` | External download budget in Mbit/s (`0` = unlimited; `25` while a game runs) |
| `host_burst_limit` | `3` | Max concurrent external navigations/fetches per host (`<=2` on `browser: "user"`, with `429`/`Retry-After` backoff) |
| `child_idle_secs` | `300` | Auto log-off idle child session (`0` = never) |
| `bridge_detach_secs` | `60` | Auto-detach `chrome.debugger` on idle MV3 tabs (`0` = never) |
| `stealth` | `false` | Also enable curved pointer glide on agent Chrome `t*` (lazy `Runtime.enable` & anonymous world are always on by default) |
| `page_overlay` | `false` | Opt-in in-page `[data-cua-overlay]` visual badge/cursor on `u*` tabs (`CUA_PAGE_OVERLAY`) |
| `net_allowlist` | `[]` | Extra domains allowed for `net` (suffix match); `net_same_origin` defaults to `true` |
| `net_write_allowlist` | `[]` | Domains allowed for non-GET `net fetch` and non-local `u*` cookies without elicitation (`cua-mcp net allow`) |
| `upload_allowlist` | `[]` | Local directories/files allowed for file uploads without elicitation (`cua-mcp upload allow`) |
| `auth_allowlist` | `[]` | Domains allowed for password entry/generation without elicitation |
| `eval_allowlist` | `[]` | Domains allowed for `act op="eval"` without elicitation (`CUA_EVAL_ALLOW`) |
| `games` | `["dota2.exe","cs2.exe"]` | Games that hide HUD, block user-desktop launches, and cap workers/bandwidth |
| `http_port` | `47821` | Streamable HTTP loopback port (`0` disables HTTP) |

## Security & Privacy

- **Pipe & HTTP isolation**: Windows named pipes (`\\.\pipe\cua-mcp`, `\\.\pipe\cua-mcp-bridge`) use `FILE_FLAG_FIRST_PIPE_INSTANCE` and a user-SID DACL; Linux Unix sockets (`$XDG_RUNTIME_DIR/cua-mcp/*.sock`, `0700`/`0600`) enforce `flock` and `SO_PEERCRED` same-UID + exe verification. HTTP binds only `127.0.0.1`, requires a user-only Bearer token, and validates `Host`/`Origin`.
- **Explicit consent boundaries**: non-GET `net fetch`, cookie access on non-local live User Chrome (`u*`) tabs, local file uploads (blocked from credential/browser profile directories and UNC paths), `act op="eval"` on live sites, password entry outside `auth_allowlist`, and CAPTCHA interaction require explicit user authorization.
- **Stored secrets & privacy-safe tracing**: saved site passwords are encrypted with DPAPI (Windows) / `ChaCha20Poly1305` (Linux). `logs/tools.jsonl` and `master.log` auto-rotate at 8 MB and redact typed text, passwords, query strings, request headers/bodies, cookies, mocks, parsed/text summaries, and raw base64 images — so `cua-mcp trace` exports are safe to share.
- **Process safety**: agent Chrome drops elevation even if the master runs elevated; `vfocus` enforces an immutable denylist blocking games, Steam, anti-cheat services/modules, PPL, AppContainer, elevated processes, and core Windows processes.

## Testing & Benchmarks

```powershell
cargo clippy --workspace --lib --bins --tests -j 2 -- -D warnings
cargo test --workspace --lib -j 2 -- --test-threads=2
node tests/web-agent.test.js
.\bench\run-all.ps1   # runs Win11 + WSL2 profiles
```

`cua-bench` provides 6 cross-platform profiles:

- `core` — multi-client proxy sharing, flat schema budget (`<= 5,400 B`), Streamable HTTP auth/Origin/Host security (16 checks)
- `web [parked|headless]` — 20-step shop checkout (tokens, latency, FocusWatchdog, Event 4625 lockout check) + dialogs, leases, skills, `net list/get/fetch/block/mock/cookies`, `cua-mcp trace`, file uploads, layout audit, OOPIF iframes (40 checks Win11 / 36 Linux)
- `stealth` — verifies lazy `Runtime.enable` (`Error.stack` trap), `navigator.webdriver`, Client Hints, and on-demand `observe mode=console` (4 checks)
- `desktop` — Win11 hidden-desktop isolation, UIA, and Win32/Qt popup menus with FocusWatchdog (16 checks)
- `vision` / `detect` — WebP/JPEG crops, OCR, CV boxes, WGC zero-VRAM helper, and real `ui-detector.onnx` INT8 CPU inference (22 + 10 checks Win11 / 2 Linux)
- `stress` — concurrent load, crash recovery, handle/FD/RAM/VRAM leak checks (18 checks Win11 / 3 Linux)

## License

[MIT](LICENSE)
