<p align="left">
  <img src="docs/header.svg" width="424" alt="Omakai">
</p>

**Your local-first desktop assistant for Omarchy.**

Omakai puts a model you own in charge of everyday desktop work — switching themes, managing Hyprland windows, browsing the web, building versioned Spaces & Artifacts, and running scheduled chores — without handing your machine to the cloud. Reach it from your status bar, terminal, or phone over Telegram and WhatsApp. Every system change asks for your approval first.

![Omakai changing the theme from the bar and scheduling a chore from the chat, then the same from a chat on a phone](docs/demo.gif)

---

## Why Omakai

- **Runs on your hardware.** Drive a local model through [Keystone](https://github.com/shardiolabs/keystone) (formerly CapyCTL), Omarchy's built-in models, or any OpenAI-compatible endpoint — or ask Omakai to find, add, write, or switch to a local model. Nothing leaves your computer unless you point it at a remote model or connect a chat channel.
- **Operates your desktop and browser.** Native `omarchy`, `hyprctl`, and sandboxed `shell` tools cover system tasks, while optional CDP browser navigation handles web pages, snapshots, and form filling.
- **Control from your phone — live.** Chat over Telegram or WhatsApp, steer active turns mid-flight, browse Spaces, or watch Omakai's browser live over Tailscale HTTPS with inline approvals and one-tap human takeover.
- **Spaces & versioned Artifacts.** Organize ongoing work into persistent project Spaces with versioned HTML, Markdown, CSV, JSON, and SVG artifacts viewed in a sandboxed live preview panel.
- **Approval-first, never reckless.** Every mutating action is classified as `ReadOnly`, `Ask`, or `Deny`. Keep full manual control (`ask`), let a separate decision model approve routine steps (`auto`), or go hands-off (`yolo`). Credentials live in an origin-bound local vault outside the model context.

---

## Install

On an Omarchy desktop, as your user:

```bash
curl -fsSL https://raw.githubusercontent.com/alvaroinckot/omakai/main/install/get.sh | bash
```

The installer downloads the latest release (or builds from source with `git` and Rust), sets up the `omakai.service` user service (running `omakaid`), installs the Omarchy bar widget and menu entries, and binds `SUPER + ALT + O` to the chat window. You also need a model: a local one run by [Keystone](https://github.com/shardiolabs/keystone) (formerly CapyCTL), Omarchy's local models, or any OpenAI-compatible endpoint. Set up a local model with:

```bash
omakai model setup
```

To build from source or inspect every file the installer touches, see [docs/install.md](docs/install.md). Remove everything cleanly anytime with `~/.local/share/omakai/share/install/uninstall.sh`.

---

## Quick start

| Surface | How to open |
|---|---|
| **Bar widget** | Click the samurai in your Omarchy bar to ask, approve, or switch Spaces; right-click for models and settings; middle-click for chat |
| **Terminal chat** | Press `SUPER + ALT + O`, or run `omakai` (`omakai -c` continues your last session) |
| **One-shot command** | `omakai "switch to a dark theme"` |
| **Spaces & Artifacts** | `/spaces`, `/artifacts`, `Ctrl+O` in chat, or `omakai space` |
| **Phone (Telegram / WhatsApp)** | `omakai channel add telegram --chat-id <ID>` or `omakai channel add whatsapp` |

```text
omakai status                     check daemon, model, and approval mode
omakai model                      switch active model
omakai model setup                set up a local model step by step
omakai model browse               browse downloadable model recipes
omakai model keep always|smart    keep the model loaded or sleep while idle
omakai yolo on|off                stop or resume asking for approval
omakai mode ask|auto|yolo         choose manual approvals, decision model, or yolo
omakai skill list                 list built-in and custom skills
omakai space list                 manage persistent Spaces and versioned Artifacts
omakai trigger list               schedule recurring chores
omakai channel                    connect WhatsApp or Telegram
omakai vault                      manage origin-bound local credentials
omakai doctor                     verify your installation
```

---

## Documentation

| Guide | Covers |
|---|---|
| [Install and remove](docs/install.md) | Release install, building from source, uninstalling |
| [Using Omakai](docs/usage.md) | Chat TUI, approvals, auto mode, yolo, sessions |
| [Models](docs/models.md) | Keystone (formerly CapyCTL), Omarchy models, endpoints, sleeping, speed; ask Omakai to find, add, write or switch to a model |
| [Browser navigation](docs/browser.md) | Headless/managed Chrome, snapshots, site permissions, live takeover |
| [Computer use](docs/computer-use.md) | Inspect and drive native Wayland/Hyprland applications |
| [Channels](docs/channels.md) | Telegram bots, WhatsApp Agents, steering, `/mode`, `/spaces`, live browser view |
| [Spaces and Artifacts](docs/spaces.md) | Persistent workspaces, versioned artifacts, live preview panel |
| [Skills](docs/skills.md) | Built-in skills and authoring your own |
| [Triggers](docs/triggers.md) | Unattended scheduled chores with strict allowlists |
| [MCP servers](docs/mcp.md) | Stdio and HTTP MCP servers, OAuth |
| [Credential vault](docs/vault.md) | Origin-bound secrets outside the model context |
| [Sub-agents](docs/sub-agents.md) | Hand big reads to fresh conversations and keep only their results, when you turn it on |
| [Commands as root](docs/sudo.md) | Opt-in root helper for package installs, updates, and service restarts |
| [Configuration](docs/configuration.md) | Every `config.toml` option and path |
| [Benchmark](docs/benchmark.md) | Graded task pass rates and speed across local models |

---

## License

MIT. Alpha software. Omakai is an independent project and is not affiliated with or endorsed by Omarchy.
