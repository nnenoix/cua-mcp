# cua-mcp

**Single-binary background computer-use and stealth browser-use MCP server for Windows 11 and Linux (Beta).**

Built in Rust with zero runtime dependencies (no Node.js, no Python, no VM). Plug it into **Claude Code**, **Codex**, **Cursor**, **Antigravity**, or any MCP client over `stdio` or Streamable HTTP to drive Chrome/Edge tabs, Electron/CEF apps, Win32/WPF/Qt/WinUI or X11/Xvfb desktop apps, and local vision/OCR in parallel — **without stealing your keyboard focus or mouse cursor**.

## Why cua-mcp

Most computer-use agents on Windows either take full-screen screenshots and hijack your physical cursor (Codex/Claude desktop loops) or only drive a detectable fresh Chromium instance with 25+ MCP tools (Playwright MCP). `cua-mcp` combines everything into one compact native binary (~35 MB RAM idle):

- **Zero focus steal on Windows 11 & Linux**: on Windows, agent browsers live on an invisible desktop (`cua-web-<pid>`) and desktop apps run on a hidden desktop (`isolate: desktop`) or real-input Windows Child Session (`isolate: child`) with hardware GPU capture; on Linux, both `chrome_mode: "parked"` and isolated desktop targets (`isolate: desktop`/`child`) run inside dedicated private `Xvfb` + `dbus-daemon` displays via pure-Rust `x11rb` (`XTest` input + `GetImage` capture, working even under read-only `/tmp/.X11-unix` in WSLg via abstract Unix sockets), while live Chrome tabs run in inactive background tabs via the MV3 Native Messaging CDP bridge.
- **6 flat MCP tools (~1.7k tokens total schema)**: no `oneOf`/`anyOf`/`$ref`, delta-diff DOM/UIA snapshots (`observe` p95 < 1 ms), and 5–15 batched actions per `act` call with inline `expect` / `read` checks.
- **Real Chrome with your cookies, zero open ports, zero "Allow" dialogs**: the bundled MV3 extension tunnels full CDP over Chrome Native Messaging (`\\.\pipe\cua-mcp-bridge` locked to your Windows SID). Lazy `Runtime.enable`, `--disable-blink-features=AutomationControlled`, curved pointer glide, and automatic `chrome.debugger` detach on idle.
- **Fast CAPTCHA handling**: once explicitly granted for a live session, clicking a CAPTCHA checkbox or Verify settles network/animation/canvas readiness across reCAPTCHA, hCaptcha, Cloudflare Turnstile, and DOM-modal slider/puzzle/rotate widgets, auto-attaching a compact (~8–22 KB JPEG) Set-of-Mark crop with `[id]` on tile grids or an outer target-pixel coordinate ruler + advisory 1D Sobel `gap_x` puzzle-slot hint on canvas/slider challenges, paired with biometric minimum-jerk overshoot/pullback `drag` physics on CAPTCHA drags (while normal UI drags remain exact with zero overshoot).
- **Local Vision, Network & Zero-Token Skills**: WinRT OCR on Windows / `tesseract` (`eng+rus` single-pass LSTM) on Linux, connected-component boxes, pure-Rust WebP/JPEG encoding, local ONNX UI detection (`ui-detector.onnx` DETR/YOLO with dynamic-shape letterbox + automatic overlapping 4K/5K SAHI tiling — cross-platform dynamic `onnxruntime.dll` / `libonnxruntime.so` C API for 0-VRAM `INT8` CPU inference in ~8–19 ms on windows/tabs and ~77 ms on 4K/5K displays, plus Windows ML DirectML fallback, in a 20 s auto-unloading helper so the master holds 0 VRAM/RAM idle), in-tab `net fetch` with live cookies, and JSON `skill` replay at 0 tokens per step. WGC captures run in a reusable helper process (one D3D device, exits after 15 s idle or 50 captures), so the master never holds GPU memory.
- **Fast internals & adaptive multitasking**: configurable `workers_limit` (`1..=12`, default `2`, automatically capped to `2` during active games/fullscreen), slot-yielding during `wait_for >= 200 ms`, `target launch`, batch `open_url`/`close`, and `parallel` multi-target `skill` groups, plus a dedicated `child_lane` lock so concurrent Child Session apps serialize cleanly without blocking web tabs or hidden-desktop targets; isolated targets hash pixel-wait frames and settle actions inside their agent (one pipe round trip, a 64-bit hash instead of a PNG); a desktop window that changed re-reads only its changed child windows through UI Automation.
- **Built-in observability**: 8 MB runtime-rotated logs, secret-redacted structured JSONL traces (`tools.jsonl`), `cua-mcp logs`, `cua-mcp doctor`, and zero-downtime hot-restart (`cua-mcp restart` with transparent proxy reconnect).

