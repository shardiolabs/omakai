# Omakai in the Omarchy Agents panel

`apply.sh` gives Omakai a line in the Agents bar panel (the built-in
`omarchy.agents` shell plugin). `remove.sh` takes it out. Nothing under `/usr`
is written and Omarchy's default agent is not changed.

Checked against Omarchy 4.5.0-3.

## How it gets there

The panel lists `~/.local/state/omarchy/agents/usage/*.json` and draws a
section for each record that is enabled, `ready`, and has something to show.
It does not care who wrote the file (`Agent.qml`: "a record that appears in the
usage directory is an agent, whoever wrote it"). Omarchy fills that folder from
collectors in `/usr/share/omarchy/bin/omarchy-agent-usage-*`, which a user
install cannot add to, so Omakai writes its own record:

| File | Installed to | Purpose |
|---|---|---|
| `omakai-agents-record` | `~/.local/share/omakai/agents-panel/` | Builds the record from `omakai status --json` and writes `usage/omakai.json`, only when it changed |
| `omakai-agents-panel.timer`, `.service` | `~/.config/systemd/user/` | Run it 5 seconds after login and every minute |

The panel watches the file, so a change shows without a refresh. Installed
files are recorded in `~/.local/state/omakai/install/created`, in
`install.sh`'s format.

## What the panel shows

One section, in the panel's own layout: the mark, the name **Omakai**, and on
the right the label below.

| Omakai is | Right-hand label | Beside the name |
|---|---|---|
| running a model | `Local · <recipe>`, for example `Local · inkling-2-mini-fast` | nothing |
| running, no model | `No model` | an info mark; hover: "No model is running. Pick one with `omakai model`." |
| not answering | `Not running` | an info mark; hover: "The Omakai daemon is not running. Start it with `omakai daemon start`." |
| not installed (no `omakai` command) | no section | |

`Local` is the `location` the daemon reports.

## Limitations

- **No terminal button for Omakai.** In 4.5.0 the panel has one terminal
  button, in its top corner, and it starts Omarchy's default agent
  (`omarchy-agent --pick`). There is no button per line. Open the chat from the
  Omakai bar widget, the Omarchy menu entry or the keybinding instead.
- **Omakai cannot be the default agent.** `omarchy-default-agent` and
  `omarchy-agent` each hold a fixed `case` list of agents. Writing `omakai` to
  `~/.config/omarchy/defaults/agent` would make `omarchy agent` fail with
  "Unsupported default agent: omakai", so `apply.sh` does not. The panel's
  starter tiles ("Make something cool") also go to the default agent, not to
  Omakai.
- **No Omakai mark.** The panel loads marks only from its own
  `assets/<id>.svg` under `/usr`. Omakai's line shows the panel's generic
  agents glyph.
- **No numbers.** There are no limit meters, no balance, and no tokens or
  prompts: `omakai status --json` reports none, so the record's stats are
  zero and Omakai adds nothing to the rotating summary at the top.
- **Up to a minute behind.** A model switch or a stopped daemon shows at the
  next timer run. Run `omakai-agents-record` by hand to update at once.
- **Not counted under "Local models".** That section counts turns found in the
  transcripts of Codex, pi, omp, opencode and a few other harnesses. It does
  not read Omakai's history, and `~/.config/omarchy/agents/local.json` only
  names providers inside those transcripts.
- **It ends the panel's empty state.** On a machine with no other agent, the
  panel used to open on the Claude, Codex or Grok sign-in choice. With
  Omakai's line it opens on the normal page; the `+` in the corner still
  offers the sign-in choice.
- The line can be hidden like any other, by setting
  `providers.omakai.enabled` to `false` in the Agents widget's settings.
- The `tierLabel` field is meant for a subscription plan. Omakai has none and
  uses it for the running model, because a record needs a label to get a
  section.

## What would need to change in Omarchy

For a real terminal button, a mark and default-agent support, the planned
upstream PR (`omarchy install ai omakai`) would add:

1. `omakai)` to the `case` lists in `bin/omarchy-agent` (the command to run,
   and how to pass a starting prompt) and `bin/omarchy-default-agent` (name
   and installer).
2. `omakai: "omakai"` in `Panel.qml`'s `harnesses` map. Newer Omarchy than
   4.5.0 draws a terminal button on each line from that map.
3. `shell/plugins/agents/assets/omakai.svg`.
4. `bin/omarchy-agent-usage-omakai`, a collector following
   `docs/agent-usage-collectors.md`, which replaces everything in this folder.

## Use

```
install/agents-panel/apply.sh           # install and write the line
install/agents-panel/apply.sh --check   # change nothing, report what is missing
install/agents-panel/remove.sh          # undo
```

`uninstall.sh` should call `remove.sh` before its own file step. That step
would delete the recorded files but leave the timer enabled and the line in
the panel.
