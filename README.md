<img src="docs/header.svg" width="545" alt="Omakai">

A local-first personal assistant for the Omarchy desktop.

Omakai runs a small model on your own machine and uses it to operate your desktop: change themes, install software, manage windows, find files, troubleshoot hardware and drivers, and run chores on a schedule. Nothing leaves the machine unless you point it at a remote model or connect a chat. Alpha.

![Omakai changing the theme from the bar and scheduling a chore from the chat, then the same from a chat on a phone](docs/demo.gif)

## Install

On an Omarchy desktop, as your user:

```
curl -fsSL https://raw.githubusercontent.com/alvaroinckot/omakai/main/install/get.sh | bash
```

It installs the latest release, or builds from source when there is none (that needs `git` and Rust). You also need a model: a local one run by [CapyCTL](https://github.com/edurdias/capyctl), which `omakai model setup` sets up for you, Omarchy's local models, or any OpenAI-compatible endpoint.

The installer sets up the user service, the bar widget, the menu entries and a keybinding (`SUPER + ALT + O`). To build it yourself or see what it changes, read [docs/install.md](docs/install.md). `~/.local/share/omakai/share/install/uninstall.sh` takes it all back.

## Use

| Where | How |
|---|---|
| Bar widget | Click it and type. Right-click for models and settings. |
| Chat window | `SUPER + ALT + O`, or `omakai` in a terminal |
| One question | `omakai "switch to a dark theme"` |
| Continue the last chat | `omakai -c` |
| Spaces & Artifacts | `/spaces`, `/artifacts`, `Ctrl+O` in chat, or `omakai space` |
| From your phone | WhatsApp or Telegram: `omakai channel add whatsapp` or `omakai channel add telegram --chat-id <ID>` |

Omakai asks before it changes anything. Answer in the popup, the chat, or the notification.

```
omakai status                     what is running
omakai model                      pick a model
omakai model setup                set up a local model where there is none, asking before each step
omakai model browse               see more model recipes to add
omakai model keep always|smart    keep the model loaded, or let it sleep while unused
omakai yolo on|off                stop or resume asking for approval
omakai mode ask|auto|yolo         or let a decision model answer the plain steps (auto)
omakai skill list                 what it knows how to do
omakai space list                 persistent project workspaces and artifacts
omakai trigger list               what it does on a schedule
omakai channel                    chats that reach it (WhatsApp, Telegram)
omakai vault                      local credential vault (metadata and secrets)
omakai doctor                     check the setup
```

## Documentation

- [Install and remove](docs/install.md)
- [Using Omakai](docs/usage.md): chat, approvals, auto mode, yolo, sessions
- [Models](docs/models.md): sources, switching, sleeping and speed; ask Omakai to find, add, write or switch to a model
- [Skills](docs/skills.md): what ships, and teaching it new ones
- [Spaces and Artifacts](docs/spaces.md): persistent workspaces, versioned artifacts, and the preview panel
- [Triggers](docs/triggers.md): chores on a schedule
- [Channels](docs/channels.md): reach it from WhatsApp or Telegram
- [MCP servers](docs/mcp.md)
- [Browser navigation](docs/browser.md): navigate pages, read snapshots, click and fill forms
- [Credential vault](docs/vault.md): origin-bound secrets outside the model context
- [Sub-agents](docs/sub-agents.md): hand big reads to fresh conversations and keep only their results, when you turn it on
- [Commands as root](docs/sudo.md): package installs, system updates and service restarts, when you turn it on
- [Configuration](docs/configuration.md): every setting and file
- [Benchmark](docs/benchmark.md): pass rates and speed by model, and what the skills add

## License

MIT. Omakai is an independent project and is not affiliated with or endorsed by Omarchy.
