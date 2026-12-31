# Configuration

Everything works without a configuration file. To change a default, create `~/.config/omakai/config.toml` with only the settings you want, then run `omakai daemon restart`.

## Settings

```
[system]
profile = "auto"               # "auto" (detects Omarchy at startup), "generic" (4 core tools, OS-neutral), or "omarchy" (6 core tools + Hyprland/Omarchy)

[agent]
max_steps = 12                 # model calls allowed in one turn
max_tool_calls = 48            # executed tool calls allowed in one turn; 0 disables the limit
max_mutations = 24             # executed mutating (non-read-only) tool calls allowed in one turn; 0 disables the limit
max_active_secs = 0            # active execution time limit in seconds per turn, excluding time spent waiting on human approval; 0 disables the limit
max_repeat_failures = 3        # consecutive failures of the same tool and arguments in one turn before stopping retries; 0 disables the breaker
max_output_tokens = 2048       # longest answer of one model call, thinking included; raise it if long commands arrive cut off
fixed_prompt_tokens = 4000     # budget for the fixed prompt: instructions, tool definitions, skill index
tool_output_bytes = 8000       # largest tool result handed to the model
reasoning_effort = "minimal"   # for local models: none, minimal, low, medium, high; "" leaves the model's default
warm_up = true                 # let the model read ahead so answers start quickly
command_hints = true           # hand the model the Omarchy commands that may fit a request;
                               # more right answers and faster overall, but the answer starts about a second later

[model]
default_recipe = "my-recipe"   # used when no model was chosen yet; without it, the recommended one if downloaded
autostart = true
recipe_dirs = []               # extra Keystone recipe directories
keep = "smart"                 # or "always_on"
sleep_after_secs = 900         # smart: unload after this long unused, on mains power; 0 never
sleep_after_secs_on_battery = 180
sleep_when_locked = true
yield_gpu = true               # unload when another program starts using the GPU

[[model.endpoints]]            # repeat for more
name = "desk"
base_url = "http://127.0.0.1:8080/v1"
model = "qwen"
api_key_env = "DESK_API_KEY"   # or api_key_file = "/path/to/key"
context_tokens = 32768
# fallbacks = ["backup"]       # ordered sibling endpoint names (up to 3); newer keys below require current omakaid because config rejects unknown fields
# allow_cross_origin_fallback = false  # set true when a fallback uses a different host/origin than base_url
# first_token_timeout_secs = 45        # pre-first-token deadline in seconds (active only when fallbacks is non-empty)
# breaker_failures = 3                 # consecutive pre-token failures before cooling down a leg for 60s

[keystone]
binary = "keystone"            # a path, or a name looked for on PATH and in ~/.local/bin
server_config = "/path/to/server.yaml"   # unset by default: Keystone finds the running server
base_url = "http://127.0.0.1:8443/v1"    # where the Keystone server answers
api_key_file = "/path/to/key"
start_timeout_secs = 300       # how long a model may take to load
stop_timeout_secs = 60         # how long to wait for a stopped model to be gone

[omarchy_models]
enabled = true                 # list Omarchy's local models
binary = "omarchy-models"
start_timeout_secs = 300
stop_timeout_secs = 60

[approvals]
timeout_secs = 120             # at the desktop, an unanswered request counts as a no after this long (0 = wait until answered)
channel_timeout_secs = 0       # the same for a question asked in a channel (0 = wait until answered or stopped)
notify = true                  # also ask through a desktop notification when a display and notifier (omarchy-notification-send or notify-send) exist (one that always asks can only be denied there; skipped on headless hosts)
mode = "ask"                   # "ask" (default), "auto" (decision model via Keystone), or "bypass"
ask_after_untrusted = true     # keep asking after reading untrusted output (MCP, browser, or matching shell prefixes), even with bypass on (auto mode always asks you after such output, whatever this says)
untrusted_shell_prefixes = []  # shell command prefixes (e.g. ["gh issue", "curl", "shardio-ops* logs"]) whose output marks the session tainted
read_only_shell_prefixes = []  # shell command prefixes (e.g. ["shardio-ops* episodes"]) classified ReadOnly when free of variables, wrappers, and file redirections (trusts all flags of the matched subcommand)
unattended_refuse_writes_when_tainted = true  # in unattended trigger runs, refuse state-changing calls once tainted even if matched by --allow (unless the trigger sets allow_tainted_writes = true)

[approvals.decision]
model = "clef-flash-q4km-8gib" # Keystone deployment name queried at POST /v1/systemone in auto mode
base_url = ""                  # optional inference URL override; empty uses [keystone] base_url
# api_key_file = "~/.local/state/keystone/identity/credentials"  # empty uses [keystone] api_key_file
min_allow_probability = 0.85   # minimum calibrated P(allow) to run without asking (always fails closed)
timeout_secs = 15              # timeout per decision call; timeouts fall back to asking
policy_skill = ""              # a skill of yours whose rules guide auto mode; no other skill is used. Over 800 bytes, every step asks instead

[skills]
include_omarchy = false        # also load the skills Omarchy ships for coding agents
disabled = []                  # skill names to leave out of new chats (updated by `omakai skill disable`)

[spaces]
tools = false                  # let the model read and write artifacts (the spaces skill and the space__ and artifact__ tools)
artifact_server = true         # host the token-authenticated loopback preview server in omakaid
remote_view = false            # let channels open artifacts over the live view's HTTPS address (`/spaces` in a chat); see channels.md

[mcp]
call_timeout_secs = 60
dpop = false                   # DPoP proof-of-possession for servers that ask for it

[vault]
enabled = false                # expose deferred vault__list, vault__request, and vault__exec tools
timeout_secs = 60
output_bytes = 8000

[sudo]
enabled = false                # let the shell tool install packages, update the system and restart services as root; see sudo.md
full_update = false            # also let `omarchy update` run, with root open to your user while it does; see sudo.md
all = false                    # let any command use sudo; your user then has root without a password; see sudo.md
timeout_secs = 1800            # seconds Omakai waits for one root command

[subagents]
enabled = false                # offer the agent__run tool and the sub-agents skill; see sub-agents.md
max_parallel = 2               # sub-agents running at once, across the whole daemon
max_steps = 20                 # model calls one sub-agent may make (never more than [agent] max_steps)
timeout_secs = 900             # one agent__run call stops every sub-agent still running after this

[sandbox]
shell = false                  # Linux-only (needs bubblewrap): run `shell` and `vault__exec` commands inside `bwrap`
                               # (does not apply to `hyprctl` or `omarchy`)
write_guard = false            # Linux-only (needs kernel 6.2+ / Landlock ABI 3+): kernel-enforced filesystem write guard
                               # for non-root `shell` and `vault__exec` commands when `shell = false` (fails closed if unsupported)
# bwrap_binary = "/usr/bin/bwrap"  # unset by default (searches PATH); set an explicit path if needed
rw_paths = []                  # extra existing absolute paths mounted read-write in the shell sandbox or allowed by `write_guard` (`/` is refused)
ro_paths = []                  # extra existing absolute paths mounted read-only in the shell sandbox
unshare_net = false            # drop network access inside the shell sandbox (network stays on by default)

[browser]
enabled = false                # set true to expose native CDP browser navigation tools (`browser__*`)
cdp_url = "http://127.0.0.1:9222"
binary = ""                    # auto-detect Chromium/Chrome/Brave/Vivaldi on PATH, or set an explicit binary
auto_launch = false            # set true to start a dedicated isolated Chromium
attach_existing = false        # set true to attach to an already-running browser Omakai did not launch
headless = false
humanized = false              # set true for curved pointer glide, character-by-character typing, and interactive homepage search
allow_remote = false           # keep CDP loopback-only by default
timeout_secs = 20
output_bytes = 16000           # max bytes returned by one browser tool call
tailscale = false              # offer channels a live view of the browser on your tailnet, with the vault on a form to enter a secret, and with `[spaces] remote_view` on the artifact viewer (or `omakaid --tailscale`)
tailscale_port = 8443          # HTTPS port `tailscale serve` uses for it
live_bind = ""                 # where the live view listens: a loopback address, 127.0.0.1:18443 when empty
live_public_url = ""           # https:// address of your own proxy in front of live_bind, instead of Tailscale; turns the live view on
live_allowed_users = []        # Tailscale logins that may open the live view and the secret form; empty means the owner of this machine, see channels.md
blocked_origins = []           # exact http(s)://host[:port] origins browser__* tools may never open or read (unioned with channel mini_app_origins)
share_mode = "takeover"        # /s/<token> browser sharing level: "off", "view" (watch-only), or "takeover" (default)
share_ttl_secs = 900           # /s/<token> browser viewer link lifetime in seconds (30..=7200)

[channels.telegram]
mini_app_origins = []          # global exact https://host[:port] origins allowed as Telegram Mini Apps across private chats (also added to blocked_origins)

[computer]
enabled = false                # set true to expose native zero-root Wayland desktop tools (`computer__*`); see computer-use.md
dry_run = false                # validate and report planned pointer/keyboard actions without injecting real input
pointer_speed = "instant"      # "human", "fast", or "instant" (falls back to `humanized` when omitted)
max_width = 1024               # maximum screenshot width in pixels sent to the vision model
remote_view = false            # serve live desktop and voice page (`/d/<token>`) to channels over Tailscale HTTPS (requires enabled = true)
tts_url = ""                   # optional OpenAI-compatible `/v1` TTS base URL for `/d/<token>/voice` replies; empty falls back to `[voice.tts]` when enabled, else browser speech
tts_model = "fishaudio/s2-pro" # TTS model sent to `{tts_url}/audio/speech`
tts_voice = ""                 # optional voice name sent to `{tts_url}/audio/speech`
tts_api_key_env = ""           # optional env var holding the Bearer key for `tts_url`
tts_api_key_file = ""          # optional private file holding the Bearer key for `tts_url` (bare key, YAML `api_key:`, or Keystone JSON)
tts_ref_audio = ""             # optional reference audio path or data URI for zero-shot voice cloning (e.g. Fish Audio S2-Pro)
tts_ref_text = ""              # transcript of `tts_ref_audio` when required by the TTS server

[voice]
native_audio = false           # set true to forward channel voice notes & dropped audio paths natively via `input_audio` instead of `superwhisper`

[voice.tts]
enabled = false                # set true to synthesize spoken replies (`omakai speak`, channel voice notes, and `/screen` when `[computer] tts_url` is unset)
base_url = "http://127.0.0.1:8091/v1" # base URL ending in `/v1` or `/audio/speech`
model = "fishaudio/s2-pro"
voice = ""                     # optional voice name
api_key_env = ""               # optional env var holding the bearer key
# api_key_file = "~/.local/state/keystone/identity/credentials"  # bare key, YAML `api_key:`, or Keystone JSON
ref_audio = ""                 # optional WAV/MP3/OGG/FLAC path (`~/` expanded) or `data:`/`http(s):` URI for zero-shot voice cloning
ref_text = ""                  # transcript of `ref_audio`, required by Fish Audio S2-Pro when `ref_audio` is set
stream_format = "audio"        # required by vLLM-Omni 0.35.0 S2-Pro to stream raw PCM instead of SSE JSON
sample_rate = 44100            # PCM16 output sample rate in Hz
reply_on_voice = true          # send an OGG/Opus voice reply when a channel message carried voice/audio
timeout_secs = 60
```

