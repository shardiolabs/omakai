#!/bin/bash

# Fetch the two model files of this recipe into Keystone's model store (~/models, where
# the deployment looks for `Qwen4-35B-A3B-dondon-Q2_K_S`). About 23.7 GiB. Run again to resume.

set -euo pipefail

dest="$HOME/models/Qwen4-35B-A3B-dondon-Q2_K_S"
repo="kaitchup/Qwen4-35B-A3B-dondon-GGUF"
revision="c0e7b2d852e277dea59663d4234e32fd4415c8aa"
files=(
  "Q2_K_S/Qwen4-35B-A3B-dondon-Q2_K_S-00001-of-00002.gguf"
  "Q2_K_S/Qwen4-35B-A3B-dondon-Q2_K_S-00002-of-00002.gguf"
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
