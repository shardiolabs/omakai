# omakai-agent

The agent loop (`src/agent.rs`), the cached request prefix (`src/prompt.rs`), the two meta-tools (`src/meta.rs`) and the session store (`src/store.rs`, SQLite).

- The prompt cache is why a small local model feels fast. A request is the system prompt plus the stored messages with the session's stored tool list, and request N must be a byte prefix of request N+1. Never rebuild, reorder, trim or edit what was already sent.
- Whatever changes per turn (desktop context) goes into the new user message. The clock time goes after the user's text, so everything before it can be read ahead.
- `prompt.rs` must be deterministic: same input, same bytes. No timestamps, no map iteration order, no machine paths.
- The model sees six tools in a fixed order. MCP tools are reached through `find_tools` and `call_tool`, whose specs never change, so servers can come and go without touching the prefix.
- The fixed instructions are part of the product, like the skills. A wording change is kept only when the benchmark passes at least as many tasks and is not slower; see `bench/AGENTS.md`.
- A stored message is what was sent, to the byte. Anything else worth keeping about it (a tool result that failed, for the transcript) goes in its own column beside the message, never into it.
- Unattended runs never ask. They refuse anything outside their allow-list, and yolo does not apply to them. With `pretend` set, a would-be change is accepted and not run; `tests/agent.rs` covers it.
- An allowed site (`RiskDecision::site`) is the only thing that lets an `always_ask` call, or a call in a session that has read untrusted content, run without asking. It is recorded only from the person's own answer to a question that named that site: yes covers the turn (`Turn::sites`), allow-for-session is kept for good in the store's `allowed_sites` table, which is the only lasting record, so `omakai site list` shows everything and `omakai site remove` takes effect on the next call. Yolo never records one, and unattended runs and read-only channels never look at it. A tool without a site (`shell`, `omarchy`, `hyprctl`, MCP) is never let through by one.
- A message sent while a turn runs (`Agent::steer`) becomes a user message only after every tool result of a step, or after a final answer; never between a call and its result. It is bound to the turn it was sent to, by where that turn came from: a channel's message never enters a desktop turn in the same session. One the turn accepted and did not read comes back as `Event::SteerReturned`, except after a stop. Nothing accepted is dropped without the sender being told.

Test: `cargo test -p omakai-agent`, with the fake model and tools in `tests/support`.
