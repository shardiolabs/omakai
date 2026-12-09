# docs

User documentation. The README is the front page; each page here covers one feature.

- Docs move with behaviour, in the same change. A new feature, command, flag or config key is not done until the page for it and, for a headline feature, the README describe it. A removed one is removed here too.
- Write for someone using the desktop, not for someone reading the code. Say what it does, show the command, show what comes back. Keep it brief; no emojis, no praise of the product.
- Every command shown must run as written. Check it against the CLI's help before committing.
- Nothing machine-specific: no home directories, user names, hostnames, addresses or keys, in text, examples or images. Use `~`, `<name>` and example values.
- `benchmark.md` reports numbers with their method: which model, how many tasks, under which grading rules, and what the numbers do not say. A figure measured under older rules is marked as such and not set beside a newer one as if comparable.
- Omakai is independent of Omarchy and MIT licensed. Describe compatibility; do not use Omarchy's marks or suggest endorsement.
- Images and recordings show the real product as it is now. When the interface changes, replace them.
- No planning documents, design notes or change logs for agents here.
