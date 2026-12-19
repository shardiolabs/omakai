#!/bin/bash

# Fetch the two model files of this recipe into Shardio Keystone's model store (~/models, where
# the deployment looks for `Qwen4-35B-A3B-UD-IQ1_S`). About 20 GB. Run again to resume.

set -euo pipefail

dest="$HOME/models/Qwen4-35B-A3B-UD-IQ1_S"
repo="unsloth/Qwen4-35B-A3B-GGUF"
revision="400b9113d44de8dfb8541a690aebbeaf8f597d3b"
files=(
  "UD-IQ1_S/Qwen4-35B-A3B-UD-IQ1_S-00001-of-00002.gguf"
  "UD-IQ1_S/Qwen4-35B-A3B-UD-IQ1_S-00002-of-00002.gguf"
)

if command -v hf >/dev/null 2>&1; then
  hf=(hf)
elif command -v uvx >/dev/null 2>&1; then
  hf=(uvx --from huggingface_hub hf)
else
  echo "The Hugging Face command is needed to download the model. Install it with: sudo pacman -S uv" >&2
  exit 1
fi

mkdir -p "$dest"
"${hf[@]}" download "$repo" "${files[@]}" --revision "$revision" --local-dir "$dest"
