# Install and remove

## What you need

- Linux with systemd (desktop or headless). On an Omarchy desktop, Omakai also installs its bar widget, menu entries and Hyprland bindings and enables the `omarchy` and `hyprctl` tools. On any other Linux machine, it installs the binaries, skills, recipes and `systemd --user` service without requiring `pacman` or the AUR.
- Only when building from source: Rust 1.90 or later, `git`, a C toolchain (`gcc`) and `cmake` (for example on Arch/Omarchy: `sudo pacman -S rust git gcc cmake`).
- A model. Any one of:
  - a local model run by [Keystone](https://github.com/shardiolabs/keystone), which `omakai model setup` sets up for you (see [A local model](#a-local-model)),
  - Omarchy's local models (`omarchy models`),
  - an OpenAI-compatible endpoint, local or remote.

## Install

```
curl -fsSL https://labs.shardio.ai/omakai/install.sh | bash
```

This downloads the latest release, checks its checksum and runs its installer. When there is no release for your machine, or the release cannot be downloaded or unpacked, it clones the repository and builds it, which needs [what a source build needs](#what-you-need). Two things stop it instead, with nothing built from source: a download that does not match its checksum, which is never unpacked, and a release whose installer itself fails, which ends with that error. Options go after `bash -s --`, for example `... | bash -s -- --no-bind`. Set `OMAKAI_FROM_SOURCE=1` to build from source anyway, or `OMAKAI_VERSION=0.1.0` to pick a release.

Or build it yourself:

```
git clone https://github.com/shardiolabs/omakai
cd omakai
cargo build --release -p omakaid -p omakai-cli
install/install.sh --from-dir .
```

Run it as your user, not as root. Running it again is safe: each step first looks at what is already there. On non-Omarchy machines, the bar widget, menu, launcher, Agents panel and Hyprland `bindings.lua` steps are skipped cleanly (including under `install.sh --check`).

On a headless server or SSH host (`DISPLAY` and `WAYLAND_DISPLAY` unset), enable user lingering so `omakai.service` and scheduled trigger timers stay active without an open login session:

```
loginctl enable-linger "$USER"
```

| Option | Effect |
|---|---|
| `--now` | Install (the default) |
| `--check` | Change nothing; list what is missing |
| `--from-dir <path>` | Install a local build |
| `--from-release <url-or-file>` | Install a release tarball, from an `https://` URL or a local file |
| `--sha256 <hex>` | With `--from-release`: refuse the tarball unless it has this SHA-256 checksum |
| `--bind "<keys>"` | Use other keys for the chat (default `SUPER + ALT + O`). `SUPER + SHIFT + ALT + O` for the floating capsule and `SUPER + ALT + ESCAPE` for the emergency stop are added too, each unless its keys are already taken |
| `--no-bind` | Add no keybindings |
| `--with-keystone` | When no model can be used yet, run `omakai model setup` (Keystone, a llama.cpp engine, the model) without offering it first. It still asks before each of its steps |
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

## What it puts where

| What | Where |
|---|---|
| `omakai`, `omakaid` | `~/.local/bin` |
| Skills | `~/.local/share/omakai/share/skills` |
| Model recipes | `~/.local/share/omakai/share/recipes` |
| The uninstaller | `~/.local/share/omakai/share/install/uninstall.sh` |
| User service | `~/.config/systemd/user/omakai.service` |
| Bar widget and desktop overlay | `~/.config/omarchy/plugins/omakai.assistant` (`BarWidget.qml`, `DesktopOverlay.qml`, `logo.svg`) |
| App launcher entry and icon | `~/.local/share/applications/omakai.desktop` and `~/.local/share/icons/hicolor/scalable/apps/omakai.svg` |
| Menu entries | a marked block in `~/.config/omarchy/extensions/omarchy-menu.jsonc` |
| Window rules and keybindings | a marked block in `~/.config/hypr/bindings.lua` (or `~/.config/hypr/bindings.conf`): `SUPER + ALT + O` (chat), `SUPER + SHIFT + ALT + O` (floating capsule), `SUPER + ALT + ESCAPE` (emergency stop, which runs `omakai stop` by its full path so that it works when Hyprland's `PATH` has no `~/.local/bin`) |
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

From a checkout, `install/uninstall.sh` does the same. It removes what the installer wrote and puts originals back.

If you ran `omakai sudo setup`, the uninstaller also runs `omakai sudo remove`, which asks for your password, so that the root helper and its sudoers rules do not stay behind. Where it cannot (no terminal, or the password was not given), it says so and prints the command that removes them:

```
sudo rm -f /etc/sudoers.d/omakai-root /etc/sudoers.d/zz-omakai-update-window /etc/sudoers.d/zz-omakai-all /usr/local/lib/omakai/omakai-root /usr/local/lib/omakai/full-update
```

Your Omakai data stays: settings, skills and triggers in `~/.config/omakai`, and sessions, Spaces and their artifacts, downloaded recipes and the llama.cpp build in `~/.local/share/omakai` and `~/.local/state/omakai`. To remove those as well, run the uninstaller with `--purge` instead:

```
~/.local/share/omakai/share/install/uninstall.sh --purge
```

Keystone and the models in `~/models` are never removed; the uninstaller says how to remove them.