## Quick Start (Windows 11)

Requires Rust 1.85+ (edition 2024) and Chrome or Edge.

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

Then open `chrome://extensions` (or `edge://extensions`), enable **Developer mode**, click **Load unpacked**, and select `%LOCALAPPDATA%\cua-mcp\extension`. Verify everything with:

```powershell
& "$env:LOCALAPPDATA\cua-mcp\bin\cua-mcp.exe" doctor
```

### Connect an MCP Client

Clients run `cua-mcp.exe stdio`, which is a lightweight proxy that spawns and shares one detached `master` process across all your editors/CLIs (surviving chat restarts and auto-reconnecting across `cua-mcp restart`).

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

> **Beta status**: verified end-to-end on Ubuntu 24.04 (WSL2) across Chrome `parked`/`headless`, MV3 Native Messaging manifests, isolated X11/Xvfb GUI apps, `tesseract` OCR, and local ONNX `vision detect`. Native capture/control of already-running Wayland-only host windows outside `Xvfb` (XDG Desktop Portal / PipeWire) is not yet implemented.

Requires Rust 1.85+ (edition 2024), Chrome/Chromium, `xvfb` (for `parked` browser mode and `target isolate` desktop apps), and optionally `tesseract-ocr` (+ `tesseract-ocr-rus` for Cyrillic) for `vision ocr` and `libonnxruntime.so` (in `~/.local/share/cua-mcp/lib/` or system path) + `~/.local/share/cua-mcp/models/ui-detector.onnx` for `vision detect`.

```bash
cargo build --release --bin cua-mcp
install -Dm755 target/release/cua-mcp ~/.local/bin/cua-mcp
cua-mcp extension install   # writes ~/.config/{google-chrome,chromium,microsoft-edge,BraveSoftware/Brave-Browser}/NativeMessagingHosts/
cua-mcp doctor
```

Linux transport uses user-only `0700`/`0600` Unix domain sockets under `$XDG_RUNTIME_DIR/cua-mcp/*.sock` with `flock` ownership and `SO_PEERCRED` same-UID verification; saved passwords in `~/.local/share/cua-mcp/passwords.json` are encrypted with `ChaCha20Poly1305` (`0600` key file). Isolated GUI launches force `DISPLAY=:N`, `XDG_SESSION_TYPE=x11`, `GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb`, `SDL_VIDEODRIVER=x11`, and `ELECTRON_OZONE_PLATFORM_HINT=x11` so GTK/Qt/Electron/SDL apps run invisibly inside private `Xvfb` even on Wayland hosts. Note: native control/PipeWire capture of already-running Wayland-only host windows outside `Xvfb` is not yet implemented — browser (`parked`/`headless`), MV3 bridge, Electron/CEF CDP, OCR/boxes/crop/ONNX `detect`, and isolated X11/Xvfb desktop apps work on both bare-metal Linux and WSL2.

## The 6 Tools

