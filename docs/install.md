# Install and remove

## What you need

- An Omarchy desktop. Omakai's tools, widget and menu entries are built for it.
- Rust and `git`, only when building from source.
- A model. Any one of:
  - a local model run by [Keystone](https://github.com/shardiolabs/keystone) (formerly CapyCTL), which `omakai model setup` sets up for you (see [A local model](#a-local-model)),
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
| `--with-keystone` | When no model can be used yet, run `omakai model setup` (Keystone, a llama.cpp engine, the model) without offering it first (`--with-capyctl` is accepted as an alias). It still asks before each of its steps |
| `--no-model` | Skip choosing or setting up a model at the end |

## A local model

One command gets a local model working:

```
omakai model setup
```

It installs Keystone, runs it as a service, sets up llama.cpp and offers the model recommended for your machine. It asks before each step. The installer offers it at the end.

To do the same by hand, in this order:

1. Install Keystone: `curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh -s -- --systemd standalone`
2. Register a llama.cpp build: `keystone engine add <path to llama-server> --name llamacpp`. This comes before the service: Keystone does not start with no engine.
3. Run it as a service: `systemctl --user enable --now keystone-standalone`
4. Download and start the model: `omakai model use qwen4-35b-a3b-12gib` on a 12 GB+ GPU, or `omakai model use qwen4-35b-a3b-8gib` on an 8 GB GPU

Until Keystone is there, `omakai model list` shows Omakai's own models as `needs setup`, and `omakai doctor` says what is missing. See [Models](models.md).

A machine set up with CapyCTL (0.2.3 or later) keeps working as it is: Omakai finds `capyctl` and uses its `capyctl-standalone` service and its API key. Keystone does not take over CapyCTL's state, so nothing is moved for you; when both are installed, Keystone is used, and `omakai model setup` asks before it stops CapyCTL's service, which holds the same ports.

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
- When no model can be used yet, the installer offers to set up a local one, and `omakai model setup` does the same later: Keystone, a llama.cpp engine and the model, asking before each step. See [Set up a local model](models.md#set-up-a-local-model). `--check` lists what it would find missing.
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
