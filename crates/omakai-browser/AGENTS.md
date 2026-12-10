# omakai-browser

Native Rust Chrome DevTools Protocol (CDP) client and deferred browser tools (`browser__*`). No Node.js, Playwright, or external driver.

## Invariants

- **Opt-in by default.** `[browser] enabled = false` exposes zero tools and hides the `browser-navigation` skill so the fixed prompt stays unchanged when unused.
- **Deferred tools only.** All seven `browser__*` tools stay behind `find_tools` / `call_tool` and are never added to the six core tools.
- **Isolated world, fail-closed.** Page JavaScript (`Runtime.evaluate`) always runs inside a fresh `Page.createIsolatedWorld` context so hostile pages cannot override DOM prototypes or `getAttribute`. If `Page.createIsolatedWorld` fails or returns no `executionContextId`, refuse the call rather than falling back to the main world. Never forward raw page `exceptionDetails` text to the model.
- **No secret-field leaks.** Page scripts never read `el.value`. Only the `value` attribute of `<input type="submit|button|reset">` is used as a button label.
- **Untrusted content framing.** Every page-derived output (snapshots, click/history results, tab listings) is wrapped in `<untrusted_page_content>...</untrusted_page_content>` with embedded tags neutralized case- and whitespace-insensitively before capping.
- **Approval summaries name the exact page and destination, and `call()` verifies live `location.href`.**
  - Never truncate inside a hostname in snapshot lines or approval summaries (`format_href_for_approval` strips userinfo and keeps the full `host[:port]`).
  - `browser__click`, `browser__type`, `browser__press`, and `browser__history` return `RiskDecision::ask_always` so session-allow and yolo never match bare ref/key/action arguments across sites, and unattended triggers never run them.
  - `browser__click` and `browser__type` deny uncached `ref` targets and bare `selector` targets when no active page URL is known; `browser__press` and `browser__history` include the target tab's host and deny when unknown (and `browser__history` denies `tab_id` for `back`/`forward`/`reload`).
  - Before acting, `call()` captures the approved cached URL before `list_pages` refreshes cache, then reads live `location.href` in the isolated world and refuses if the URL (for click/type) or origin/host (for press/history) changed since approval.
  - After click, form submit, key press, reload, or history navigation, drop stale refs/URL and refresh from live `location.href` (or leave empty on failure). `list_pages` overwrites cached URLs and clears refs when a tab's URL changed.
- **The DevTools endpoint is never a page.** `is_devtools_endpoint` in `cdp.rs` is the only place that decides it: the CDP port on any spelling of this machine (loopback, unspecified, IPv4-mapped, `localhost`, `*.localhost`, trailing dot) or on the `cdp_url` host. It runs before navigating and on the live URL afterwards, because an allowed URL can redirect there. Landing on it returns an error with no page content and moves the tab to `about:blank` (`leave_devtools_page`); `refresh_tab_url` does this after click, submit, key press, reload and history, `browser__history` also checks the entry before loading it, and `browser__snapshot`, `browser__click`, `browser__type` and `browser__press` refuse a tab already there. Do not compare hosts by hand elsewhere.
- **Loopback CDP and explicit attach.** `cdp_url` is loopback-only unless `allow_remote = true`. Omakai never attaches to an existing browser it did not launch unless `attach_existing = true`, and in that mode `browser__tabs` and `browser__snapshot` escalate from `ReadOnly` to `Ask`.
- **A preview is for the person, not the model.** `BrowserHost::preview` (`preview.rs`) takes a JPEG of the active tab for a channel to show in its chat. It never launches a browser, returns nothing for a browser Omakai did not launch (reading that one asks first), nothing for the DevTools endpoint or a page that is not `http(s)`, and gives the page's host without path or query. Its bytes are never put in a tool result.
- **Tests need no browser or network.** `tests/browser.rs` runs against a local mock CDP HTTP + WebSocket server and passes on Linux and macOS.
