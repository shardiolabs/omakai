# Security

Omakai runs commands on your desktop for a model, so a way around its approvals, its vault or its sandbox is a security problem. This page says how to report one.

## Reporting a vulnerability

Report it privately through GitHub Security Advisories:

https://github.com/shardiolabs/omakai/security/advisories/new

Do not open a public issue, pull request or discussion for it.

Include what lets us reproduce it:

- the Omakai version (`omakai --version`) and how it was installed (release, package or source);
- the settings that matter: the approval mode (`ask`, `auto` or `bypass`) and which of `[browser]`, `[computer]`, `[vault]`, `[sudo]`, `[sandbox]` and channels are on;
- the steps, what happened, and what you expected instead;
- what an attacker gains.

Leave real passwords, tokens and keys out of the report. Use example values.

## Scope

In scope:

- **The daemon (`omakaid`).** Something that runs without being asked when the risk policy says to ask or to refuse; a trigger, a channel or a read-only channel that does more than it was allowed; text the model read (a web page, a file, a window title, a chat message) that gets an action run unasked; access to the daemon's socket by another user.
- **The root helper.** Anything run as root through `omakai-root` or the rules `omakai sudo setup` writes, beyond what [Commands as root](docs/sudo.md) describes.
- **The vault.** A secret that reaches the model, a log, an error message or a site other than the one it is bound to.
- **The live viewers.** The browser live view, the desktop view (`/screen`) and the artifact viewer: opening or controlling one without its link or token, or reaching beyond what it serves.
- **The sandbox.** A `shell` command run under `[sandbox] shell = true`, or a local MCP server added with `--sandbox`, that writes or reaches outside what its sandbox allows.
- **The installer and releases.** `install.sh`, `get.sh`, `uninstall.sh` and the checksums of a release.

Out of scope:

- What a setting is documented to allow. `bypass` runs commands without asking, and `[sudo] all` gives your user root: both say so in the docs.
- A wrong or unhelpful answer from a model that crosses no approval.
- Attacks that already need your user account or root on the machine.
- Problems in Omarchy, Hyprland, a browser, a model or its runtime. Report those to their own projects.

## What to expect

- An answer within 7 days saying the report arrived, and whether we could reproduce it.
- A fix in a new release for a confirmed problem, and a published advisory that credits you unless you ask us not to.
- We ask that you keep the details private until the fix is released. We agree on the date with you.

Omakai is alpha software. Fixes go into the latest release only; update with the install command in the [README](README.md#install).
