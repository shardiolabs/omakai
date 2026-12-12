---
name: vault
description: Use the credential vault for API tokens, keys and logins; secrets stay out of the chat.
---

# Credential vault

Use the local credential vault whenever a task needs an API token, secret key, or login password. Never ask the user to paste a password, token, or private key into plain chat.

## Steps

1. Find the vault tools if they are not already loaded:
   - `find_tools: vault`
2. Check which entries are already configured (metadata only, never secret values):
   - `call_tool: {"name": "vault__list", "arguments": {}}`
3. If the needed credential is missing, ask the user through the masked Secure Store prompt. Choose a short lowercase `name`, a one-line `prompt`, and set `origin` and `env_var` when applicable (`login` entries require `origin`):
   - `call_tool: {"name": "vault__request", "arguments": {"name": "github", "kind": "token", "origin": "https://api.github.com", "env_var": "GITHUB_TOKEN", "prompt": "GitHub personal access token"}}`
   - Wait for the tool result; the user enters the secret privately and the turn resumes automatically.
4. Use the credential without seeing the secret:
   - For API tokens/keys in shell commands: `call_tool: {"name": "vault__exec", "arguments": {"entry": "github", "command": "curl -sf -H \"Authorization: Bearer $GITHUB_TOKEN\" https://api.github.com/user"}}`
   - For website `login` entries in the browser: take a `browser__snapshot` on the login page, then call `browser__fill_login` with the `entry` name, `password_ref`, optional `username_ref`, and optional `submit_ref`. It verifies the exact bound origin before filling and never reveals the password to the model.

## Rules

- Never try to print, echo, encode, or write a vault secret to disk; output is redacted and the user reviews every `vault__exec` command.
- If the user cancels `vault__request` or denies `vault__exec`, do not retry automatically; stop and tell them clearly.
- For unattended triggers, `vault__request` and `vault__exec` are refused because nobody is present to enter or approve secrets.
