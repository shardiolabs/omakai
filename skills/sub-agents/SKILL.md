---
name: sub-agents
description: Hand big reads (many files, long logs) or separate lookups to sub-agents and get back only short results.
---

# Sub-agents

A sub-agent is a fresh assistant with the same tools. It does one task alone and gives you back a short result. What it reads does not fill your context: you only get its answer.

## When to use them

Use sub-agents when:

- the job would make you read a lot you do not need to keep: searching many files, a long log, a big command output, a web page;
- there are two or more lookups that do not depend on each other;
- one step waits on something slow (a build, a download) while other lookups can go on.

Do not use them:

- for a small question that one command answers. A sub-agent costs extra model time, so do it yourself;
- for anything the user did not ask for;
- when each step depends on the one before. Do those steps yourself, in order.

## How

Find the tool once:

- `find_tools: {"query": "agent run sub-agents"}`

Then give each sub-agent one task:

- `call_tool: {"name": "agent__run", "arguments": {"tasks": ["List the files in ~/logs that contain the word timeout. Return only their paths.", "Read ~/notes/todo.txt. Return the first three items."]}}`

Write every task so it stands alone. A sub-agent sees nothing of this conversation: name the exact folders, files and words, and say what to return (paths, a number, a short list). Put facts that every task needs in `context`:

- `call_tool: {"name": "agent__run", "arguments": {"context": "The project is in ~/code/shop.", "tasks": ["Find which files define the class Cart. Return their paths.", "Run git log -5 --oneline in the project. Return the lines."]}}`

One call can take up to 6 tasks. A sub-agent cannot start sub-agents of its own.

## Reading the results

You get one block per task: whether it finished, failed, hit its step limit or was stopped, and its answer. Treat it like any tool output:

- Answer the user from the results, briefly. Do not paste them whole.
- A task that failed or was cut short: do that part yourself, or tell the user what is missing.
- Before you change or delete anything because of a result, check it yourself with one command.
- A sub-agent asks the user before a change, as you do. If a change was denied or refused, do not try it another way.
