# Computer use

Omakai can see and drive native Wayland/Hyprland applications through deferred `computer__*` tools. It is off by default and needs no root privileges, `/dev/uinput`, or background input daemons.

## Requirements

- A running Hyprland / wlroots Wayland session exposing `zwlr_virtual_pointer_v1`.
- `grim` for screenshots, `wtype` for keyboard input, and `hyprctl` for monitor/window geometry (all included on Omarchy).
- Optional: `python3`, `python-gobject`, and `at-spi2-core` for `computer__snapshot` AT-SPI2 accessibility tree grounding. If unavailable, `computer__snapshot` falls back cleanly and the model uses `computer__screenshot` and `computer__crop`.
- A vision-capable model (such as Qwen or Gemma 4 with its `mmproj` projector — see [Models](models.md)) so the model can inspect the screenshots and crops attached by `computer__screenshot` and `computer__crop`. If the active model does not support image input and rejects a tool screenshot, Omakai omits the screenshot from the session and prompts the model to use text and accessibility tools (`computer__snapshot`, `browser__snapshot`, `shell`, or `hyprctl`) or ask you to switch models, rather than breaking later turns.

## Enabling it

Add a `[computer]` section to `~/.config/omakai/config.toml` and restart `omakaid`:

```toml
[computer]
enabled = true
dry_run = false
pointer_speed = "instant"   # "human", "fast", or "instant"
max_width = 1024
```

Enabling `[computer]` exposes the `computer__*` tools, loads the `computer-use` skill, and activates daemon overlay signals for the full-screen click-through overlay (`DesktopOverlay.qml`).

Set `dry_run = true` to test the vision loop safely: `computer__screenshot`, `computer__crop`, `computer__snapshot`, and `computer__windows` still inspect the real desktop, while clicks, drags, scrolls, focus changes, typing, and key combos validate their inputs and report the planned action without injecting real events.

Set `pointer_speed` to control pointer movement and typing cadence: `"instant"` (default), `"fast"`, or `"human"` (curved cubic Bezier pointer glides with minimum-jerk velocity and character-by-character typing cadence). When `pointer_speed` is unset, legacy `humanized = true` maps to `"human"`.

## Tools

Discover them with `find_tools: computer` (only exposed while `[computer] enabled = true`):

| Tool | Risk | What it does |
|---|---|---|
| `computer__screenshot` | Read-only (untrusted) | Captures the focused or named monitor, or a single window (`window: "active"` or `"0x..."`), via `grim` and attaches a bounded JPEG (`max_width`, default `1024`) to the next model step. Full-monitor captures also retain the native-resolution frame briefly in memory per session (bounded to 4 sessions globally, 60 s TTL, invalidated on desktop mutations, layout changes, or pause) for zero-flicker local `computer__crop`. |
| `computer__crop` | Read-only (untrusted) | Renders a `512x512` native-detail JPEG zoom around normalized `(x, y)` (`radius` `100..300`, default `160`) with outer-edge `0..1000` tick marks. Slices locally from the session's retained native screenshot frame with zero overlay flicker when valid, or falls back to a live `grim -g` capture when missing, invalidated, or `fresh: true` is passed. |
| `computer__snapshot` | Read-only (untrusted) | Reads a bounded, read-only AT-SPI2 accessibility tree of the focused window (up to 500 sanitized interactive nodes cached per session, depth 12, 800 ms timeout) and returns clickable `[ref]` IDs in pages of up to 120 (`limit` 1–120, `offset`, case-insensitive `query` over role/label, and `cached: true` to page/filter without re-querying AT-SPI2 while the same window stays active). Never reads `Value`, `Text`, `EditableText`, or clipboard interfaces, and scrubs password/secret/PIN/token/card fields and their subtrees before caching. |
| `computer__windows` | Read-only (untrusted) | Lists monitors, active window, and open windows with Hyprland addresses and bounds. |
| `computer__wait` | Read-only (untrusted when `until` is set) | Waits 0.1–30 seconds (default 2s) for a page or app to settle, or polls until `until: "window_change"` / `"window_focus"` (with optional `match_class` / `match_title`) holds and returns early with an updated `[delta]` active-window summary. |
| `computer__annotate` | Read-only | "Show me" guidance mode: highlights 1 to 6 targets on the click-through overlay with numbered rings (by `ref` or normalized `(x, y)` and optional `width`/`height` in `10..400`, auto-clearing after `5..30`s, default `25`s, or `clear: true`) without injecting mouse or keyboard input or carrying freeform text. |
| `computer__focus` | Ask | Focuses a window by validated hex address (`0x...`). |
| `computer__click` | Ask | Clicks at a `[ref]` from `computer__snapshot` or normalized `0..1000` `(x, y)` coordinates on the focused or named monitor via `zwlr_virtual_pointer_v1`. |
| `computer__move` | Ask | Moves the pointer to a `[ref]` or normalized `0..1000` `(x, y)` coordinates. |
| `computer__drag` | Ask | Drags from `(from_x, from_y)` to `(to_x, to_y)` and always releases the button on cancel or error. |
| `computer__scroll` | Ask | Sends vertical/horizontal scroll wheel events at a `[ref]` or `(x, y)`. |
| `computer__type` | Ask (`Always ask` / `Deny` in terminals) | Types validated plain text into the focused window via `wtype -` (stdin, never a shell), with optional `ref`, `clear`, and trailing `key`. |
| `computer__key` | Ask (`Always ask` in terminals) | Sends an allowlisted key or modifier combo (e.g. `Return`, `Escape`, `ctrl+l`, `alt+Tab`) via `wtype`. |

