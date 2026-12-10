# Browser navigation

Omakai can open web pages, read page content, click buttons and links, fill forms, scroll, and manage tabs in a local Chromium-family browser using the Chrome DevTools Protocol (CDP). Nothing external (such as Node.js or Playwright) is required.

## How it works

Browser tools (`browser__*`) are deferred behind `find_tools` and `call_tool`, so they do not add to the fixed prompt unless a request needs them:

| Tool | Tier | What it does |
|---|---|---|
| `browser__tabs` | Read-only (Ask if attaching to an existing browser) | List open tabs (`id`, title, URL, active tab) |
| `browser__snapshot` | Read-only (Ask if attaching to an existing browser) | Read title, URL, visible text, and numbered interactive elements (wrapped as untrusted content; input values are omitted) |
| `browser__navigate` | Ask (unsafe schemes, userinfo, and CDP port denied) | Open an `http://`, `https://`, or `about:blank` URL |
| `browser__click` | Always ask | Click an element by snapshot `ref` number or CSS selector |
| `browser__type` | Always ask | Enter text into an input/textarea, optionally submitting |
| `browser__press` | Always ask | Scroll (`down`, `up`, `top`, `bottom`) or press a key (`Enter`, `Tab`, `Escape`, ...) |
| `browser__history` | Always ask | Go `back`, `forward`, `reload`, or `switch` / `close` a tab |

Navigation to non-web schemes (`file://`, `javascript:`, `data:`, `chrome://`, etc.), URLs with embedded credentials (`user@host`), and the browser's own CDP port is always refused, under any spelling of this machine's address (`localhost`, names under `.localhost`, loopback and `0.0.0.0` addresses). The same check runs on the address a tab ends up on after a redirect, click, form submit, key press, reload or history step: if that is the CDP port, the tool reports an error, returns nothing from the page and moves the tab to `about:blank`. A tab found on that address is not read, clicked or typed into; it can only be left or closed. Every click/type verifies the live page URL (and cached `ref` tag, label, and link target) in an isolated world right before acting; every press/history action verifies the live page host right before acting. Uncached refs, bare selectors without a known page, and key/history actions without a known page are refused.

`browser__click`, `browser__type`, `browser__press`, and `browser__history` ask for approval on every call: they cannot be bypassed with `yolo` or run from unattended triggers. The one way to be asked less is to allow a site, below.

### Allowing a site

In the browser Omakai launched, a question about opening or acting on a page is scoped to its registrable domain (`shop.example`, covering `shop.example` and subdomains such as `docs.shop.example`, or `http://shop.example` when the page is not encrypted; shared multi-tenant hosts like `*.github.io` and `*.vercel.app`, IP addresses, and custom ports stay scoped to the exact host).

| Answer | What it covers |
|---|---|
| Allow (`y`, `yes`) | This step, and later steps inside that domain until Omakai answers your request |
| Always (`s`, `always`) | Remembered for that domain across sessions and restarts in `omakai.db` |
| Deny (`n`, `no`) | Nothing; the step does not run |

Inside an allowed domain Omakai opens pages (including queries), clicks cached controls, types into ordinary fields (such as search boxes), scrolls, presses keys, and navigates history or switches/closes tabs without asking again. It still asks each time before it:

- types into a password, file upload, OTP, payment, or secret field;
- follows a link that leaves the allowed domain, or clicks/types using an uncached CSS selector;
- does anything on a domain you have not allowed, including one a link or redirect took it to;
- runs anything on your computer (`shell`, `omarchy`, `hyprctl`, MCP tools): allowing a domain covers the browser only.

Allowing a domain is a trade: pages inside that domain can guide Omakai through other pages and controls on the same domain without your seeing each step. Allow domains you trust in a browser profile that is not logged in to anything sensitive.

A domain cannot be allowed in a browser Omakai did not launch (`attach_existing`): that browser has your own logins, so every step in it is asked. Unattended triggers and read-only channels never use an allowed domain. `omakai yolo on` does not allow domains; only your answer does.

Because web pages are untrusted external content, once any browser tool runs in a session, Omakai asks for approval before every later state-changing action for the rest of that session — even with `yolo` on (on the desktop or on a channel), and "allow for the session" (`s` / `always`) applies once only, except for a site you allowed (above). Triggers can still run allow-listed non-interactive commands (`browser__tabs` and `browser__snapshot` on a managed browser, or an explicitly allow-listed `browser__navigate`), while `browser__click`, `browser__type`, `browser__press`, and `browser__history` are never allowed unattended. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to disable session tainting (interactive browser actions still ask every time).

## From a chat

When a request comes from a [channel](channels.md) such as WhatsApp or Telegram, nobody is looking at the browser window. Omakai can send the chat a picture of the page it is on, with the page's title and site name. It is off until turned on for a channel; see "Seeing the browser" in the channels page.

## Connecting to a browser

Browser navigation is **off by default**. Enable it under `[browser]` in `~/.config/omakai/config.toml` and choose how Omakai connects to `http://127.0.0.1:9222`:

- **Auto-launch (recommended)**: set `enabled = true` and `auto_launch = true`. Omakai launches a local Chromium-family browser (`chromium`, `google-chrome-stable`, `google-chrome`, `brave`, `brave-browser`, `vivaldi`) with its own isolated profile under `~/.local/state/omakai/browser-profile` and stops it when `omakaid` exits. That managed profile keeps cookies and logins across runs and is read without asking (`browser__tabs` and `browser__snapshot` are `ReadOnly` on the managed profile).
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
