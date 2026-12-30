---
name: omarchy-packages
description: Install, remove, find or check software on Omarchy (Arch packages, AUR, web apps, browsers, editors, AI apps) and set default apps.
requires: [omarchy]
---

# Omarchy packages and apps

Code is a tool call written `tool: argument`. Example: `omarchy: default browser firefox` means call tool `omarchy` with command `default browser firefox`. Replace `<...>` with real values.

Installing needs the user's password. You cannot type it, so installs open a small terminal window where the user watches and enters it. Say so before you start.

## 1. Find the exact package name

Never guess a package name.

```
shell: pacman -Ss <word> | head -n 30
```

- Already installed? `shell: pacman -Q <package>` (an error means not installed).
- Details: `shell: pacman -Si <package>`
- Nothing found: search the AUR.

```
shell: yay -Ssa <word> | head -n 30
```

Several matches: show the best two or three and ask.

## 2. Install

Is there a ready Omarchy installer? Check this table first.

- Browser: `omarchy: install browser firefox` (also `chromium`, `chrome`, `brave`, `edge`, `zen`)
- Editor: `omarchy: install editor vscode` (also `zed`, `helix`, `emacs`)
- A web site as an app: `omarchy: webapp install "<Name>" <url> <icon-url>`
- A terminal program as an app: `omarchy: tui install "<Name>" "<command>" float <icon-url>`
- Anything else: search the installers with `omarchy: help install <word>`

Otherwise, an official Arch package (found by `pacman -Ss`):

```
omarchy: install app '<Display Name>' <package>
```

Example: `omarchy: install app 'GIMP' gimp`. Several packages go in one quoted argument: `omarchy: install app 'Media tools' 'ffmpeg yt-dlp'`.

An AUR package (found only by `yay -Ssa`):

```
omarchy: launch floating terminal with presentation "omarchy pkg aur add <package>"
```

Installers the tool refuses because they need the password (for example `install dev-env`, `install terminal`, `install service`, `install gaming`): open them in the terminal window the same way.

```
omarchy: launch floating terminal with presentation "omarchy install dev-env <language>"
```

Use this terminal form only for installing. Never for removing, updating or resetting.

## 3. Check and report

The terminal window closes when the user presses a key. Then check:

```
shell: pacman -Q <package>
```

Tell the user it is installed, or show the error.

## Default apps

- Browser: `omarchy: default browser firefox` (also `chromium`, `chrome`, `brave`, `edge`, `zen`)
- Terminal: `omarchy: default terminal ghostty` (also `alacritty`, `foot`, `kitty`)
- Editor: `omarchy: default editor code` (also `cursor`, `zed`, `helix`, `vim`, `emacs`, `nvim`)
- Coding agent: `omarchy: default agent <name>`
- Show the current choice: run the same call without the last word, for example `omarchy: default terminal`.
- The app must be installed first. If it is not, install it, then set the default.
- A file type (PDF, images): `shell: xdg-mime default <app>.desktop application/pdf`
- What handles a type now: `shell: xdg-mime query default application/pdf`

## Web apps

- `omarchy: webapp install "YouTube" https://youtube.com https://cdn.jsdelivr.net/gh/homarr-labs/dashboard-icons/png/youtube.png`
- Always pass name, URL and icon URL. With no arguments it asks questions you cannot answer.
- Remove one: `omarchy: webapp remove "<Name>"`

## Removing and updating: the user does it

You cannot remove packages, update the system or change channels. The tool refuses. Give the user the exact command to run in a terminal:

- Remove a package: `omarchy pkg remove` (a picker) or `omarchy pkg drop <package>`
- Remove an Omarchy-installed app: find it with `omarchy: help remove <word>`, then give the user that command. AI apps and their models have their own, for example `omarchy remove ai claude`.
- Put back the apps that came with the system: `omarchy: install preinstalls` (this one you can run).
- Update everything: `omarchy update`
- Check for updates yourself: `omarchy: update available`

## Rules

- Search first, install second, check third.
- Do not call `pacman -S`, `yay -S` or `sudo` in `shell`. They wait for a password and hang.
- Do not run `omarchy: pkg install` or `omarchy: pkg aur install`. They are pickers for people.
- A package in neither pacman nor the AUR: say so. Suggest a web app if the software has a web version.
- Unsure which command exists: `omarchy: help <words>`.