## Approvals and safety

- **Streamlined approval model.** Every mutating `computer__*` call uses `Ask` (invalid inputs are denied):
  - **`ask` (default):** prompts before each mutating desktop action.
  - **`auto`:** consults the decision model for pointer and focus actions even after `computer__screenshot` or `computer__snapshot` taints the session, stripping untrusted window titles and accessibility labels from the summary and failing closed to asking you when unsure or unreachable. Tainted `computer__type` and `computer__key` still ask you in `auto` mode.
  - **`bypass`** skips ordinary desktop approval prompts. Terminal input still asks every time.
  - **Allow always** (or `s` in chat) permits ordinary desktop control for the rest of the session. Protected actions such as typing into a terminal still require a separate approval each time.
  - **Hard boundaries:** unattended triggers and read-only channels always refuse `computer__*` mutations. Commands naming Omakai's own CLI or config/state/runtime files always ask and are never bypassed by `bypass`, `AllowSession`, or `auto`; `shell`, `sudo`, `vault__*`, and `Deny` rules keep their stricter protections.
- **Observation-bound preflight and session isolation.** Each session keeps its own bounded desktop observation (active window, open windows, monitor layout, and latest AT-SPI2 snapshot) updated by `computer__screenshot`, `computer__crop`, `computer__snapshot`, `computer__windows`, conditional `computer__wait`, `computer__focus`, and successful post-action deltas, and mutating actions are serialized behind a desktop input mutex so concurrent sessions never interleave input. Before dispatching any mutation, Omakai verifies the live desktop state against what the session observed and what the approval prompt showed — even under `bypass` or `Allow always`:
  - `computer__type` and `computer__key` fail closed if focus drifted to another window, instructing the model to call `computer__focus` or `computer__screenshot`.
  - Coordinate `computer__click`, `computer__move`, `computer__drag`, and `computer__scroll` fail closed if the monitor layout changed or if the targeted window disappeared, moved or resized significantly, or became occluded by a newly focused, newly opened, or floating window.
  - `[ref]` actions verify the live active window still matches the session's cached `computer__snapshot`.
- **Terminal-typing guard.** When the focused window is a terminal emulator (such as `ghostty`, `alacritty`, `kitty`, `foot`, `wezterm`, `konsole`, `gnome-terminal`, `xterm`, `urxvt`, `st`, `rio`, or `tmux`), `computer__type` screens the text against the same destructive shell deny rules used by the `shell` tool and blocks matches outright. Allowed `computer__type` and `computer__key` calls into a terminal always require explicit confirmation (`always_ask`) and are never bypassed by `bypass`, `Allow always`, or `auto`.
- **Pointer interference detection.** During an active desktop action, Omakai checks the live cursor position over Hyprland's Unix socket. Moving the physical mouse by more than 18 logical pixels immediately pauses desktop control, releases held buttons, and waits for `omakai resume`.
- **Emergency stop and resume.** Run `omakai stop` or press `SUPER + ALT + ESCAPE` from anywhere on the desktop to pause desktop control and cancel running turns. The stop is cooperative and takes under 20 ms: Omakai checks for it before every pointer step and during every pause, none longer than 10 ms, and releases any held mouse button. Desktop automation stays paused until you run `omakai resume` (or click Resume in the floating capsule or bar widget).
- **Constrained "Show me" markers.** `computer__annotate` renders numbered rings only (never arbitrary text or oversized boxes), vanishes as soon as a desktop action starts, and is always hidden during screenshots, approvals, secret prompts, and pause or emergency stop.
- **Own-surface guard and pending-approval lock.** Before dispatching pointer input, Omakai queries Hyprland layer surfaces (`j/layers`, failing closed on socket/parse error) and refuses targets on Omakai's interactive surfaces (`omakai-desktop-capsule`, `omakai-desktop-approval`, `omakai-desktop-mode-menu`). While any approval or secret request is pending in the daemon, agent-initiated pointer and keyboard input is locked out across all sessions.
- **Session tainting.** Screenshots, crops, snapshots, and window lists mark the session untrusted so non-computer tools (`shell`, `omarchy`, `hyprctl`, MCP) still require explicit approval.
- **Zero root.** Pointer events go directly over the Wayland compositor Unix socket using `zwlr_virtual_pointer_v1`, and pressed buttons are released automatically if a call fails or is cancelled.
- **No stuck prompt cache.** While `[computer] enabled = false`, zero tools are registered, no overlay signals are emitted, and the `computer-use` skill is hidden from the model.

