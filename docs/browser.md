# Browser navigation

Omakai can open web pages, read page content, click buttons and links, fill forms, scroll, and manage tabs in a local Chromium-family browser using the Chrome DevTools Protocol (CDP). Nothing external (such as Node.js or Playwright) is required.

## How it works

Browser tools (`browser__*`) are deferred behind `find_tools` and `call_tool`, so they do not add to the fixed prompt unless a request needs them:

| Tool | Tier | What it does |
|---|---|---|
| `browser__tabs` | Read-only (Ask if attaching to an existing browser) | List open tabs (`id`, title, URL, active tab) |
| `browser__snapshot` | Read-only (Ask if attaching to an existing browser) | Read title, URL, visible text, and numbered interactive elements (wrapped as untrusted content; input values are omitted) |
| `browser__navigate` | Ask (unsafe schemes, userinfo, and CDP port denied) | Open an `http://`, `https://`, or `about:blank` URL |
| `browser__click` | Ask | Click an element by snapshot `ref` number or CSS selector |
| `browser__type` | Ask | Enter text into an input/textarea, optionally submitting |
| `browser__press` | Ask | Scroll (`down`, `up`, `top`, `bottom`) or press a key (`Enter`, `Tab`, `Escape`, ...) |
| `browser__history` | Ask | Go `back`, `forward`, `reload`, or `switch` / `close` a tab |

Navigation to non-web schemes (`file://`, `javascript:`, `data:`, `chrome://`, etc.), URLs with embedded credentials (`user@host`), and the browser's own CDP port is always refused. Every click/type by `ref` is verified against the active tab's cached snapshot (URL, tag, label, and link target at approval time) right before acting; uncached refs, bare selectors without a known page, and key/history actions without a known page are refused. Unattended triggers refuse all asking browser tools unless explicitly allowed.

## Connecting to a browser

Browser navigation is **off by default**. Enable it under `[browser]` in `~/.config/omakai/config.toml` and choose how Omakai connects to `http://127.0.0.1:9222`:

- **Auto-launch (recommended)**: set `enabled = true` and `auto_launch = true`. Omakai launches a local Chromium-family browser (`chromium`, `google-chrome-stable`, `brave`, `vivaldi`) with its own isolated profile under `~/.local/state/omakai/browser-profile` and stops it when `omakaid` exits. That managed profile keeps cookies and logins across runs and is read without asking (`browser__tabs` and `browser__snapshot` are `ReadOnly` on the managed profile).
- **Attach to an existing browser (opt-in)**: start Chromium with `--remote-debugging-port=9222` and set `attach_existing = true`. Omakai never silently attaches to a browser it did not launch, and `browser__tabs` / `browser__snapshot` ask for approval when reading an existing browser.

## Configuration

Under `[browser]` in `~/.config/omakai/config.toml`:

```toml
[browser]
enabled = false          # set true to expose browser__* tools and skill
cdp_url = "http://127.0.0.1:9222"
binary = ""              # auto-detect on PATH, or set a specific browser binary
auto_launch = false      # set true to launch a dedicated isolated Chromium
attach_existing = false  # set true to attach to a browser Omakai did not launch
headless = false         # set true for headless automation
allow_remote = false     # keep CDP loopback-only by default
timeout_secs = 20
output_bytes = 16000
```
