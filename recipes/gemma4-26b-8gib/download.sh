#!/bin/bash

# Fetch the model file of this recipe into Shardio Keystone's model store (~/models, where
# the deployment looks for `gemma-4-26B-A4B-it-qat-q4_0`). About 13.5 GB. Run again to resume.

set -euo pipefail

dest="$HOME/models/gemma-4-26B-A4B-it-qat-q4_0"
repo="google/gemma-4-26B-A4B-it-qat-q4_0-gguf"
revision="d1c082be9cf3c8a514acf63b8761f4b41935842e"
file="gemma-4-26B_q4_0-it.gguf"

if command -v hf >/dev/null 2>&1; then
  hf=(hf)
elif command -v uvx >/dev/null 2>&1; then
  hf=(uvx --from huggingface_hub hf)
else
  echo "The Hugging Face command is needed to download the model. Install it with: sudo pacman -S uv" >&2
  exit 1
fi

mkdir -p "$dest"
"${hf[@]}" download "$repo" "$file" --revision "$revision" --local-dir "$dest"
