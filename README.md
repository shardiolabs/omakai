<p align="left">
  <img src="docs/header.svg" width="424" alt="Omakai">
</p>

**Your local-first assistant for Linux and the Omarchy desktop.**

Omakai puts a model you own in charge of everyday desktop and system work — shell automation, browsing the web, building versioned Spaces & Artifacts, running scheduled chores, and on Omarchy switching themes and managing Hyprland windows — without handing your machine to the cloud. Reach it from your status bar, terminal, or phone over Telegram and WhatsApp. By default, Omakai asks before changing your system.

![Omakai planning a trip to the Daytona 24 with a local model: the terminal chat, live browser control, Wayland computer use with an approval at the pointer, and a versioned Space artifact](docs/demo.gif)

---

## Why Omakai

- **Runs on your hardware.** Drive a local model through [Keystone](https://github.com/shardiolabs/keystone), Omarchy's built-in models, or any OpenAI-compatible endpoint — or ask Omakai to find, add, write, or switch to a local model. Nothing leaves your computer unless you point it at a remote model or connect a chat channel.
- **Operates your desktop and browser.** Native `omarchy`, `hyprctl`, and sandboxed `shell` tools cover system tasks. Optional CDP browser navigation handles web pages, snapshots, and form filling, and optional zero-root Wayland computer use (`computer__*`, with AT-SPI2 accessibility grounding) drives native apps at a pointer speed you choose (`instant`, `fast`, or `human`).
- **Shows what it is doing.** With `[computer] enabled = true`, a click-through overlay marks pointer targets, puts each approval next to the thing it is about, and draws numbered "Show me" rings without touching your mouse or keyboard. `SUPER + SHIFT + ALT + O` toggles a floating capsule for text or local push-to-talk voice (`omakai voice`), and `SUPER + ALT + ESCAPE` stops desktop control at once (`omakai stop`).
- **Control from your phone — live.** Chat over Telegram or WhatsApp, steer active turns mid-flight, browse Spaces, watch Omakai's browser live over Tailscale HTTPS with inline approvals and one-tap human takeover, or send `/screen` to watch and guide the desktop itself, by voice if you like.
- **Spaces & versioned Artifacts.** Organize ongoing work into persistent project Spaces with versioned HTML, Markdown, CSV, JSON, and SVG artifacts viewed in a sandboxed live preview panel.
- **Choose how to approve changes.** Review changes yourself (`ask`), let a separate model judge routine steps (`auto`), or skip ordinary prompts (`bypass`). Protected actions such as typing in a terminal still ask. Review recent decisions with [`omakai audit`](docs/usage.md#approvals). Credentials stay in an origin-bound local vault outside the model context.
- **Limit what a turn can do.** [Execution budgets](docs/configuration.md#settings) cap tool calls, changes and active time, and stop repeated failures. On Linux, the optional Landlock write guard restricts where shell and vault commands can write.

---

## Requirements

- **Linux with systemd** (any systemd Linux desktop or headless server, with full bar widget, menu, `omarchy` and `hyprctl` integration on an Omarchy desktop). At startup `[system] profile = "auto"` selects `"omarchy"` when Omarchy is installed and `"generic"` otherwise.
- **A model.** Any one of:
  - **A local model, set up by `omakai model setup`.** An NVIDIA GPU with 8 GB of memory or more, 20 GB of RAM (16 GB with a 12 GB GPU) and about 25 GB of disk. The setup builds llama.cpp with CUDA and downloads the model, which needs the CUDA toolkit, `cmake`, `git`, a C++ compiler, `make` and `uv`: `sudo pacman -S cuda cmake git gcc make uv`. It names what is missing and installs no system package itself.
  - **Omarchy's local models** (`omarchy models`), on any machine that runs them.
  - **Any OpenAI-compatible endpoint**, local or remote, on any machine.

Building Omakai from source instead of installing a release also needs Rust 1.90 or later, `git`, a C toolchain and `cmake`.

---

## Install

As your user (never with `sudo`):

```bash
curl -fsSL https://labs.shardio.ai/omakai/install.sh | bash
```

The installer downloads the latest release and checks it against its checksum (or builds from source when there is no release for your machine), installs `omakai`, `omakaid`, bundled skills and recipes, and sets up the `omakai.service` user service. When Omarchy and Hyprland are present, it also installs the Omarchy bar widget, desktop overlay, menu entries and Hyprland bindings (`SUPER + ALT + O` for chat, `SUPER + SHIFT + ALT + O` for the floating capsule and `SUPER + ALT + ESCAPE` for emergency stop, skipping any key that is already taken). On a headless machine (`DISPLAY` and `WAYLAND_DISPLAY` unset), run `loginctl enable-linger $USER` so your user service and trigger timers stay active after logout. You also need a model: a local one run by [Keystone](https://github.com/shardiolabs/keystone), Omarchy's local models, or any OpenAI-compatible endpoint. Set up a local model with:

```bash
omakai model setup
```

To build from source or inspect every file the installer touches, see [docs/install.md](docs/install.md). Remove it anytime with `~/.local/share/omakai/share/install/uninstall.sh`. To report a security problem, see [SECURITY.md](SECURITY.md).

---

## Quick start

| Surface | How to open |
|---|---|
| **Bar widget** | Click the samurai in your Omarchy bar to ask, approve, or switch Spaces; right-click for models and settings; middle-click for chat |
| **Floating capsule & voice** | Press `SUPER + SHIFT + ALT + O` (or Capsule in the bar widget) to type, speak with the push-to-talk Mic, or answer approvals; press `SUPER + ALT + ESCAPE` for the emergency stop |
| **Terminal chat** | Press `SUPER + ALT + O`, or run `omakai` (`omakai -c` continues your last session) |
| **One-shot command** | `omakai "switch to a dark theme"` |
| **Spaces & Artifacts** | `/spaces`, `/artifacts`, `Ctrl+O` in chat, or `omakai space` |
| **Phone (Telegram / WhatsApp)** | `omakai channel add telegram --chat-id <ID>` or `omakai channel add whatsapp`, then send `/screen` for the live desktop and voice |

```text
omakai status                     check daemon, model, and approval mode
omakai model                      switch active model (press a to connect an endpoint)
omakai model connect [url]        connect to any OpenAI-compatible endpoint
omakai model setup                set up a local model step by step
omakai model browse               browse downloadable model recipes
omakai model keep always|smart    keep the model loaded or sleep while idle
omakai mode ask|auto|bypass       choose how changes are approved
omakai bypass on|off              skip or restore ordinary approval prompts
omakai audit                      review recent tool decisions
omakai stop / omakai resume       emergency-stop or resume desktop control
omakai voice [--max-secs N]       record a local push-to-talk clip and print its transcript
omakai skill list                 list built-in and custom skills
omakai space list                 manage persistent Spaces and versioned Artifacts
omakai trigger list               schedule recurring chores
omakai channel                    connect WhatsApp or Telegram
omakai vault                      manage origin-bound local credentials
omakai doctor                     verify your installation
```

---

## Enabling optional features

A new install has the chat and the `shell` tool (plus `omarchy` and `hyprctl` under the `omarchy` profile). The browser, desktop control and Space artifacts in the recording above, and the credential vault, are off until you turn them on. Add what you want to `~/.config/omakai/config.toml`:

```toml
[browser]
enabled = true       # browser__* tools: read and act on web pages
auto_launch = true   # start a separate Chromium with a profile of its own

[computer]
enabled = true       # computer__* tools, the desktop overlay and "Show me" rings

[spaces]
tools = true         # let the model read and write the artifacts of a Space

[vault]
enabled = true       # vault__* tools: credentials the model never sees
```

Then restart the daemon:

```bash
omakai daemon restart
```

| Setting | Also needs | Guide |
|---|---|---|
| `[browser]` | A Chromium-family browser: Chromium, Chrome, Brave or Vivaldi | [Browser navigation](docs/browser.md) |
| `[computer]` | `grim` and `wtype`, which Omarchy includes, and a model that reads images | [Computer use](docs/computer-use.md) |
| `[spaces] tools` | Nothing more. Spaces themselves work without it; this lets the model write artifacts | [Spaces and Artifacts](docs/spaces.md) |
| `[vault]` | Entries you add with `omakai vault add` | [Credential vault](docs/vault.md) |

**Images.** Screenshots for desktop control, `--image` and photos from a channel need a model that reads images. A local llama.cpp recipe does that only once you have downloaded its `mmproj` projector file and named it in the recipe; the steps are in [Models](docs/models.md#the-recommended-model). An endpoint that accepts OpenAI `image_url` parts needs nothing more.

---

## Documentation

| Guide | Covers |
|---|---|
| [Install and remove](docs/install.md) | Release install, building from source, keybindings, uninstalling |
| [Using Omakai](docs/usage.md) | Chat TUI, floating capsule, local voice, approvals, auto mode, bypass, sessions |
| [Models](docs/models.md) | Keystone, Omarchy models, endpoints, sleeping, speed; ask Omakai to find, add, write or switch to a model |
| [Browser navigation](docs/browser.md) | Headless/managed Chrome, snapshots, site permissions, live takeover |
| [Computer use](docs/computer-use.md) | Inspect and drive native Wayland/Hyprland applications, "Show me" rings, emergency stop, `/screen` live desktop |
| [Channels](docs/channels.md) | Telegram bots, WhatsApp Agents, steering, `/mode`, `/spaces`, `/screen`, live browser view |
| [Spaces and Artifacts](docs/spaces.md) | Persistent workspaces, versioned artifacts, live preview panel |
| [Skills](docs/skills.md) | Built-in skills and authoring your own |
| [Triggers](docs/triggers.md) | Unattended scheduled chores with strict allowlists |
| [MCP servers](docs/mcp.md) | Stdio and HTTP MCP servers, OAuth |
| [Credential vault](docs/vault.md) | Origin-bound secrets outside the model context |
| [Sub-agents](docs/sub-agents.md) | Hand big reads to fresh conversations and keep only their results, when you turn it on |
| [Voice and Fish Audio](docs/voice.md) | Native audio prompts for audio-capable models and streaming spoken replies |
| [Commands as root](docs/sudo.md) | Opt-in root helper for package installs, updates, and service restarts |
| [Configuration](docs/configuration.md) | Every `config.toml` option and path |
| [Benchmark](docs/benchmark.md) | Graded task pass rates and speed across local models |

---

## License

MIT. Alpha software. Omakai is an independent project and is not affiliated with or endorsed by Omarchy. Security reports: [SECURITY.md](SECURITY.md).