On Linux, `shell`, `hyprctl`, background `omarchy` commands, and local stdio MCP servers always run with `PR_SET_NO_NEW_PRIVS` enabled, so setuid or file-capability helpers (such as rootless `podman run`) cannot elevate privileges inside them. Non-root tool runs that are not wrapped in `bwrap --unshare-pid` also run under a lightweight per-command `PR_SET_CHILD_SUBREAPER` supervisor so detached `setsid()` or `setpgid()` grandchildren are cleaned up on timeout or cancellation (desktop window launches stay detached).

When `[sandbox] write_guard = true` is set on Linux (and `[sandbox] shell = false`), non-root `shell` and `vault__exec` commands are confined with a pure-syscall Linux Landlock ABI 3+ write guard (no root, containers, or `bwrap` required). Read-only shell runs may write only to `/dev/null` and `/dev/shm`; other runs may write only to `/dev/null`, `/dev/shm`, `/tmp`, `/var/tmp`, the session working directory (unless it is `/`, `$HOME`, or a sensitive directory such as `~/.ssh`, `~/.config/omakai`, `~/.local/state/omakai`, or `~/.config/hypr`), and any explicit `rw_paths`. Files everywhere else remain readable but kernel read-only (blocking writes, creations, removals, cross-directory renames, and truncations). `[sudo]` commands are never restricted by Landlock. On non-Linux or kernels below Landlock ABI 3, `write_guard = true` fails closed instead of running unguarded.

