# Install and remove

## What you need

- An Omarchy desktop. Omakai's tools, widget and menu entries are built for it.
- Rust and `git`, only when building from source.
- A model source. Any one of:
  - [CapyCTL](https://github.com/edurdias/capyctl) running with a recipe,
  - Omarchy's local models (`omarchy models`),
  - an OpenAI-compatible endpoint, local or remote.

## Install

```
curl -fsSL https://raw.githubusercontent.com/alvaroinckot/omakai/main/install/get.sh | bash
```

This downloads the latest release, checks its checksum and runs its installer. When there is no release for your machine it clones the repository and builds it, which needs `git` and Rust. Options go after `bash -s --`, for example `... | bash -s -- --no-bind`. Set `OMAKAI_FROM_SOURCE=1` to build from source anyway, or `OMAKAI_VERSION=0.1.0` to pick a release.

Or build it yourself:

```
git clone https://github.com/alvaroinckot/omakai
cd omakai
cargo build --release -p omakaid -p omakai-cli
install/install.sh --from-dir .
```

Run it as your desktop user, not as root. Running it again is safe: each step first looks at what is already there.

| Option | Effect |
|---|---|
| `--now` | Install (the default) |
| `--check` | Change nothing; list what is missing |
| `--from-dir <path>` | Install a local build |
| `--from-release <url-or-file>` | Install a release tarball, from an `https://` URL or a local file |
| `--bind "<keys>"` | Use other keys for the chat (default `SUPER + ALT + O`) |
| `--no-bind` | Add no keybinding |
| `--with-capyctl` | When no model can be used yet, run `omakai model setup` without offering it first. It still asks before each of its steps |
| `--no-model` | Skip choosing or setting up a model at the end |

## What it puts where

| What | Where |
|---|---|
| `omakai`, `omakaid` | `~/.local/bin` |
| Skills | `~/.local/share/omakai/share/skills` |
| Model recipes | `~/.local/share/omakai/share/recipes` |
| The uninstaller | `~/.local/share/omakai/share/install/uninstall.sh` |
| User service | `~/.config/systemd/user/omakai.service` |
| Bar widget | `~/.config/omarchy/plugins/omakai.assistant` |
| Menu entries | a marked block in `~/.config/omarchy/extensions/omarchy-menu.jsonc` |
| Window rules and keybinding | a marked block in `~/.config/hypr/bindings.lua` |
| A line for Omakai in Omarchy's Agents panel | `~/.local/share/omakai/agents-panel/`, and `omakai-agents-panel.service` and `.timer` in `~/.config/systemd/user` |

A file the installer edits only gains a marked block, and is copied to `<file>.bak` once before the first change.

## After installing

- Pick a model: `omakai model`. The one recommended for your machine is marked; see [Models](models.md).
- When no model can be used yet, the installer offers to set up a local one, and `omakai model setup` does the same later: CapyCTL, a llama.cpp engine and the model, asking before each step. See [Set up a local model](models.md#set-up-a-local-model). `--check` lists what it would find missing.
- Optional: reach it from your phone with WhatsApp (`omakai channel add whatsapp`) or Telegram (`omakai channel add telegram --chat-id <ID>`). See [Channels](channels.md).

## Check

```
omakai doctor
omakai status
```

## Remove

```
~/.local/share/omakai/share/install/uninstall.sh
```

From a checkout, `install/uninstall.sh` does the same. It removes what the installer wrote and puts originals back. Your settings, skills and triggers in `~/.config/omakai` stay.
