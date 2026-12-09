---
name: find-files
description: Find files and folders by name, text inside, type, size or date ("where is", "find my", recent downloads, biggest files).
---

# Find files

Code is a tool call written `tool: argument`. Example: `shell: fd -i report ~` means call tool `shell` with that command. Replace `<...>` with real values. `~` is the user's home.

## Pick the search

| The user knows | Use |
|---|---|
| Part of the name | `fd` |
| Words inside the file | `rg` |
| Nothing about where it is, or it is outside home | `plocate` |
| Only "recent", "big", "that PDF" | `fd` with a filter (see Filters) |

Start in the likely folder. No hint: start in `~`. Always cap the output with `| head -40`, and say so if there may be more.

## By name: fd

```
shell: fd -i '<part of name>' ~ | head -40
```

- `-i` ignores case. The pattern is a regex and matches anywhere in the name: `fd -i 'invoice.*2026'`.
- Folders only: add `-t d`. Files only: `-t f`.
- By extension: `-e pdf`. Several: `-e jpg -e png`.
- Hidden files and folders (names starting with `.`, such as `~/.config`): add `-H`.
- Files that git ignores (`node_modules`, `target`, build output): add `-I`.
- Nothing found? Try again with `-H -I`, then a shorter pattern, then `plocate`.

## By text inside: rg

```
shell: rg -il '<words>' <folder> | head -40
```

- `-l` lists only file names. Drop `-l` and add `-n` to see the matching lines.
- `-i` ignores case. Exact text with symbols: add `-F`.
- `fd` looks in subfolders too. Keep it that way unless the user says "only this folder"; do not use `ls` or `-maxdepth 1` to count or list.
- Count: add `| wc -l`, for example `shell: fd -i -e jpg -e jpeg . <folder> | wc -l`.
- Hidden files in a folder: `shell: fd -HI -t f '^\.' <folder>`
- Only some files: `-g '*.md'`. Hidden files too: `--hidden`. Ignored files too: `--no-ignore`.
- PDFs and office files are not plain text: `rg` does not read them. Say so, or search by name instead.
- Never run `rg` on `/` or on all of `~` without `-l` and `| head`: the output is huge.

## Whole disk, instant: plocate

```
shell: plocate -i '<part of name>' | head -40
```

It reads an index made once a day, so files from the last hours may be missing. For those use `fd`. Several words must all match: `plocate -i word1 word2`.

## Filters (fd)

| Goal | Add |
|---|---|
| Changed in the last day / week | `--changed-within 1d` / `--changed-within 1w` |
| Older than a month | `--changed-before 4w` |
| Bigger than 100 MB | `-S +100M` |
| Smaller than 10 kB | `-S -10k` |
| Not deeper than 2 folders | `-d 2` |

Newest first (recent downloads):

```
shell: fd -t f . ~/Downloads --changed-within 1w -X ls -lt | head -20
```

Biggest files in a folder:

```
shell: fd -t f . <folder> -S +50M -X ls -lSh | head -20
```

How much space folders take:

```
shell: du -sh <folder>/* 2>/dev/null | sort -rh | head -15
```

## Where things usually are

| Looking for | Folder |
|---|---|
| Downloads, documents, pictures, videos, music | `~/Downloads`, `~/Documents`, `~/Pictures`, `~/Videos`, `~/Music` |
| Screenshots | `~/Pictures` (names start with `screenshot`) |
| Screen recordings | `~/Videos` |
| App settings | `~/.config/<app>` (hidden: use `-H`) |
| App data | `~/.local/share/<app>` (hidden) |
| Code | `~/Work`, `~/Projects` |

## Then show it

- Tell the user the full path of each match. Few matches: list them all. Many: list the best ones and give the count.
- Open a file with its default app: `shell: xdg-open '<path>'`
- Open the folder that holds it: `shell: xdg-open "$(dirname '<path>')"`
- What kind of file it is: `shell: file '<path>'`
- Size and date: `shell: ls -lh '<path>'`

Put paths in single quotes: names may contain spaces.

## Rules

- Searching only reads. Never delete, move or rename what you find unless the user asks for exactly that.
- Found nothing after three different searches: say what you tried and ask for one more detail (a word from the name, the file type, roughly when).
- Do not paste hundreds of paths. Summarise.