| Tool | Purpose |
| :--- | :--- |
| `target` | `list`, `open_url` (`url` or batch `urls[]`, `browser: "user"`, `read: true`), `launch` / `isolate` (`app` or batch `apps[]` up to 8, `desktop` or `child`, or promote existing target), `close` (`target_id` or `target_ids[]`), `resize`, `user`, `attach_cdp` (local Electron/CEF apps like Steam or VS Code), `allow_captcha`, `vfocus` / `vfocus_detach` |
| `observe` | Compact interactive tree (`[12] btn "Save"`) for one `target_id` or up to 12 parallel `target_ids[]` across main DOM, cross-origin OOPIF & same-site iframes, closed Shadow DOM, awakened Flutter Web semantics, and zero-screenshot OCR+CV pixel grounding (`pixel labels` / `pixel boxes` with unchanged-frame deduplication) on `<canvas>`/OpenGL/DirectX apps with `rev` tokens, delta diffs, and inline `errors:` / `downloads:`; `mode=console` for full console/network log; `mode=layout` for overlap/overflow audits without screenshots |
| `act` | Batched steps (single target or multi-target via per-step `target_id` + `parallel: true` concurrent fan-out) with single-turn control flow (`if_text`, `if_not_text`, `optional`, `repeat` + `until`, `timeout_ms: 0` zero-settle): `click`, `dblclick`, `rclick`, `mclick`, `hover`, `drag`, `mouse_down`, `mouse_up`, `type`, `key`, `key_down`, `key_up`, `scroll`, `select`, `navigate` (`url`/`back`/`forward`/`reload`), `wait_for`, `assert`, `read`, `clipboard`. Full 104+ keyboard, 5-button mouse, headless file-chooser interception (`paste_file`/`drop_file`/OS chooser), and inline CAPTCHA Set-of-Mark / ruled crops |
| `vision` | Clipped `crop` (WebP with 32 KB JPEG fallback), `ocr` (WinRT OCR on Windows / `tesseract` on Linux), `boxes` (connected-component detector), and `detect` (DETR/YOLO ONNX via cross-platform ONNX Runtime C API `INT8` 0-VRAM CPU + automatic 4K/5K tiling, or Windows ML fallback, in a 20 s auto-unloading helper). Cached per frame pixel hash |
| `net` | Tab network history (`list`, `get` including SSE/streaming chunks), in-tab `fetch` with tab cookies (allowlisted, MCP elicitation for non-GET), and `downloads` |
| `skill` | Record and replay multi-target workflows by stable locators at 0 tokens per step, with `{{var}}` substitution from `read`/`clipboard`, `if_text`/`if_not_text` guards, `optional` steps, and `parallel` group fan-out across distinct targets; `action="goto"` walks the shortest learned click route to a screen (BFS over the UI graph learned during `act`), skips commit-like buttons, and forgets a learned step whose element is gone |

Target ID prefixes: `t*` agent Chrome tab, `u*` user Chrome/Edge tab, `w*` desktop window, `s*` isolated desktop/child window, `c*` local Electron/CEF CDP window.

## Browser Modes & Stealth