When `[sandbox] shell = true` is set on Linux, `shell` and `vault__exec` commands run inside `bwrap` with `--die-with-parent`, `--unshare-pid`, read-only `/`, a private `/tmp`, and `--tmpfs` masks applied last over `/run/user` (`XDG_RUNTIME_DIR`), `~/.ssh`, `~/.gnupg`, `~/.aws`, and Omakai's config and state directories (`omakai` config/state overrides included). For `vault__exec`, the injected secret is passed via the child process environment (never in `bwrap` command-line arguments). The session working directory is mounted read-write unless it is `/`, `$HOME`, or a parent of a masked path (for bar widget and channel chats, the working directory is `$HOME`, so `--chdir` is used without making `$HOME` writable). Other files under `/` and `$HOME` remain readable, network access stays enabled unless `unshare_net = true` (keep `unshare_net = false` if `vault__exec` commands need to call external APIs), system sockets outside `/run/user` (such as `/run/dbus/system_bus_socket` or `/run/docker.sock`) remain reachable, and commands that need user session sockets (`wl-copy`, `notify-send`, `wpctl`, `systemctl --user`, `hyprctl`, `omakai`) will fail while `/run/user` is masked. Non-root `shell` and `vault__exec` runs always use `bash --noprofile --norc -c` with `BASH_ENV` cleared so login and startup profiles are not sourced.

