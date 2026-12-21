# install

The installer (`install.sh`), the one-line installer (`get.sh`), the uninstaller, the service unit, the menu and keybinding snippets, release packaging (`make-release.sh`, `aur/`) and `RELEASING.md`.

- The installer runs as the desktop user, never with sudo, and can be run again safely: each step first looks at what is already there. `--check` changes nothing at all.
- It edits files the user owns (keybindings, the menu). Add only marked lines, leave an entry the user wrote alone, and have `uninstall.sh` remove exactly what was added. Every new thing the installer puts down needs its removal in the same change.
- `get.sh` is piped into a shell. Everything runs from `main` at the end so a download cut short runs nothing; a release is checked against its checksum before it is unpacked; only HTTPS is used. Keep all three.
- `get.sh` builds from source only when a release is missing, cannot be downloaded or cannot be unpacked. A download that does not match its checksum stops with an error (`die`), and so does a release whose `install.sh` ran and failed, with that exit code: neither is followed by a source build. A release asked for with `OMAKAI_VERSION` is that release or nothing.
- The emergency stop binding runs `omakai` by its full path (`@OMAKAI@` in `hypr-bindings.lua`, filled in by `stop_command`), as the unit's `ExecStart` names `omakaid`: Hyprland's `PATH` often has no `~/.local/bin`. An existing block that runs plain `omakai stop` keeps its keys and gets the path.
- What `omakai sudo setup` put on the machine as root is removed by `uninstall.sh` through `omakai sudo remove`, before the binaries go. When that cannot run, the script prints the `sudo rm -f` command, and never runs `sudo` on paths itself. The paths there must match `crates/omakai-cli/assets/root-setup.sh`.
- The bar keeps old widget code until the shell restarts. The installer restarts it only when the widget files changed.
- `skills/`, `recipes/` and `shell-plugin/` are shipped as whole trees by `make-release.sh` and the installer (`shell-plugin/` requires `manifest.json`, `BarWidget.qml`, `DesktopOverlay.qml` and `logo.svg`). A new top-level tree the daemon needs must be added to both and to the AUR package.
- Default Hyprland keybindings (`SUPER + ALT + O` chat, `SUPER + ALT + ESCAPE` emergency stop, `SUPER + SHIFT + ALT + O` floating capsule) must avoid Omarchy's built-in defaults (`SUPER + ESCAPE` System menu, `SUPER + SHIFT + SPACE` Toggle top bar). `install.sh` checks `keys_taken` independently for each binding and upgrades existing marker blocks in both `bindings.lua` and `bindings.conf`.
- Releases are cut only from `main`, after CI is green, by pushing a `v<version>` tag; `RELEASING.md` has the steps. The version is set in `Cargo.toml` and in `shell-plugin/manifest.json` together.
- The installer sets up no model itself. At the end it asks `omakai model setup --check` whether a model can be used; when none can, it offers `omakai model setup` (one question, only on a terminal; `--with-keystone` / `--with-capyctl` skips that question, `--no-model` skips the model altogether). Everything that command installs is asked about by the command, not here: never add a download of Keystone (formerly CapyCTL), llama.cpp or a model to a script. What it set up is the user's and other programs' too, so `uninstall.sh` names it and leaves it.
- Scripts hold no machine paths, user names or addresses. Messages follow the same rule as the CLI: what happened, what to do next, the command to run.

Check: `bash -n install/install.sh install/get.sh install/uninstall.sh install/make-release.sh`, `cargo test -p omakai-cli --test installer` (what `--check` says about the model, with a stub `omakai`), and `install/install.sh --check` on a desktop.

When an option or a step changes, update `docs/install.md` and the install line in the README.
