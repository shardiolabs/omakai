# Commands as root

Omakai runs nothing as root unless you turn this on. Turned on, it can do three things as root, and only these:

| You ask for | Omakai runs |
|---|---|
| installing a package | `sudo pacman -S <packages>` |
| a system update | `sudo pacman -Syu` |
| restarting a system service | `sudo systemctl restart <units>` |

Everything else that needs root is still refused: removing packages, editing files under `/etc`, AUR helpers such as `yay`, `systemctl enable`, `start` or `stop`, a root shell. Omakai gives you the command to run yourself.

## Turn it on

```
omakai sudo setup
omakai daemon restart
```

`setup` asks for your password once, in the terminal. It installs a small program owned by root, `/usr/local/lib/omakai/omakai-root`, and one rule in `/etc/sudoers.d/omakai-root` that lets your user run that program without a password. Then it adds this to `config.toml`:

```toml
[sudo]
enabled = true
```

Omakai never sees or stores your password.

```
omakai sudo           say whether root is on and working
omakai sudo remove    remove the program and the rule (asks for your password)
```

## How it is kept narrow

- Omakai reads the line the model wrote and accepts it only when it is exactly one of the three, alone on the line: no second command, no pipe, no redirect, no quotes, no path, no option other than `--noconfirm` and `--needed`. A name is a package or unit name: letters, digits and `@._+:-`.
- The line is not run. Omakai calls `omakai-root` with `install`, `update` or `restart` and the names, and that program checks the names again before it runs `pacman` or `systemctl`.
- A service whose restart would end your session is refused: the display manager, `systemd-logind`, `dbus`, a `getty@` or `user@` unit.
- A trigger never runs anything as root, whatever it is allowed. A read-only channel does not either.

## What to know before turning it on

- **It follows yolo.** A root command is asked about like any other shell command: at the desktop, or in the chat for a channel. With `omakai yolo on`, or a channel set to yolo, it runs without asking. If you also set `ask_after_untrusted = false`, text on a web page the model has just read can get a package installed or a service restarted with nobody asked.
- **The rule is for your user, not for Omakai alone.** Any program running as you can call `omakai-root` and install a package from your configured repositories, update the system or restart a service, without a password. It cannot do anything else as root through it.
- **A root command cannot be stopped.** Once `pacman` is running as root, `stop` in a chat or Esc in the terminal ends the turn but not the command. It runs for at most `timeout_secs` as far as Omakai waits, then Omakai reports it as still running.
- `pacman` runs with `--noconfirm`: it does not ask which provider or whether to replace a package, it takes the default.

## Settings

```toml
[sudo]
enabled = false      # let the shell tool run the three root commands
timeout_secs = 1800  # how long Omakai waits for one of them
```
