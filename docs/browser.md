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
| `browser__fill_login` | Always ask (when `[vault]` is enabled) | Fill a vault `login` entry (username and password) into a login form after exact origin verification; the model never sees the password. Refused when the form uses GET or leads to another origin |
| `browser__press` | Always ask | Scroll (`down`, `up`, `top`, `bottom`) or press a key (`Enter`, `Tab`, `Escape`, ...) |
| `browser__history` | Always ask | Go `back`, `forward`, `reload`, or `switch` / `close` a tab |
| `browser__share_live` | Always ask | Send an interactive live browser link (`/s/<token>`) directly to the current writable channel chat without exposing the token to the model (refused in triggers, desktop sessions, and read-only channels) |
| `browser__close_live` | Ask | Close the live view of a channel conversation once the browser task is finished (see [Channels](channels.md)) |

Navigation to non-web schemes (`file://`, `javascript:`, `data:`, `chrome://`, etc.), URLs with embedded credentials (`user@host`), any exact origin in `[browser] blocked_origins` (automatically unioned with all channels' `mini_app_origins`), and the browser's own CDP port is always refused, under any spelling of this machine's address (`localhost`, names under `.localhost`, loopback and `0.0.0.0` addresses). The same check runs on the address a tab ends up on after a redirect, click, form submit, key press, reload or history step: if that is the CDP port or a blocked origin, the tool reports an error, returns nothing from the page and moves the tab to `about:blank`. A tab found on that address is not read, clicked or typed into; it can only be left or closed. Every click/type verifies the live page URL (and cached `ref` tag, label, and link target) in an isolated world right before acting; every press/history action verifies the live page host right before acting. Uncached refs, bare selectors without a known page, and key/history actions without a known page are refused.

`browser__click`, `browser__type`, `browser__fill_login`, `browser__press`, and `browser__history` ask for approval on every call: they cannot be bypassed with `bypass`, allowed for the session, or run from unattended triggers. The one way to be asked less is to allow a site, below (never applies to `browser__fill_login`).

### Allowing a site

In the browser Omakai launched, a question about a page also names its site, and your answer can cover the site instead of the one step:

| Answer | What it covers |
|---|---|
| Allow (`y`, `yes`) | This step, and Omakai's later steps on that site until it has answered your request |
| Always (`s`, `a`, `always`) | The same, in every later conversation and after a restart, until you remove the site |
| Deny (`n`, `no`) | Nothing; the step does not run |

An "always" given at the desktop also counts in a channel, and one given in a channel also counts at the desktop: there is one list. See it and take a site back with:

```
omakai site list
omakai site remove shop.com
```

Removing a site takes effect at once. The list is kept in `omakai.db` in the state directory, which only you can read.

**What a site is.** The host in the address: `docs.shop.fr` and `www.shop.fr` are two sites. For the endings Omakai knows for certain (such as `.com`, `.org`, `.net`, `.dev`, `.de`, `.co.uk`, `.com.br`), it is the registered domain, so `shop.com` covers `www.shop.com` and `docs.shop.com`. Services that give a subdomain to anyone (`alice.github.io`, `x.pages.dev`, `x.vercel.app`, a preview on `lovable.app` or `github.dev`, a storage bucket, a hosted blog, a free name under `eu.org`) are always one site per host. A page that is not encrypted (`http://shop.com`) and a page on another port (`shop.com:8443`) are sites of their own. Omakai has no complete list of such services: if you use one it does not know under a known ending, allowing your page there allows the other pages of that service too, so answer `yes` rather than `always` on a service you share with strangers.

**What no longer asks on an allowed site:**

- opening an address on it that has no query (no `?`);
- clicking a link, button or control that the last snapshot numbered, when the link stays on the site;
- typing into an ordinary field the snapshot numbered, such as a search box, and sending its form when the form stays on the site;
- scrolling, and the keys that only move the view (`PageDown`, `PageUp`, `ArrowDown`, `ArrowUp`, `Home`, `End`);
- reloading the page, switching to a tab that shows the site, and closing one.

This is the reason to allow a site, and its cost: a page on that site can lead Omakai through other pages and controls of the same site, and can have it type what it has read elsewhere into a form there, without you seeing each step. Allow sites you trust, in a browser profile that is not logged in to anything that matters.

**What still asks every time, allowed site or not:**

- typing into a field for a password, a code, a card or a file, and typing into or clicking anything in a form that has such a field, whether the field is inside the form or tied to it from elsewhere on the page. A form that holds something Omakai cannot look into (an embedded frame, as card fields often are, or a component the site built itself) is treated the same, so expect a question on such forms even when they only search. Omakai goes by the field's type, name, label and autocomplete hint, so a page that hides what a field is for can get past this;
- a link, or a form, that goes to another site, and an address that is not a web page (`mailto:` and the like);
- opening an address with a query: Omakai writes that address itself, and a query is where what it has read could be sent out;
- `Enter` and every other key: they act on whatever has the focus, which no snapshot showed;
- going back or forward, since the page before may be another site;
- clicking or typing by CSS selector instead of a snapshot number;
- anything on a site you have not allowed, including one a link or a redirect took the tab to;
- anything on your computer (`shell`, `omarchy`, `hyprctl`, MCP tools): allowing a site covers the browser only.

A site cannot be allowed in a browser Omakai did not launch (`attach_existing`): that browser has your own logins, so every step in it is asked. Unattended triggers and read-only channels never use an allowed site, and nothing but your own answer allows one: with `omakai bypass on`, or in a channel set to `bypass`, the steps that always ask are still asked about, and no site is added to the list.

Because web pages are untrusted external content, once any browser tool runs in a session, Omakai asks for approval before every later state-changing action for the rest of that session, even with `bypass` on (on the desktop or on a channel), and "allow for the session" (`s`) applies once only. The steps listed above on a site you allowed are the one exception; a command on your computer is asked about as before. Triggers can still run allow-listed non-interactive commands (`browser__tabs` and `browser__snapshot` on a managed browser, or an explicitly allow-listed `browser__navigate`), while `browser__click`, `browser__type`, `browser__press`, and `browser__history` are never allowed unattended. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to disable session tainting (interactive browser actions still ask every time, except on an allowed site).

## From a chat

When a request comes from a [channel](channels.md) such as WhatsApp or Telegram, nobody is looking at the browser window. Omakai can send the chat a picture of the page it is on, with the page's title and site name. It is off until turned on for a channel; see "Seeing the browser" in the channels page. With `omakaid --tailscale` the picture can also carry a link to a live view of the page; see "Live view and takeover" there.

## Connecting to a browser

Browser navigation is **off by default**. Enable it under `[browser]` in `~/.config/omakai/config.toml` and choose how Omakai connects to `http://127.0.0.1:9222`:

- **Auto-launch (recommended)**: set `enabled = true` and `auto_launch = true`. Omakai launches a local Chromium-family browser (`chromium`, `google-chrome-stable`, `google-chrome`, `brave`, `brave-browser`, `vivaldi`) with its own isolated profile under `~/.local/state/omakai/browser-profile` and stops it when `omakaid` exits. That managed profile keeps cookies and logins across runs and is read without asking (`browser__tabs` and `browser__snapshot` are `ReadOnly` on the managed profile).
- **Conversation ownership and tab reset**: one conversation owns the managed browser at a time (desktop, unattended trigger, or channel conversation). While one conversation's turn actively owns the managed browser (or holds live viewer takeover), any concurrent browser request from a different conversation is refused with `"managed browser is currently in use"`. When managed browser ownership moves from one conversation (desktop, trigger, or channel) to another after a turn ends, existing tabs are closed and reset to `about:blank` (with navigation history cleared) before the new conversation runs.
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
humanized = false        # set true for curved pointer glide, character-by-character typing, and interactive homepage search
allow_remote = false     # keep CDP loopback-only by default
timeout_secs = 20
output_bytes = 16000
tailscale = false        # live view for channels on your tailnet (and, with the vault on, the form to enter a secret; with `[spaces] remote_view` on, the artifact viewer); same as `omakaid --tailscale`
tailscale_port = 8443    # HTTPS port `tailscale serve` uses
live_bind = ""           # where the live view listens; loopback only, 127.0.0.1:18443 when empty
live_public_url = ""     # https:// address of your own proxy, instead of Tailscale
live_allowed_users = []  # Tailscale logins that may open the live view and the secret form; empty means the owner of this machine
blocked_origins = []     # exact http(s)://host[:port] origins browser__* tools may never open or read (unioned with channel mini_app_origins)
share_mode = "takeover"  # "off", "view" (watch-only), or "takeover" (default)
share_ttl_secs = 900     # /s/<token> browser viewer link lifetime in seconds (30..=7200)
```
