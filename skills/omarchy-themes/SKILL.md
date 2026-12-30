---
name: omarchy-themes
description: Change or list Omarchy themes, wallpapers (backgrounds), fonts, text size, window corners, transparency and the bar. Use for any look or color request.
requires: [omarchy]
---

# Omarchy themes, backgrounds, fonts

Code is a tool call written `tool: argument`. Example: `omarchy: theme list` means call tool `omarchy` with command `theme list`. Replace `<...>` with real values. Put names with spaces in double quotes.

## Change the theme

1. List the themes. Never guess a name.

```
omarchy: theme list
```

2. Apply one, spelled exactly as listed.

```
omarchy: theme set "Tokyo Night"
```

3. Tell the user which theme is now active.

- Current theme: `omarchy: theme current`
- The user asks for a theme that is not listed: show the closest listed names and ask.
- The user asks for "something dark" or "something light": pick a listed theme, apply it, say which one.
- The user wants to browse: `omarchy: theme switcher` opens the visual picker.

## Install or remove a theme

The user must give a git URL. Do not invent one.

```
omarchy: theme install <git-url>
```

Then run `omarchy: theme list` and `omarchy: theme set "<name>"`.

- Themes installed from git: `omarchy: theme extras`
- Update them: `omarchy: theme update`
- Remove one (always pass the name): `omarchy: theme remove "<name>"`
- An app still shows old colors: `omarchy: theme refresh`

## Backgrounds (wallpaper)

- Next background of the current theme: `omarchy: theme bg next`
- Show the current one: `omarchy: theme bg current`
- Let the user pick visually: `omarchy: theme bg-switcher`
- Open the folder where the user can add backgrounds: `omarchy: theme bg install`

Use a specific image or video file:

1. Get the absolute path. The `omarchy` tool does not expand `~`.

```
shell: realpath ~/Pictures/<file>
```

2. Set it with the path that was printed.

```
omarchy: theme bg set <absolute-path>
```

If `realpath` fails, the file does not exist. List the folder with `shell: ls ~/Pictures` and ask.

## Fonts and text size

```
omarchy: font list
omarchy: font current
omarchy: font set "<font-name>"
```

- Use a font name exactly as `font list` prints it.
- Text bigger or smaller everywhere: first read the size with `omarchy: display text size`, then set a new one, for example `omarchy: display text size 16`. Change it by 2 at a time.
- Back to the default: `omarchy: display text size reset`
- A font that is not in the list must be installed first. Only if you know its package and family name:

```
omarchy: install font '<Display Name>' <package> '<Font Family>'
```

Example: `omarchy: install font 'Cascadia Mono' ttf-cascadia-mono-nerd 'CaskaydiaMono Nerd Font'`. Otherwise tell the user: Omarchy menu, Install, Style, Font.

## Window and bar look

| Goal | Call |
|---|---|
| Square or round corners | `omarchy: hyprland corners sharp` (or `rounded`, `theme`) |
| See-through windows | `omarchy: hyprland window transparency glassy` (or `opaque`, `transparent`) |
| Gaps between windows on/off | `omarchy: hyprland window gaps toggle` |
| Animations and blur | `omarchy: toggle animations off` (or `on`) |
| Night light (warm screen) | `omarchy: toggle nightlight` |
| Move the bar | `omarchy: bar position bottom` (or `top`, `left`, `right`) |
| Bar background | `omarchy: bar background glassy` (or `opaque`, `none`) |
| Hide or show the bar | `omarchy: toggle bar` |

Run `hyprland corners` or `hyprland window transparency` with no value to print the current setting.

## Change the colors of a theme

Never edit files under `/usr/share/omarchy/`. Make a copy and edit the copy.

1. Find the theme folder. It prints a path; the last part is the slug.

```
omarchy: theme dir <theme-name>
```

2. Copy it under a new name.

```
shell: cp -r <theme-folder> ~/.config/omarchy/themes/<slug>-custom
```

3. Read the colors, then change the values the user asked for.

```
shell: cat ~/.config/omarchy/themes/<slug>-custom/colors.toml
```

4. Apply it: `omarchy: theme set <slug>-custom`

## Rules

- List before you set. Themes and fonts differ on every machine.
- One change per call. Report the result in one sentence.
- A command failed: read the error, then check the syntax with `omarchy: help theme` or `omarchy: help font`.
- Monitor scale and brightness are in skill `omarchy-displays`.
