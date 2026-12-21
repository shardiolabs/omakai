# Commands as root

Omakai runs nothing as root unless you turn this on. Turned on, it can do three things as root, and only these, unless you also allow [the full update](#the-full-update) or [all of root](#all-of-root):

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
omakai sudo remove    remove the program and the rules (asks for your password)
```

`omakai sudo` checks that sudo really runs without a password for what `config.toml` turns on, and names the setup command when it does not. `setup` and `remove` keep `config.toml` in step: what a setup leaves out, and everything on `remove`, is set to `false` under `[sudo]` (`full_update`, `all`), and the rest of the file is not touched. Restart the daemon after either.

## How it is kept narrow

- Omakai reads the line the model wrote and accepts it only when it is exactly one of the three, alone on the line: no second command, no pipe, no redirect, no quotes, no path, no option other than `--noconfirm` and `--needed`. A name is a package or unit name: letters, digits and `@._+:-`.
- The line is not run. Omakai calls `omakai-root` with `install`, `update` or `restart` and the names, and that program checks the names again before it runs `pacman` or `systemctl`.
- Only a service is restarted, named plainly or with `.service`: a target, slice, socket, timer or mount is refused (`poweroff.target`, `user.slice`).
- A service whose restart would end your session or power the machine off is refused: the display manager, `systemd-logind`, `dbus`, a `getty@`, `autovt@` or `user@` unit, `systemd-poweroff`, `systemd-reboot`, `systemd-halt`, `systemd-kexec`, `systemd-suspend`, `systemd-hibernate`, `emergency`, `rescue`.
- A trigger never runs anything as root, whatever it is allowed. A read-only channel does not either.

## What to know before turning it on

- **It follows bypass.** A root command is asked about like any other shell command: at the desktop, or in the chat for a channel. With `omakai bypass on`, or a channel set to bypass, it runs without asking. If you also set `ask_after_untrusted = false`, text on a web page the model has just read can get a package installed or a service restarted with nobody asked.
- **The rule is for your user, not for Omakai alone.** Any program running as you can call `omakai-root` and install a package from your configured repositories, update the system or restart a service, without a password. It cannot do anything else as root through it.
- **A root command cannot be stopped.** Once `pacman` is running as root, `stop` in a chat or Esc in the terminal ends the turn but not the command. It runs for at most `timeout_secs` as far as Omakai waits, then Omakai reports it as still running.
- `pacman` runs with `--noconfirm`: it does not ask which provider or whether to replace a package, it takes the default.

## The full update

`sudo pacman -Syu` updates the packages from the repositories. `omarchy update` does more: a snapshot first, the keyring, Omarchy's migrations, AUR packages, a check that the machine still boots. It cannot be made one of the three, because the updater runs as you and calls `sudo` itself for some twenty different things, and it runs your `post-update` hook and AUR builds while it does.

You can allow it as well. It is a separate choice with a larger cost:

```
omakai sudo setup --full-update
omakai daemon restart
```

```toml
[sudo]
enabled = true
full_update = true
```

Then asking for an update, at the desktop or from a channel, runs `omarchy update -y`:

1. The root program writes `/etc/sudoers.d/zz-omakai-update-window`: your user may run anything as root without a password. The rule carries its own end, 2 hours 15 minutes later, after which sudo ignores it.
2. Omakai runs the update as you and waits for up to 2 hours.
3. The root program removes the rule, whether the update worked, failed or was stopped.

Should the daemon be killed during an update, it removes the rule when it next starts; the rule also ends by itself.

What this means:

- **While an update runs, your user is root.** Every program running as you can use `sudo` without a password until the rule is removed, not only the updater.
- **Any program running as you can start that**, by calling the root program, without Omakai and without being asked. On a machine with the full update allowed, your user account is as good as root. Allow it only where that is acceptable: a laptop only you use, not a shared machine.
- It follows bypass like the other root commands, never runs from a trigger or a read-only channel, and is asked about with those words: "until it ends this user can run anything as root".
- Stopping the turn stops the update like closing its terminal would: packages can be left half updated. Run `omarchy update` in a terminal to finish.
- The update does not reboot. When it says a reboot is needed, that is yours to do.
- Running `omakai sudo setup` again without `--full-update` takes the permission away and sets `full_update = false`; so does `omakai sudo remove`.

## All of root

The three commands are not enough for some work: setting up hardware, editing files under `/etc`, loading a kernel module, reading `dmesg`. Each of those means copying a command into a terminal. You can instead let Omakai use `sudo` for anything:

```
omakai sudo setup --all
omakai daemon restart
```

```toml
[sudo]
enabled = true
all = true
```

`setup --all` adds one more rule, `/etc/sudoers.d/zz-omakai-all`: your user may run anything as root without a password. Then:

- A shell command with `sudo` in it runs as the model wrote it, pipes and all.
- Omarchy commands that need root (`omarchy pkg add`, for one) run in the `omarchy` tool.
- `omarchy update` runs as it is, with nothing opened or closed around it.
- The model is told that `sudo` works here, so it stops handing you commands to paste.

What this means:

- **Your user is root, always.** Every program running as you can use `sudo` without a password, with or without Omakai. This is the same as writing `NOPASSWD: ALL` for yourself.
- **It follows bypass.** With bypass on, or a channel set to bypass, a root command runs without asking you. If `ask_after_untrusted` is also off, text on a web page the model has just read can end in a command run as root. Keep one of the two on unless you accept that.
- It never runs from a trigger or a read-only channel, and `auto` mode never answers for it: you are asked, or bypass decides. The same holds for a command that opens a new window (`omarchy launch ...`) and for one started through `systemd-run` or `uwsm app`, because what runs there could use `sudo` without the word being in the command.
- A command started as root cannot be stopped from the chat. Omakai tells the model it may still be running, so it is not started twice.
- Running `omakai sudo setup` again without `--all` takes the rule away and sets `all = false`; so does `omakai sudo remove`.

### What stays refused

With or without `sudo`, however the command is quoted or wrapped:

- **Disks.** `mkfs`, `wipefs`, `dd of=/dev/...`, and writing to a disk by other means: a redirect, `tee`, `cp` or `mv` onto it, `shred`, `blkdiscard`, `mkswap`, `fdisk`, `cfdisk`, `gdisk` (`fdisk -l` is fine), `sgdisk --zap-all`, `parted mklabel` or `rm`, `cryptsetup luksFormat` or `erase`, `nvme format`, `hdparm --security-erase`. A disk is `/dev/sd*`, `/dev/nvme*`, `/dev/vd*`, `/dev/hd*`, `/dev/mmcblk*`, `/dev/mapper/*`, `/dev/disk/*`, `/dev/dm-*`, `/dev/md*`, `/dev/loop*`.
- **Deleting or re-owning far too much.** `rm -r`, `find ... -delete` or `-exec rm` without a `-name`, and `chmod -R`, `chown -R` on `/`, a directory right under it (`/usr`, `/etc`), your home directory, or `.`.
- **Power.** `shutdown`, `reboot`, `poweroff`, `halt`, `init 0` and `6`, `systemctl poweroff`, `reboot`, `halt`, `kexec`, `soft-reboot`, `rescue`, `emergency`, starting or isolating the targets of those names, and `/proc/sysrq-trigger`. `systemctl suspend` and `hibernate` are asked about.
- **Locking you out.** `passwd -l` and `-d`, `usermod -L` and `-e`, `chage -E`, `userdel`, `visudo`, `sudoedit`, and writing, moving or removing `/etc/sudoers`, anything in `/etc/sudoers.d`, `/etc/shadow` or `/etc/passwd`. Reading them is asked about.
- **Code nobody read.** Piping a download into a shell.
- **A root shell.** `sudo -i`, `sudo -s`, `sudo bash` with nothing to run, and a shell or interpreter that would take its commands from a pipe or a redirect (`... | sudo sh`, `sudo sh < file`). Write the command after `sudo`, or name a script file.
- **A root command that cannot be read.** A variable, a substitution or a pattern where the program stands (`sudo $x`, `sudo $(...)`), and an `rm` as root with a variable in its options or paths.
- **Other ways to root.** `su`, `doas` and `pkexec`, because they would wait for a password. `sudo` inside a command for a new window.
- Omarchy's destructive commands (reinstall, reset, factory reset), and anything under `~/.ssh`.

As root these rules look at every word of the command, not only at the program, so a harmless line that names one (`sudo man mkfs`) is refused too. Run that one yourself.

These rules stop the obvious. They are not a sandbox: a script or a program run as root can do anything, and with bypass on nobody reads it first.

## Settings

```toml
[sudo]
enabled = false      # let the shell tool run the three root commands
full_update = false  # also let `omarchy update` run; needs `omakai sudo setup --full-update`
all = false          # let any command use sudo; needs `omakai sudo setup --all`
timeout_secs = 1800  # how long Omakai waits for one of the three; the full update gets 2 hours
```