- **User Chrome/Edge (`browser: "user"`, `u*`)**: prioritizes the MV3 Native Messaging CDP bridge (`extension install`, v0.3.8), falling back to `DevToolsActivePort` (`chrome://inspect/#remote-debugging`) if the extension is not loaded. Opens inactive background tabs (`active: false`) inside a collapsed tab group named by the agent (`group`, or auto-named by client + site) and closes agent-opened tabs automatically when the session finishes, shares real cookies/IndexedDB/extensions, captures occluded/minimized tabs via `Page.captureScreenshot` with `captureBeyondViewport: true`, pipelines curved pointer glide & drag via `Cua.mouseBatch` (avoiding Chromium's 1 Hz background-tab `BeginMainFrame` stall), tracks `chrome.downloads`, keeps `Runtime.enable` lazy, injects no DOM overlay by default (`page_overlay: false`), and auto-detaches `chrome.debugger` after idle (`bridge_detach_secs`, default `60`) while archiving network/console history so `net list`/`observe mode=console` stay readable without re-attaching. Optional: pass `--silent-debugger-extension-api` to your Chrome shortcut to also hide Chrome's slim debugger infobar while attached.
- **Agent Chrome (`t*`)**: launches Chrome (or Edge) with a dedicated profile, `--disable-blink-features=AutomationControlled`, clean `HeadlessChrome`-free UA + full `userAgentMetadata` Client Hints in headless mode, and pre-populated `Local State` (`password_manager.os_password_blank`) so Chromium never triggers Windows Event 4625 empty-password logon lockouts. In `parked` mode (default), windows live on an invisible desktop `cua-web-<pid>` so browser bubbles never appear on your monitor. Run `cua-mcp browser login [url]` once to sign in visibly to the persistent agent profile.

## Windows 11 Isolation

- **Hidden Desktop (`isolate: "desktop"`, default)**: zero setup, runs apps on a hidden desktop inside your session, auto-isolates single-instance app profiles (VS Code, Chrome, Telegram, Discord, Claude, etc.) when another copy is already running, and cleans up the entire process tree via a Windows Job Object on exit.
- **Child Session (`isolate: "child"`)**: full isolated Windows session with real `SendInput` (hotkeys, drag/hover, custom controls, UWP/Store apps, OpenGL/DirectX/WGC capture, isolated clipboard) that auto-logs off after `child_idle_secs` (default 300 s). Enable once with `cua-mcp child enable` (one UAC prompt); if you sign into Windows via PIN/Hello, run `cua-mcp child login` once (stored encrypted in Windows Credential Manager, never logged). `cua-mcp` suppresses duplicate Explorer startup entries (`RunStuffHasBeenRun`/`StartupHasBeenRun`) and logon scheduled tasks inside the child session so your background apps never spawn duplicates.
- **Sharing your mouse on your own desktop**: before an agent click on a window of your desktop, cua-mcp reads the mouse buttons and cursor every 2 ms (at most 220 ms, no hooks, no idle work, safe during games) and waits only while you are mid-click, dragging or slowing down onto a target; a still mouse adds ~4 ms. Menu chains (opener, submenu, item) in one `act` run without settles between clicks and are replayed once when your click closed the menu, never re-running a click that committed.
- **Opt-in `vfocus` virtual mouse**: for an already-running unprotected window, the injected `cua_vfocus.dll` answers `GetCursorPos`/`GetMessagePos` with the agent cursor, keeps mouse capture virtual (the target never takes yours), and subclasses the window so your activity elsewhere does not cancel its menus or drags, while its own dialogs and focus changes still arrive. Never injected while a game or anti-cheat runs.
- **Zero-config CDP for launched Electron/Chromium apps**: an app that `target launch` starts with cua-mcp's throwaway `--user-data-dir` also gets `--remote-debugging-port=0`; the launch reply names the loopback port and `target attach_cdp` (no URL) attaches its pages as `c*` targets for in-renderer clicks with no window messages.
- **Transparent HUD & Game Protection**: click-through overlay shows agent actions on visible windows and automatically hides whenever a full-screen app or listed game (`dota2.exe`, `cs2.exe`, configurable) is in the foreground, while refusing focus-risky launches on the user desktop.

## CLI Reference

```powershell
cua-mcp doctor                              # check Windows 11 setup, Chrome, MV3 bridge, master, child session, logs
cua-mcp logs [--tail N] [--errors] [--slow MS]  # inspect structured JSONL tool traces + p50/p95/max latency
cua-mcp restart                             # graceful zero-downtime master restart (live MCP proxies auto-reconnect)
cua-mcp extension install [--id <ext_id>]   # write MV3 extension + register Chrome/Edge Native Messaging host
cua-mcp browser login [url]                 # open persistent agent Chrome profile visibly for one-time sign-in
cua-mcp child status | enable | login | forget | gpu-status | gpu-enable
cua-mcp auth list | allow <host> | remove <host>
cua-mcp upload list | allow <dir> | remove <dir>
cua-mcp net list | allow <host> | remove <host>
cua-mcp captcha list | allow [session_id] | revoke [session_id]
cua-mcp workers [1..12]                     # show or live-update workers_limit in config.json (hot-reloaded within 2s)
cua-mcp cdp                                 # discover local loopback Electron/CEF CDP endpoints
cua-mcp token                               # print Streamable HTTP URL and Bearer token
```

## Configuration

Optional file `%LOCALAPPDATA%\cua-mcp\config.json` (all fields overridable via `CUA_*` env vars):

| Field | Default | Description |
| :--- | :--- | :--- |
| `chrome_mode` | `"parked"` | `"parked"` (invisible desktop) or `"headless"` |
| `chrome_path` | auto | Explicit Chrome/Edge executable path |
| `isolate` | `"desktop"` | Default isolation backend: `"desktop"` or `"child"` |
| `launch_isolated` | `true` | Route `target launch` into isolation by default |
| `workers_limit` | `2` | Concurrent tool/batch/hidden-agent worker lanes (`1..=12`, `CUA_WORKERS_LIMIT`; auto-capped to `2` whenever a listed game is running anywhere or a fullscreen app owns the foreground) |
| `net_max_mbps` | `50` | External wire-download budget in Mbit/s before pacing parallel page admissions (`CUA_NET_MAX_MBPS`, `0` = unlimited; `25` while a game runs) |
| `host_burst_limit` | `3` | Max concurrent external navigations/fetches per host (`1..=12`, `CUA_HOST_BURST_LIMIT`, `<=2` on `browser: "user"`, with automatic `HTTP 429` / `Retry-After` backoff) |
| `child_idle_secs` | `300` | Auto log-off idle child session (`0` = never) |
| `bridge_detach_secs` | `60` | Auto-detach `chrome.debugger` on idle MV3 tabs (`0` = never) |
| `user_tab_pool` | `2` | Warm reusable tabs kept per live session in user Chrome (agent tabs close on session exit) |
| `user_tab_ttl_secs` | `180` | Idle TTL for agent-opened user Chrome tabs (`0` = never) |
| `stealth` | `false` | Force lazy `Runtime.enable` and curved pointer glide on agent Chrome |
| `page_overlay` | `false` | Opt-in in-page `[data-cua-overlay]` visual badge/cursor on `u*` tabs (`CUA_PAGE_OVERLAY`) |
| `net_allowlist` | `[]` | Extra domains allowed for `net` (suffix match); `net_same_origin` defaults to `true` |
| `net_write_allowlist` | `[]` | Domains allowed for non-GET `net fetch` without interactive elicitation (`cua-mcp net allow`) |
| `upload_allowlist` | `[]` | Local directories/files allowed for file uploads without interactive elicitation (`cua-mcp upload allow`) |
| `auth_allowlist` | `[]` | Domains allowed for password entry/generation without interactive elicitation |
| `auth_grant_secs` | `600` | TTL for per-site interactive elicitation grants |
| `session_sync_allowlist` | `["localhost","127.0.0.1","::1"]` | Domains allowed for ephemeral incognito visual mirroring |
| `games` | `["dota2.exe","cs2.exe"]` | Games (stem or `.exe`) that hide HUD/block desktop launches when in front and cap background workers/bandwidth while running |
| `http_port` | `47821` | Streamable HTTP loopback port (`0` disables HTTP) |
| `hud` / `hud_style` | `true` / `"violet"` | Overlay visibility and color (`violet`, `blue`, `amber`) |

## Security & Privacy

- **Pipe & HTTP isolation**: on Windows, named pipes (`\\.\pipe\cua-mcp`, `\\.\pipe\cua-mcp-bridge`) use `FILE_FLAG_FIRST_PIPE_INSTANCE` and a Windows SID DACL restricted strictly to the current user; on Linux, Unix domain sockets (`$XDG_RUNTIME_DIR/cua-mcp/*.sock`, `0700`/`0600`) enforce `flock` single-owner locking and `SO_PEERCRED` same-UID + PID/exe verification. HTTP binds only `127.0.0.1`, enforces a user-only Bearer token file, and checks `Host`/`Origin`.
- **Explicit consent boundaries**: non-GET `net fetch`, local file uploads (restricted to existing regular files outside `cua-mcp`'s data dir and sensitive credential/browser profile directories, no UNC paths), password entry outside `auth_allowlist`, and CAPTCHA interaction require explicit user authorization (via MCP elicitation or CLI).
- **Stored secrets and navigation**: generated and saved site passwords (`passwords.json`) are encrypted with DPAPI on Windows and `ChaCha20Poly1305` (`0600` local key) on Linux; navigation accepts only `http://`, `https://`, `data:` and `about:blank` (`file:`, `javascript:`, `chrome:` and other schemes are refused).
- **Privacy-safe tracing**: `%LOCALAPPDATA%\cua-mcp\logs\tools.jsonl` and `master.log` auto-rotate at 8 MB and pass all tool arguments through an allowlist sanitizer — typed text, passwords, query strings, request headers/bodies, and raw base64 images are never written to disk.
- **Process safety**: agent Chrome drops elevation even if the master runs elevated; `vfocus` enforces an immutable denylist blocking games, Steam, anti-cheat modules/services, PPL, AppContainer, elevated processes, and core Windows processes. Automatic CDP ports open only for cua-mcp's throwaway isolated app profiles (random port, `127.0.0.1`), never for a profile you pass yourself.

## Testing & Benchmarks

```powershell
cargo clippy --workspace --lib --bins --tests -- -D warnings
cargo test --workspace --lib -- --test-threads=2
.\target\release\cua-bench.exe phase0
```

`cua-bench` includes suites for multi-client proxy/HTTP (`phase0`), 20-step browser runs (`web20`), desktop/UIA/WPF/Electron/WinUI/Qt (`desk`, `apps`, `menus`), isolation & Child Session DPI/GPU (`isolate`, `child`, `childgpu`), vision/OCR/ONNX (`vision`, `detect`), HUD (`hud`), and 1000-call leak/concurrency stress (`audit`).

## License

[MIT](LICENSE)
