---
name: local-models
description: Local models: what runs and fits, find or add a recipe, write one for a Hugging Face model, switch model.
---

# Local models

Shardio Keystone runs the local model. A recipe says which model, which engine and how much memory. Use only the tools below. Never run `omakai model use` through `shell`: it stops the model that is writing your answer.

## Find the tools

Search once first:

- `find_tools: {"query": "model recipe keystone"}`

## Look first

- What runs, and every model with whether it fits: `call_tool: {"name": "model__list", "arguments": {}}`
- Shardio Keystone, its engines, deployments and GPU memory: `call_tool: {"name": "keystone__status", "arguments": {}}`

If Shardio Keystone is not installed or its server is not running, change nothing. Tell the user to run `omakai model setup` in a terminal.

## Find more models

Browse the recipe repository. For an 8 GB GPU ask for llama.cpp recipes:

- `call_tool: {"name": "recipe__browse", "arguments": {"engine": "llamacpp"}}`
- A word in the name: `call_tool: {"name": "recipe__browse", "arguments": {"engine": "llamacpp", "match": "gemma"}}`

Smaller or faster: pick one that fits with a smaller memory number or fewer parameters. Never pick one that does not fit. These recipes are not measured by Omakai: say so when you suggest one.

## Add one

Use the exact name the browse listed:

- `call_tool: {"name": "recipe__add", "arguments": {"names": ["gemma4-26b-8gib-8x16k"]}}`

## Write one for a Hugging Face model

Prefer a recipe from the browse: it was run by its author. Write one only for a model the user names that no recipe has.

1. List the files, sizes and commit: `call_tool: {"name": "recipe__hf_files", "arguments": {"repo": "unsloth/Qwen3-8B-GGUF"}}`
2. Pick the file the user asked for, else a Q4_K_M one that fits the GPU whole.
3. Write it with that commit and size:
   `call_tool: {"name": "recipe__create", "arguments": {"name": "qwen3-8b-q4", "hf_repo": "unsloth/Qwen3-8B-GGUF", "file": "Qwen3-8B-Q4_K_M.gguf", "revision": "<commit>", "size_gb": 4.68}}`

Give `extra_args` only when the user asks for a setting such as temperature. Never pass `--host`, `--port` or a file path. A written recipe is not measured: say so.

## Switch

- `call_tool: {"name": "model__use", "arguments": {"name": "qwen3-8b-q4"}}`

The switch happens after your answer ends, never during it. Tell the user that, and never say it already happened. If the new model cannot call tools, the current one comes back. After the switch the conversation goes on with the new model.

If `model__use` says the user must agree in a terminal, give them the command it names. Do not try another way.