## Desktop overlay, floating capsule, and voice

When `[computer] enabled = true`, the Quickshell bar plugin renders a click-through full-screen overlay (`omakai-desktop-overlay`) paired with content-sized interactive surfaces:

- **Pointer trails and target rings:** curved glide trails and target markers appear while Omakai acts, and hide automatically before screenshots (`hide_for_capture`).
- **Pointer-anchored approvals:** pending `computer__*` approvals open an interactive card near the target with **Allow**, **Always**, and **Deny** buttons (and `y`, `a`, `n` shortcuts).
- **Floating capsule (`SUPER + SHIFT + ALT + O`):** toggles the bottom-center capsule (`omarchy-shell omakai capsule`) with text input, a push-to-talk **Mic** button (`omakai voice --json`), an approval-mode selector (locked while acting), **Stop** / **Resume** controls, and a **"Do it for me"** button when "Show me" rings are visible.
- **Paused aura:** a 3 px crimson border marks the screen while desktop control is paused or emergency-stopped.

## Live desktop and voice page (`/screen`)

To watch and guide your Wayland desktop from Telegram (as a native Mini App) or WhatsApp (as a clickable HTTPS link), enable `remote_view` alongside Tailscale Serve (`omakaid --tailscale`):

```toml
[computer]
enabled = true
remote_view = true
# Optional: Fish Audio S2-Pro (or any OpenAI-compatible /v1/audio/speech endpoint) for neural voice replies
tts_url = "http://127.0.0.1:18440/v1"
tts_model = "fishaudio/s2-pro"
```

Send `/screen` in Telegram or WhatsApp (or let a `computer__*` tool run in that chat, which sends the button automatically) to receive a scoped HTTPS link (`/d/<token>`):

- **Live stream:** polls JPEG frames via `grim` only while the page is open.
- **Take control:** pauses agent-driven `computer__*` mutations and lets you tap, scroll, type, or send keys directly to the desktop (disabled on read-only channels, dry-run mode, or while another session has a pending approval/secret; automatically released after inactivity). Only one channel can control the desktop at a time. Releasing control or losing the link cancels input from that takeover. A change between read-only and writable access requires a new link.
- **Inline approvals:** shows pending approval prompts scoped to that channel right on the viewer with one-tap Allow, Always (when permitted), and Deny buttons.
- **Hands-free voice and talk-back:** tap **Talk** once to enable continuous hands-free listening (client-side Web Audio VAD auto-sends each spoken utterance after a brief pause to `POST /d/<token>/voice` for local `superwhisper` transcription). Toggle **Voice: On/Off** in the header for spoken replies (neural TTS via `[computer] tts_url`, falling back to `[voice.tts]` when enabled, or browser speech synthesis) with automatic echo gating while Omakai speaks.
- **Approval mode selector:** both the live desktop (`/d/<token>`) and live browser (`/s/<token>`) headers include an interactive **Ask / Auto / Bypass** selector (or a locked **Read-only** badge on read-only channels) that updates only that channel's mode in-place without mutating the desktop mode or touching `config.toml`.
- **Slash commands:** `/mode [ask|auto|bypass]` inspects or switches that channel's approval mode directly (without editing `config.toml`; read-only channels stay read-only), and `/clear` or `/new` starts a fresh conversation when no turn is active.
- **Stop:** activates desktop emergency stop (pausing desktop automation, cancelling active turns, and blocking remote desktop input until resumed) and revokes the link.