`omakai model keep`, `omakai mode` and `omakai model use` take effect immediately. Their saved settings take precedence over this file. If the saved approval mode is unreadable or invalid, Omakai asks before changes. Run `omakai mode ask` to reset it.

Three older settings are still read, so that a file written for an earlier version keeps loading: `provider` under `[model]`, the single `[model.endpoint]` and `[cloud]`. An endpoint set there is listed with the others in `omakai model`. Use `[[model.endpoints]]` or `omakai model endpoint add` for new ones.

## Files

| What | Where |
|---|---|
| Settings | `~/.config/omakai/config.toml` |
| MCP servers | `~/.config/omakai/mcp.toml` |
| Endpoints added with `omakai model endpoint add` | `~/.config/omakai/endpoints.toml` |
| Your skills | `~/.config/omakai/skills/` |
| Your model recipes | `~/.config/omakai/recipes/` |
| Model recipes added from a repository | `~/.local/share/omakai/recipes/` |
| Recipe repositories fetched by `omakai model browse` (safe to delete) | `~/.cache/omakai/recipe-sources/` |
| Your triggers | `~/.config/omakai/triggers/` |
| Your channels and their keys | `~/.config/omakai/channels/` |
| Vault metadata (no secrets) | `~/.config/omakai/vault.toml` |
| Sessions and state | `~/.local/state/omakai/` |
| Spaces and artifacts | `~/.local/share/omakai/spaces/` |
| The browser profile Omakai launches | `~/.local/state/omakai/browser-profile` |
| Bundled skills | `~/.local/share/omakai/share/skills` |
| Bundled model recipes | `~/.local/share/omakai/share/recipes` |
| Logs | `journalctl --user -u omakai` |

## The service

```
omakai daemon status
omakai daemon restart
omakai daemon stop
```
