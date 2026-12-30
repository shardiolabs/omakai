# Using Omakai

## Ways to ask

**Bar widget.** Click the samurai in the top bar and type. The answer appears in the popup; a second question continues the same conversation. Opening the popup also wakes a sleeping model, so it is usually ready before you finish typing. Right-click the widget, or press Settings, for models, the approval mode, the sleep switch, and your triggers. Press `SUPER + SHIFT + ALT + O` (or click Capsule in the popup) to open the bottom-center floating capsule with text and push-to-talk voice input.

**Chat window.** `SUPER + ALT + O`, the Omakai entry in the Omarchy menu, or `omakai` in a terminal. The header shows the loaded model, how approvals are set, and the session. `Esc` stops the running answer. A client that stops reading for 30 seconds (a chat suspended with `Ctrl+Z`, `omakai ask` piped into a pager that is left waiting) is treated as closed, and its answer is stopped like any other whose client went away. `Enter` while an answer is running adds what you typed to it: the model reads it before its next step, and a message that came too late for that runs as the next one. A command typed meanwhile waits and runs when the answer ends, as does anything typed after it; `/help`, `/status`, `/doctor`, `/cancel`, `/stop`, `/resume` and `/quit` run at once. Pending steers and queued commands are shown in a line above the input box until they run or are dropped. `/cancel` while an answer is running stops this session's answer only, and drops what was waiting. A long question wraps, and the box grows so all of it stays in view. `Ctrl+O` toggles the right-side artifact preview panel, and `Ctrl+A` toggles the Spaces and Artifacts sidebar.

## Slash commands

A line that starts with `/` is a command, in the chat and in the widget. Every `omakai` command works this way: `/bypass on` runs `omakai bypass on` and shows what it printed. In the chat, typing `/` opens a list of the commands that fit, each with what it does, and after a command the words that may follow it. `↑` and `↓` choose, `Tab` fills in the highlighted one, and `Enter` runs it, or fills it in when it takes more words. `/help` lists them all.

With no list open, `↑` brings back what you sent before, newest first, and `↓` goes forward again, ending at what you were typing. A conversation opened again starts with its own prompts.

