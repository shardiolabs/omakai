# Sub-agents

A sub-agent is a fresh conversation Omakai starts to do one task for it, with the same tools. The conversation you are in gets back only the sub-agent's short answer, not everything it read. That is what they are for: a 32k-token model fills up fast when it searches many files, reads a long log or a large command output, and a few lines of result cost far less than the reading did.

They can also overlap a little. While one sub-agent waits on a slow command (a build, a download, a long search), another can use the model.

## Turn them on

Off by default. In `~/.config/omakai/config.toml`:

```
[subagents]
enabled = true
```

Then restart the daemon (`omakai daemon restart`). With it on, the model is offered the `sub-agents` skill and can find the `agent__run` tool; with it off, neither exists for the model and nothing it is sent changes.

## What it looks like

Ask for something that needs a lot of reading, or several separate lookups:

```
$ omakai "look up three things in ~/papers at once: the rent in the lease, the flight number in the Lisbon plan, and which invoice is unpaid"
· find_tools agent run sub-agents
· agent__run 3 tasks: Read ~/papers/lease.txt and return the monthly rent. | …
· agent 1 · shell grep -i rent ~/papers/lease.txt
· agent 2 · shell grep -i flight ~/papers/Trip*
· agent 3 · shell grep -il unpaid ~/papers/invoices/*
The rent is 1450 euros, the flight is TP1357, and invoice 2025-004 is unpaid.
```

Each step a sub-agent takes is shown with its number, in the chat, in one-shot output and in a trigger's log. In a channel the typing mark stays on while they work.

## The cost

The local model answers one request at a time, so sub-agents never think at the same moment. They take turns: one uses the model while the others run tools or wait. Two things follow:

- **They do not make thinking faster.** Several sub-agents that only think take as long as one conversation doing the same work, plus a little. They help when they save reading, or when one of them waits on a slow tool.
- **Switching costs time.** The model server keeps what it has read for one conversation at a time. Every new conversation starts with the same instructions, so those are read once, but each switch between sub-agents (or back to yours) makes it read that conversation's own messages again. A small question is faster asked directly; the skill tells the model so.

## Rules they follow

A sub-agent runs under the rules of the conversation that started it, never looser:

- It asks before every change, as that conversation would: at the desktop, or in the channel the request came from. The question says which sub-agent asks and for what (`Sub-agent 2 (find which logs mention…)`). Sub-agents of one request ask one question at a time. "Allow for this session" covers your conversation and its sub-agents together.
- Bypass, auto mode, a channel's approval mode, a read-only channel and a trigger's allow-list apply to it exactly as to its parent. A trigger's sub-agents ask nobody and run only what the trigger's `allow` list names.
- If your conversation had read untrusted content (an MCP tool's output, a web page), its sub-agents start out the same way, so their changes are asked about even with bypass on. If a sub-agent reads untrusted content, your conversation counts as having read it too.
- A sub-agent cannot start sub-agents.
- `stop` (or `Esc` in the chat) ends every sub-agent at once; the model is given what each had so far.
- A message you send while they work goes to your conversation, not to a sub-agent.

## Limits

| Setting | Default | What it limits |
|---|---|---|
| `max_parallel` | 2 | Sub-agents running at once, across everything the daemon is doing. Others wait for a free place. |
| `max_steps` | 20 | Model calls one sub-agent may make. Never more than `[agent] max_steps` (12 by default). |
| `timeout_secs` | 900 | How long one request to sub-agents may take; any still running then are stopped and say so. |

One request takes up to 6 tasks. Each answer the parent is given is cut at 1,500 bytes.

## Looking at what a sub-agent did

A sub-agent's conversation is kept like any other, but left out of `omakai sessions`. It shows in the full list, with where it came from:

```
$ omakai sessions --all
1a2b3c4d5e7001  1m  1 turn   agent:1a2b3c4d5e7000  agent 1: Read ~/papers/lease.txt and return…
1a2b3c4d5e7000  1m  1 turn   desktop               look up three things in ~/papers at once…
```

`omakai --resume <id>` opens it to read. It is never read ahead and never continued on its own.
