# Configuration

Everything works without a configuration file. To change a default, create `~/.config/omakai/config.toml` with only the settings you want, then run `omakai daemon restart`.

## Settings

```
[agent]
max_steps = 12                 # model calls allowed in one turn
max_output_tokens = 2048
reasoning_effort = "minimal"   # for local models: none, minimal, low, medium, high; "" leaves the model's default
warm_up = true                 # let the model read ahead so answers start quickly
command_hints = true           # hand the model the Omarchy commands that may fit a request;
                               # more right answers and faster overall, but the answer starts about a second later

[model]
default_recipe = "my-recipe"   # used when no model was chosen yet; without it, the recommended one if downloaded
autostart = true
recipe_dirs = []               # extra CapyCTL recipe directories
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

[capyctl]
binary = "capyctl"
server_config = "/path/to/server.yaml"
api_key_file = "/path/to/key"

[approvals]
timeout_secs = 120             # an unanswered request counts as a no
notify = true                  # also ask through a desktop notification
yolo = false                   # allow everything that would ask
ask_after_untrusted = true     # keep asking after reading MCP tool output/metadata, even with yolo on

[skills]
include_omarchy = false        # also load the skills Omarchy ships for coding agents

[mcp]
call_timeout_secs = 60
```

`omakai model keep`, `omakai yolo` and `omakai model use` change their setting at once and remember it; they take precedence over this file.

## Files

| What | Where |
|---|---|
| Settings | `~/.config/omakai/config.toml` |
| Your skills | `~/.config/omakai/skills/` |
| Your triggers | `~/.config/omakai/triggers/` |
| Your channels and their keys | `~/.config/omakai/channels/` |
| Sessions and state | `~/.local/state/omakai/` |
| Bundled skills | `~/.local/share/omakai/share/skills` |
| Logs | `journalctl --user -u omakai` |

## The service

```
omakai daemon status
omakai daemon restart
omakai daemon stop
```
