# cua-mcp

**Single-binary background computer-use and stealth browser-use MCP server for Windows 11.**

Built in Rust with zero runtime dependencies (no Node.js, no Python, no VM). Plug it into **Claude Code**, **Codex**, **Cursor**, **Antigravity**, or any MCP client over `stdio` or Streamable HTTP to drive Chrome/Edge tabs, Electron/CEF apps, Win32/WPF/Qt/WinUI desktop apps, and local vision/OCR in parallel — **without stealing your keyboard focus or mouse cursor**.

## Why cua-mcp

Most computer-use agents on Windows either take full-screen screenshots and hijack your physical cursor (Codex/Claude desktop loops) or only drive a detectable fresh Chromium instance with 25+ MCP tools (Playwright MCP). `cua-mcp` combines everything into one compact native binary (~35 MB RAM idle):

- **Zero focus steal on Windows 11**: agent browsers live on an invisible desktop (`cua-web-<pid>`); desktop apps launch isolated on a hidden desktop (`isolate: desktop`) or a real-input Windows Child Session (`isolate: child`) with hardware GPU capture; live Chrome tabs run in inactive background tabs via an MV3 Native Messaging CDP bridge.
- **6 flat MCP tools (~1.7k tokens total schema)**: no `oneOf`/`anyOf`/`$ref`, delta-diff DOM/UIA snapshots (`observe` p95 < 1 ms), and 5–15 batched actions per `act` call with inline `expect` / `read` checks.
- **Real Chrome with your cookies, zero open ports, zero "Allow" dialogs**: the bundled MV3 extension tunnels full CDP over Chrome Native Messaging (`\\.\pipe\cua-mcp-bridge` locked to your Windows SID). Lazy `Runtime.enable`, `--disable-blink-features=AutomationControlled`, curved pointer glide, and automatic `chrome.debugger` detach on idle.
- **Fast CAPTCHA handling**: once explicitly granted for a live session, clicking a CAPTCHA checkbox or Verify settles network/animation/canvas readiness across reCAPTCHA, hCaptcha, and Cloudflare Turnstile, and auto-attaches a compact (~8–15 KB JPEG) Set-of-Mark crop with `[id]` stamped on every tile so the model solves an entire grid in one `act` call.
- **Local Vision, Network & Zero-Token Skills**: WinRT OCR, connected-component boxes, Windows ML ONNX (DETR/YOLO on DirectML/CPU; YOLO models with dynamic input get a frame-shaped letterbox canvas instead of a padded square), in-tab `net fetch` with live cookies, and JSON `skill` replay at 0 tokens per step. WGC captures run in a reusable helper process (one D3D device, exits after 15 s idle or 50 captures), so the master never holds GPU memory.
- **Fast internals**: tool calls run on two reused worker threads; isolated targets hash pixel-wait frames and settle actions inside their agent (one pipe round trip, a 64-bit hash instead of a PNG); a desktop window that changed re-reads only its changed child windows through UI Automation.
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

## The 6 Tools

| Tool | Purpose |
| :--- | :--- |
| `target` | `list`, `open_url` (`url` or batch `urls[]`, `browser: "user"`, `read: true`), `launch` (isolated by default), `close` (`target_id` or `target_ids[]`), `isolate` (`desktop` or `child`, including promoting an existing target), `resize`, `user`, `attach_cdp` (local Electron/CEF apps like Steam or VS Code), `allow_captcha`, `vfocus` / `vfocus_detach` |
| `observe` | Compact interactive tree (`[12] btn "Save"`) across main DOM, cross-origin OOPIF & same-site iframes, and closed Shadow DOM with `rev` tokens, delta diffs, and inline `errors:` / `downloads:`; `mode=console` for full console/network log; `mode=layout` for overlap/overflow audits without screenshots |
| `act` | Batched steps: `click`, `dblclick`, `rclick`, `mclick`, `hover`, `drag`, `mouse_down`, `mouse_up`, `type`, `key`, `key_down`, `key_up`, `scroll`, `select`, `navigate` (`url`/`back`/`forward`/`reload`), `wait_for`, `assert`, `read`, `clipboard`. Full 104+ keyboard, 5-button mouse, headless file-chooser interception (`paste_file`/`drop_file`/OS chooser), and inline CAPTCHA Set-of-Mark auto-crop |
| `vision` | Clipped `crop` (WebP with 32 KB JPEG fallback), `ocr` (WinRT OCR), `boxes` (connected-component detector), and `detect` (DETR/YOLO ONNX via Windows ML DirectML/CPU in an auto-unloading helper). Cached per frame pixel hash |
| `net` | Tab network history (`list`, `get` including SSE/streaming chunks), in-tab `fetch` with tab cookies (allowlisted, MCP elicitation for non-GET), and `downloads` |
| `skill` | Record and replay multi-target workflows by stable locators at 0 tokens per step, with `{{var}}` substitution from `read`/`clipboard`, `if_text`/`if_not_text` guards, and `optional` steps; `action="goto"` walks the shortest learned click route to a screen (BFS over the UI graph learned during `act`), skips commit-like buttons, and forgets a learned step whose element is gone |