| Command | Does |
|---|---|
| `/image <file> [question]` | send a local PNG, JPEG, WebP or GIF image to a vision-capable model (you can also drop or paste a local image file path directly) |
| `/audio <file> [question]` | send a local WAV, OGG/Opus, MP3, M4A, FLAC or WebM audio clip to a native-audio model (such as Fish Audio Realtime1-Mini Thinker) |
| `/speak <text>` | synthesize speech through `[voice.tts]` (such as Fish Audio S2-Pro) |
| `/model` | pick another model, or press `a` to connect an endpoint (`/model use <name>`, `/model connect [url]`, `/model stop`; `/model setup` lists what a local model still needs) |
| `/connect [url]` | connect to any OpenAI-compatible endpoint (auto-detects `/v1` and `/models`, masks the API key, switches right away) |
| `/new` or `/clear` | start a new session |
| `/sessions` | open an earlier session (chat only; `/sessions --all` also lists the ones channels and triggers started) |
| `/audit` | recent tool approval decisions (`/audit [session] [--limit N]`) |
| `/status` | what is running |
| `/mode ask` / `auto` / `bypass` | choose how changes are approved; see [auto mode](#auto-mode) |
| `/bypass on` / `/bypass off` | stop or resume asking for approval |
| `/keep always` / `/keep smart` | keep the model loaded, or let it sleep |
| `/skills` | browse and toggle skills in the chat, or list in the widget (`/skills` or `/skill` with `list`, `show`, `enable`, `disable`, `install`, `remove`, `new`, `reload`) |
| `/spaces` / `/space <name>` | switch, create, or detach the active Space (`/space off`; `/space list`, `new`, `show`, `instructions`, `remove`) |
| `/artifacts` | browse artifacts in the active Space and open them in the preview panel (`/artifact list`, `show`, `history`, `diff`, `open`, `remove`) |
| `/triggers` / `/schedule` | a window with the triggers in the chat, to pause, run or remove one; the list in the widget (`/trigger run <name>`, `log`, `show`, `enable`, `disable`, `remove`) |
| `/mcp` / `/connectors` | MCP servers: a window to manage them in the chat, the list in the widget (`/mcp list`, `/mcp catalog`, `/mcp add --preset <id>`, `/mcp secret list <name>`, `/mcp secret clear <name> <key>`; storing a secret needs a terminal: `omakai mcp secret set <name> <key>`) |
| `/vault` | open the credential vault in chat (`/vault add [name]`, `list`, `check`, `remove`). Use `/vault list` in the widget to list entries |
| `/site list` | list allowed sites. Use `/site remove <site>` to revoke access |
| `/sudo status` | show which root commands are enabled (widget only) |
| `/channel list` | chats that reach Omakai (`/channel enable`, `disable`, `remove`, `approvals <name> ask\|auto\|bypass\|read-only`) |
| `/voice <file>` | transcribe an audio file with `superwhisper` and send it (dropping or pasting an audio file path works too) |
| `/doctor` | check the setup |
| `/stop` | emergency stop: pause desktop control and cancel running turns |
| `/resume` | resume desktop control after a pause or emergency stop |
| `/chat` | open the full chat (widget only) |
| `/quit` | leave the chat |

**One question.** `omakai "what is using my disk?"` prints the answer and exits. `omakai -c "and in Downloads?"` continues the last session. Pass `--image <file>` (repeatable, up to four PNG, JPEG, WebP or GIF files under 10 MiB each) to ask a vision-capable model about images, `--audio <file>` to send an audio clip directly to a native-audio model (see [Voice and Fish Audio](voice.md)), `--voice <audio-file>` (or run `omakai transcribe <audio-file>`) to transcribe a local voice note (`ogg`, `opus`, `mp3`, `m4a`, `wav`, `webm`, `aac`, `flac`) via `superwhisper` and send it, `omakai speak "<text>"` to test `[voice.tts]`, or `--space <name>` to attach a turn to a Space (see [Spaces and Artifacts](spaces.md)).

**From your phone.** Connect a WhatsApp chat (`omakai channel add whatsapp`) or a Telegram bot (`omakai channel add telegram --chat-id <ID>`) and write to Omakai from anywhere. See [Channels](channels.md).

## Built-in management tools

When you ask Omakai about itself in plain language (status, models, MCP connectors, skills, triggers, channels, or remembered sites), it can use built-in tools (`omakai__*`, `model__*`, `recipe__*`, `keystone__*`, `mcp__*`, `skill__*`, `trigger__*`, `channel__*`, `site__*`) that it reaches through `find_tools` and `call_tool`.

- **Looking** runs without asking: `omakai__status`, `omakai__sessions`, `model__list`, `keystone__status`, `recipe__browse`, `recipe__hf_files`, `mcp__list`, `mcp__catalog`, `channel__list`, `site__list`, `skill__list`, `skill__show`, `trigger__list`, `trigger__show`, `trigger__log`.
- **Changing** asks first: `model__keep`, `model__use` (the switch runs after the answer; see [Models](models.md#ask-omakai-to-do-it)), `recipe__add`, `recipe__create`, `site__remove`, `skill__reload`, and turning a skill, a trigger or an MCP server on or off.
- **Asked every time, even with bypass on:** `trigger__add`, `trigger__run`, `skill__write` (a new skill or a replacement), removing a skill, a trigger or an MCP server, and `channel__send_image` and `channel__send_file`.

The question shows everything the call will do. For a trigger that is its schedule, its action, its whole `when` command, its condition, the commands it may run unattended, its Space, the channel it sends to, its description, its time limit, and whether it replaces a trigger you already have. A trigger whose `when` or `command` the shell rules refuse (anything as root, for example) is not added. For a skill it is the name, the whole description and the body; a body longer than 1,500 characters is cut there, the question says how many characters are not shown, and that skill is marked as not read in full (see [skills](skills.md#teach-it-something)). For a file or an image it is the full path of the file that will be uploaded and the chat it goes to.

A file is sent only under its real path. A path that is a link, or goes through a linked folder, is refused, and the refusal names the real path to ask for instead: a link could be pointed at another file while you decide. What is uploaded is the file that was checked when you answered.

`omakai__status` reports how approvals are set (`ask`, `auto` or `bypass`).

Some files are never sent to a chat: anything in Omakai's own config and state directories, `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `~/.config/gh`, `~/.netrc`, `~/.docker/config.json`, keyrings, browser profiles, a key file named in the configuration, and any file named `.env` or ending in `.pem` or `.key`. Send those yourself if you mean to.

None of the changing tools runs from a trigger or from a read-only channel. Actions that stop the answering model or change what is asked (`omakai model use`, `omakai daemon restart`, `omakai bypass`, `omakai channel add/approvals`, `omakai mcp add/login/secret`) stay yours to run.

## Approvals

Omakai sorts every action into one of three kinds:

| Kind | What happens |
|---|---|
| Only reads | Runs at once |
| Changes something | Asks you first |
| Dangerous by design (for example a download piped into a shell) | Refused, always |

When it asks, answer in the popup (Allow, Always, or Deny), in the chat (`y`, `s` or `a` for Always / rest of the session, `n`), from the notification, or with `omakai approve <id>` (`--always` or `--session` to allow for the session or remember a site, `--deny` to refuse). An unanswered request at the desktop counts as a no after two minutes. One asked in a [channel](channels.md) (WhatsApp, Telegram) waits until you answer it or send `stop`. Both waits are set under `[approvals]` in [`config.toml`](configuration.md).

Some requests always ask, even with bypass on: a browser click, an MCP tool you set to `always_ask`, a command run with a vault secret, high-impact desktop actions (`omarchy hyprland window close all`, `omarchy system lock`), a command naming Omakai's own CLI or config/state files (`omakai mode`, `omakai approve`, `omakai bypass`), or a change after untrusted content was read. For these the notification only says that an approval is waiting and offers Deny. Allow them in the chat or the popup, where the whole command is shown.

After an MCP tool (or a `find_tools` search that returns MCP tool metadata), a [browser](browser.md) tool, or a `shell` command matching `[approvals] untrusted_shell_prefixes` has returned output in a session, changes are asked about again for the rest of that session even if bypass or session-allow is on, and single-use questions have no Always option. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to turn this off. In unattended trigger runs, `[approvals] unattended_refuse_writes_when_tainted = true` (default) refuses state-changing calls once the session is tainted unless the trigger opted in with `--allow-tainted-writes`. Built-in desktop control (`computer__*`) has its own streamlined approval rules (`ask`, `auto`, `bypass`, and session-scoped `Allow always`), described in [Computer use](computer-use.md#approvals-and-safety).

A question about a web page names its site. There, `s` means always: Omakai works on that site without asking, in this and every later conversation, until you take it back. [Allowing a site](browser.md#allowing-a-site) says what that covers and what still asks.

```
omakai site list            # the sites you allowed with "always"
omakai site remove <site>   # ask again before each step there
omakai audit                # recent tool approval decisions (argument hashes only)
omakai audit <id> --json    # decisions for one session, one JSON object per line
```

Every tool decision is recorded locally in Omakai's SQLite `tool_audit` table with the tool name, risk level, who authorized or refused it (`read_only`, `person_allow`, `person_allow_session`, `person_deny`, `bypass`, `auto_judge_allow` with probability, `site_grant`, `session_allow`, `computer_session`, `unattended_allow`, `unattended_refuse`, `unattended_tainted_refuse`, `read_only_channel`, `deny`, `cancelled`), taint state, outcome, duration, and a SHA-256 hash of the serialized arguments. Raw command bodies, typed text, and secret values are never written to `tool_audit` or daemon approval logs.

Commands that need `sudo` open in a terminal window, where you type the password yourself. You can let Omakai install packages, update the system and restart services as root by itself: see [Commands as root](sudo.md).

A request that comes in over a channel is asked about in that chat: reply `yes` or `no` there.

## Bypass

```
omakai bypass on     # skip ordinary approval prompts
omakai bypass off    # ask again
omakai bypass        # show which
```

Choose **Bypass** in the widget's Settings or run `omakai mode bypass`. Actions marked `always_ask` still need your approval. Only a question that names an eligible website can grant lasting access. What Omakai refuses outright stays refused. Once an MCP or browser tool has returned output in a session, changes ask again for the rest of that session unless `ask_after_untrusted = false` is set under `[approvals]`. The setting survives restarts.

A [channel](channels.md) set to `ask` follows the desktop's approval mode. To skip ordinary prompts in just one chat, leave the desktop in `ask` and run `omakai channel approvals <name> bypass`. A channel set to `auto` uses its decision model. A `read-only` channel still refuses every change.

## Auto mode

```
omakai mode auto   # let a decision model answer plain steps
omakai mode ask    # ask about every change (the default)
omakai mode bypass   # the same as: omakai bypass on
omakai mode        # show which
```

Between asking about everything and asking about nothing. In auto mode a second, small model (a Keystone decision deployment, set under `[approvals.decision]` in [`config.toml`](configuration.md)) is shown the step and what you asked for. When it is confident the step is what you asked for and harmless, the step runs; otherwise you are asked as usual. If that model is missing, slow or unsure, you are asked. On a 16 GB GPU running `qwen4-35b-a3b-12gib`, offloading part of the decision model's layers to CPU (for example `--override-tensor 'blk\.([0-9]|1[0-9]|2[0-3])\..*=CPU'` with `resources: {gpu: 3200MiB}` and `--ubatch-size 2048`) lets both models stay loaded together with sub-second decisions.

You are always asked yourself, never the decision model, about:

- anything that always asks even with bypass on: a click or a submitted form on a web site you have not allowed, a deletion, a send, a secret from the vault, high-impact desktop actions (`omarchy hyprland window close all`, `omarchy system lock`), an MCP tool set to `always_ask`
- every change once the conversation has read a web page or MCP output
- anything run as root
- a change to Omakai itself made through its own tools (a trigger, a skill, an MCP server, an allowed site, the model's sleep setting), sending a file or picture to a chat, and filling a saved login into a page
- a command that names Omakai itself or its files (`omakai mode`, `omakai mcp`, `omakai skill`, its settings, state and skills directories), that schedules something (`crontab`, `at`, `systemctl --user enable`), or that touches a shell startup file, `~/.ssh` or `~/.config/systemd`

What Omakai refuses outright stays refused. Triggers and read-only channels never use the decision model. You can give it rules of your own: see [a skill as the rules for auto mode](skills.md#a-skill-as-the-rules-for-auto-mode).

The widget's Settings list the three modes; pick one. On a writable [channel](channels.md), you can also switch modes with `/mode ask`, `/mode auto`, or `/mode bypass` in the chat or from the live browser view; a `read-only` channel can only be changed on the computer with `omakai channel approvals <name> <mode>`.

## Desktop control, overlay, and voice

When `[computer] enabled = true` is set in [`config.toml`](configuration.md) (see [Computer use](computer-use.md)), daemon overlay signals activate the full-screen click-through overlay (`DesktopOverlay.qml`), which marks pointer targets, numbered "Show Me" rings (`computer__annotate`), and pointer-anchored approval cards on screen. Pointer movement and typing speed are set with `[computer] pointer_speed` (`human`, `fast`, or `instant`). While `[computer] enabled = false`, no desktop overlay signals are emitted.

Press `SUPER + SHIFT + ALT + O` (or click Capsule in the bar widget) to toggle the bottom-center floating capsule (`omarchy-shell omakai capsule`). The capsule shows the current action and offers text input, a push-to-talk Mic button, approval mode switching, and Allow, Always, Deny, Stop, and Resume controls.

"Show Me" markers highlight 1 to 6 targets as numbered rings without sending mouse or keyboard input, while the matching explanation appears in chat and in the capsule reply card (with a "Do it for me" button to let Omakai perform the highlighted steps if you want it to take over). Markers never render arbitrary text or oversized boxes, auto-clear after 5 to 30 seconds (default 25 seconds), vanish as soon as a desktop action starts, and are always hidden during screenshots, approvals, secret prompts, and pause or emergency stop.

```
omakai stop     # pause desktop control and cancel every running turn
omakai resume   # clear the pause or emergency stop and resume desktop control
```

`SUPER + ALT + ESCAPE` runs `omakai stop` from anywhere on the desktop (installed into `~/.config/hypr/bindings.lua` with the full path of `omakai`, so it does not depend on Hyprland's `PATH`). While emergency-stopped or paused after physical mouse movement, desktop automation stays paused until you run `omakai resume` (or click Resume in the capsule or bar widget). `omakai status` shows when desktop control is paused.

### Local push-to-talk voice

```
omakai voice                  # record up to 12 seconds and print the transcript
omakai voice --max-secs 20    # set the recording limit (1..60 seconds)
omakai voice --json           # print {"transcript":"..."} as one JSON line
```

`omakai voice` records mono 16 kHz audio via PipeWire (`pw-record`, falling back to `parecord` or `arecord`) and transcribes it locally with `superwhisper` (or the binary in `OMAKAI_VOICE_STT`). Sending `SIGTERM` stops recording early and transcribes immediately; the floating capsule's Mic button uses `omakai voice --json` this way.

`omakai voice` only records audio, transcribes it, and prints the transcript. It never connects to `omakaid`, never changes `/mode`, never answers approvals, and never calls `omakai resume`.

#### The transcriber

Any program can take the place of `superwhisper`. Set `OMAKAI_VOICE_STT` to its name on your `PATH` or to its path. Omakai runs it once per clip:

```
<transcriber> transcribe <file>.wav
```

- **Arguments:** the word `transcribe`, then the path of the recording: a WAV file, mono, 16 kHz, signed 16-bit. Omakai deletes the file afterwards.
- **Standard input:** closed. Nothing is piped in.
- **Standard output:** the transcript as plain text, or one JSON object with it in `text` or `transcript`. A JSON object with a non-empty `error` counts as a failure.
- **Exit code:** `0` when it worked. Anything else is a failure, and what the program wrote to standard error is shown.
- **Time:** 30 seconds in all, after which Omakai stops waiting.

A transcriber that works in the background may answer `transcribe` with `{"ok": true, "session_id": <number>}` instead. Omakai then runs `<transcriber> read` about every 150 ms until it prints a JSON object with the same `session_id` and the transcript in `text`, `raw` or `transcript`.

An empty transcript is reported as `No speech detected.`

## Sessions

```
omakai sessions          # recent sessions
omakai -c                # continue the last one
omakai cancel            # stop what is running
```

Each session remembers where it was started: at the desktop (the chat, a one-shot or the widget), in a channel, or by a trigger. `omakai sessions`, `/sessions` and `-c` only look at the ones started at the desktop, so a message from a channel or a trigger that ran in between does not change which conversation `-c` continues.

```
omakai sessions --all                    # every session, and where each came from
omakai --resume <id>                     # open any of them in the chat
omakai --resume <id> "what did you do?"  # or ask once in it
```

```
$ omakai sessions --all
1a2b3c4d5e6f01  2m  1 turn   trigger           Tidy the downloads folder
1a2b3c4d5e6e00  1h  3 turns  channel:telegram  Turn the lights off
1a2b3c4d5e6d00  2h  2 turns  desktop           Switch to a dark theme
```

The columns are the id, how long ago it was used, its turns, where it came from (`desktop`, `channel:<name>`, `trigger`, or `agent:<id>` for a [sub-agent](sub-agents.md) of session `<id>`) and its first line. `omakai sessions --json` prints one object per line, with the same value under `origin`. A session keeps its origin, system prompt and tool list for good so prompt caches stay stable; if you switch `[system] profile` from `omarchy` to `generic`, start a new conversation with `/new` (or `omakai` without `-c`) rather than resuming a session that used `omarchy` or `hyprctl`. Sessions from a version that kept no origin read as `desktop`, except the conversation each channel was in when Omakai was updated, which is given to that channel.

When a long conversation compacts earlier turns to stay inside the model's context window, those earlier messages remain in the local SQLite database. The assistant can look back into the current session's dropped turns through the deferred read-only tool `session__recall` (found via `find_tools` and run via `call_tool`). It is scoped strictly to the active session, supports keyword filtering (`query`) and pagination (`before_seq`, `offset`, `limit`), omits raw image payloads and `vault__*` calls/outputs, and marks recalled text untrusted so old tool outputs never bypass approval safeguards.

## When something is wrong

```
omakai status
omakai doctor
journalctl --user -u omakai -e
```

`omakai doctor` also says how much of the model's context is left for a conversation: the instructions and the tool list are sent before your first message and take part of it. In the chat, the bottom line shows how full the context is after each answer, such as `context 6k/32k (19%)`. When it is nearly full, start again with `/new`.
