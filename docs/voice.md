# Voice and Fish Audio

Omakai supports native audio prompts (`input_audio`) for audio-capable models such as **Fish Audio Realtime1-Mini Thinker** and optional streaming speech synthesis (`[voice.tts]`) for **Fish Audio S2-Pro** or any OpenAI-compatible `/v1/audio/speech` server.

## Native audio input (`input_audio`)

Models that accept OpenAI `input_audio` content parts (such as `fishaudio/realtime1-mini-thinker` served through Shardio Keystone's `llama.cpp` recipe) can listen directly to voice notes and audio clips without a separate transcription step.

- **CLI:** `omakai --audio clip.wav "Summarize this"` or `omakai -a note.ogg` (up to two WAV, OGG/Opus, MP3, M4A, FLAC, or WebM files under 25 MiB each; non-WAV clips and oversized high-rate WAVs are normalized to 16 kHz mono WAV with `ffmpeg`).
- **Chat:** `/audio <file> [question]`, or drop/paste a local audio file path when `[voice] native_audio = true` is enabled (by default, dropped audio paths use local `superwhisper` transcription via `/voice`).
- **Channels:** Set `native_audio = true` under `[voice]` in `~/.config/omakai/config.toml` to forward Telegram and WhatsApp voice notes directly via `input_audio` instead of transcribing them locally with `superwhisper`. Omakai validates the file by magic bytes, normalizes it to WAV if needed, and marks the channel session tainted so approval safeguards remain intact.

To add the Fish Audio Realtime1-Mini Thinker recipe from Shardio Keystone's public catalog (for a 32 GiB GPU or GB10):

```
omakai model browse --match fish
omakai model add https://github.com/shardiolabs/recipes fish-realtime1-mini-thinker-gb10
```

Or connect to a remote Shardio Keystone host running it:

```
omakai model endpoint add fish-thinker http://<host>:8443/v1 fish-realtime1-mini-thinker-q4km-mtp-gb10 --api-key-file ~/.config/omakai/fish.key
omakai model use fish-thinker
```

## Streaming text-to-speech (`[voice.tts]`)

Add `[voice.tts]` to `~/.config/omakai/config.toml` to enable spoken replies (`omakai speak`, voice-note replies in Telegram and WhatsApp, and `/screen` live desktop voice replies when `[computer] tts_url` is unset):

```toml
[voice.tts]
enabled = true
base_url = "http://127.0.0.1:8091/v1"   # or your remote GB10 / Shardio Keystone host (ending in /v1 or /audio/speech)
model = "fishaudio/s2-pro"
voice = ""                               # optional voice name
# api_key_env = "KEYSTONE_API_KEY"
# api_key_file = "~/.local/state/keystone/identity/credentials"  # bare key, YAML api_key:, or Keystone JSON {"api_key": "..."}
# ref_audio = "~/.config/omakai/voice-ref.wav"   # optional WAV/MP3/OGG/FLAC path or data:/http(s): URI for zero-shot voice cloning
# ref_text = "Exact transcript of the reference clip."   # required by Fish Audio S2-Pro when ref_audio is set
stream_format = "audio"                  # required by vLLM-Omni 0.35.0 S2-Pro for raw PCM streaming
sample_rate = 44100                      # Fish Audio S2-Pro outputs 44.1 kHz mono PCM16
reply_on_voice = true                    # send a voice note back when a channel message carried audio
```

Set `ref_audio` and `ref_text` when serving Fish Audio S2-Pro so every reply uses the same cloned voice instead of a random voice per request. Local `ref_audio` and `api_key_file` paths expand a leading `~/`, and `data:`, `http://`, and `https://` URIs are sent as-is.

When `[computer] tts_url` is unset, `/screen` live desktop voice replies automatically use `[voice.tts]` if `enabled = true` (falling back to browser speech synthesis only when neither is configured or TTS fails).

Test it from the terminal:

```
omakai speak "Hello from Fish Audio."
omakai speak --out /tmp/reply.wav "Saved to a WAV file."
```

When `reply_on_voice = true`, Telegram and WhatsApp send a synthesized OGG/Opus voice reply beside the text answer whenever your message carried audio (requires `ffmpeg` with `libopus`).