Target ID prefixes: `t*` agent Chrome tab, `u*` user Chrome/Edge tab, `w*` desktop window, `s*` isolated desktop/child window, `c*` local Electron/CEF CDP window.

## Browser Modes & Stealth

- **User Chrome/Edge (`browser: "user"`, `u*`)**: prioritizes the MV3 Native Messaging CDP bridge (`extension install`), falling back to `DevToolsActivePort` (`chrome://inspect/#remote-debugging`) if the extension is not loaded. Opens inactive background tabs (`active: false`) inside a collapsed `cua` tab group, shares real cookies/IndexedDB/extensions, captures occluded/minimized tabs via `Page.captureScreenshot` with `captureBeyondViewport: true`, keeps `Runtime.enable` lazy, glides the pointer along curved trajectories, and auto-detaches `chrome.debugger` after idle (`bridge_detach_secs`, default `60`). Optional: pass `--silent-debugger-extension-api` to your Chrome shortcut to also hide Chrome's slim debugger infobar while attached.
- **Agent Chrome (`t*`)**: launches Chrome (or Edge) with a dedicated profile, `--disable-blink-features=AutomationControlled`, clean `HeadlessChrome`-free UA in headless mode, and pre-populated `Local State` (`password_manager.os_password_blank`) so Chromium never triggers Windows Event 4625 empty-password logon lockouts. In `parked` mode (default), windows live on an invisible desktop `cua-web-<pid>` so browser bubbles never appear on your monitor. Run `cua-mcp browser login [url]` once to sign in visibly to the persistent agent profile.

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
cua-mcp captcha list | allow [session_id] | revoke [session_id]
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
| `child_idle_secs` | `300` | Auto log-off idle child session (`0` = never) |
| `bridge_detach_secs` | `60` | Auto-detach `chrome.debugger` on idle MV3 tabs (`0` = never) |
| `user_tab_pool` | `2` | Warm agent-opened tabs kept in user Chrome (`0` = close immediately) |
| `user_tab_ttl_secs` | `180` | Idle TTL for agent-opened user Chrome tabs (`0` = never) |
| `stealth` | `false` | Force lazy `Runtime.enable`, curved pointer glide, and no DOM overlay on agent Chrome |
| `net_allowlist` | `[]` | Extra domains allowed for `net` (suffix match); `net_same_origin` defaults to `true` |
| `auth_allowlist` | `[]` | Domains allowed for password entry/generation without interactive elicitation |
| `auth_grant_secs` | `600` | TTL for per-site interactive elicitation grants |
| `session_sync_allowlist` | `["localhost","127.0.0.1","::1"]` | Domains allowed for ephemeral incognito visual mirroring |
| `games` | `["dota2.exe","cs2.exe"]` | Foreground processes that hide HUD and block desktop launches |
| `http_port` | `47821` | Streamable HTTP loopback port (`0` disables HTTP) |
| `hud` / `hud_style` | `true` / `"violet"` | Overlay visibility and color (`violet`, `blue`, `amber`) |

## Security & Privacy

- **Pipe & HTTP isolation**: named pipes (`\\.\pipe\cua-mcp`, `\\.\pipe\cua-mcp-bridge`) use `FILE_FLAG_FIRST_PIPE_INSTANCE` and a Windows SID DACL restricted strictly to the current user, with PID and executable-path verification. HTTP binds only `127.0.0.1`, enforces a user-only Bearer token file, and checks `Host`/`Origin`.
- **Explicit consent boundaries**: non-GET `net fetch`, local file uploads (restricted to existing regular files outside `cua-mcp`'s data dir, no UNC paths), password entry outside `auth_allowlist`, and CAPTCHA interaction require explicit user authorization (via MCP elicitation or CLI).
- **Stored secrets and navigation**: generated and saved site passwords (`%LOCALAPPDATA%\cua-mcp\passwords.json`) are encrypted with DPAPI for the current Windows user; navigation accepts only `http://`, `https://`, `data:` and `about:blank` (`file:`, `javascript:`, `chrome:` and other schemes are refused).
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
