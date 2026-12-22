//! `~/.config/omakai/mcp.toml`: which MCP servers exist. No servers by default.
//!
//! ```toml
//! [servers.files]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me"]
//! enabled = true
//!
//! [servers.linear]
//! url = "https://mcp.linear.app/mcp"
//! enabled = true
//! ```

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const HEADER: &str = "# Omakai MCP servers. Edit by hand (then `omakai daemon restart`) or with\n# `omakai mcp add|remove|enable|disable`. Comments in this file are not kept.\n\n";

fn yes() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One `[servers.<name>]` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// Local server: the program to run. It speaks MCP on stdin/stdout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Remote server: its Streamable HTTP endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Remote server: an OAuth client id registered by hand, for servers without
    /// dynamic client registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Extra environment for a local server. Values may reference `${env:VAR}` or `${secret:key}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Extra environment variable names to inherit from the daemon's environment for a local
    /// server, in addition to the built-in minimal allowlist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherit_env: Vec<String>,
    /// Tools on this server that always require approval, even if marked read-only or with bypass on.
    /// Accepts `<tool>`, `<server>__<tool>`, or `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always_ask: Vec<String>,
    /// Tools on this server that are always denied, even if marked read-only.
    /// Accepts `<tool>`, `<server>__<tool>`, or `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// Concise description overrides for tools on this server, shown in `find_tools` instead
    /// of the server's own description while keeping `parameters` intact.
    /// Keys match `<tool>` or `<server>__<tool>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_usage: BTreeMap<String, String>,
    /// Extra HTTP headers for a remote server. Values may reference `${env:VAR}` or `${secret:key}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Run a local stdio server inside Linux `bwrap` (bubblewrap). Off by default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sandbox: bool,
    /// Extra paths mounted read-write inside the `bwrap` sandbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox_rw: Vec<String>,
    /// Extra paths mounted read-only inside the `bwrap` sandbox.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandbox_ro: Vec<String>,
    /// Drop network access (`--unshare-net`) inside the `bwrap` sandbox.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sandbox_no_net: bool,
}

/// How to reach a server.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        inherit_env: Vec<String>,
        sandbox: bool,
        sandbox_rw: Vec<String>,
        sandbox_ro: Vec<String>,
        sandbox_no_net: bool,
    },
    Http {
        url: String,
        client_id: Option<String>,
        headers: BTreeMap<String, String>,
    },
}

/// Check a header name and value. The error never quotes the value, nor a name that is not valid:
/// `--header 'Name: value=x'` would put part of the value in the name.
pub(crate) fn validate_header(name: &str, value: &str) -> Result<()> {
    if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
        bail!(
            "an HTTP header name is not valid: use letters, digits or `-`, with no spaces. Fix it in mcp.toml, or add the server again with: omakai mcp add <name> <url> --header 'X-Api-Key=${{secret:api_key}}'"
        );
    }
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        bail!(
            "HTTP header `{name}` contains an invalid control character. Remove line breaks or control characters from its value in mcp.toml or pass a clean value with: omakai mcp add <name> <url> --header '{name}=<value>'"
        );
    }
    Ok(())
}

impl ServerEntry {
    /// Build an entry from what the user typed after `omakai mcp add <name>`:
    /// `http(s)://...` is a remote server, anything else is a command line.
    pub fn from_target(target: &str, env: &[(String, String)]) -> Result<Self> {
        Self::from_target_with_headers(target, env, &[])
    }

    /// Build an entry from target, stdio `env`, and HTTP `headers`.
    pub fn from_target_with_headers(
        target: &str,
        env: &[(String, String)],
        headers: &[(String, String)],
    ) -> Result<Self> {
        let target = target.trim();
        let mut entry = Self {
            command: None,
            args: vec![],
            url: None,
            client_id: None,
            enabled: true,
            env: BTreeMap::new(),
            inherit_env: vec![],
            always_ask: vec![],
            deny: vec![],
            tool_usage: BTreeMap::new(),
            headers: BTreeMap::new(),
            sandbox: false,
            sandbox_rw: vec![],
            sandbox_ro: vec![],
            sandbox_no_net: false,
        };
        if target.starts_with("http://") || target.starts_with("https://") {
            reqwest::Url::parse(target).with_context(|| format!("`{target}` is not a valid URL"))?;
            if !env.is_empty() {
                bail!(
                    "environment variables only apply to a local command, and `{target}` is a URL. Remove --env (or use --header KEY=VALUE for a remote server) and run `omakai mcp add` again."
                );
            }
            for (k, v) in headers {
                validate_header(k, v)?;
            }
            entry.url = Some(target.to_string());
            entry.headers = headers.iter().cloned().collect();
        } else {
            if !headers.is_empty() {
                bail!(
                    "HTTP headers only apply to a remote URL, and `{target}` is a local command. Remove --header (or use --env KEY=VALUE for a local server) and run `omakai mcp add` again."
                );
            }
            let mut words = split_command(target)?.into_iter();
            let Some(command) = words.next() else {
                bail!("the server target is empty; give a URL (https://...) or a command line");
            };
            entry.command = Some(command);
            entry.args = words.collect();
            entry.env = env.iter().cloned().collect();
        }
        Ok(entry)
    }

    pub fn target(&self) -> Result<Target> {
        match (&self.command, &self.url) {
            (Some(command), None) if !command.trim().is_empty() => {
                if !self.headers.is_empty() {
                    bail!(
                        "HTTP `headers` only apply to a remote URL, not a local `command`. Remove `headers` from mcp.toml (or use `env` for a local server) and run `omakai daemon restart`."
                    );
                }
                Ok(Target::Stdio {
                    command: command.clone(),
                    args: self.args.clone(),
                    env: self.env.clone(),
                    inherit_env: self.inherit_env.clone(),
                    sandbox: self.sandbox,
                    sandbox_rw: self.sandbox_rw.clone(),
                    sandbox_ro: self.sandbox_ro.clone(),
                    sandbox_no_net: self.sandbox_no_net,
                })
            }
            (None, Some(url)) => {
                if !self.inherit_env.is_empty() {
                    bail!(
                        "`inherit_env` only applies to a local `command`, not a remote URL. Remove `inherit_env` from mcp.toml and run `omakai daemon restart`."
                    );
                }
                if !(url.starts_with("http://") || url.starts_with("https://")) || reqwest::Url::parse(url).is_err() {
                    bail!("`url` must be an http(s) URL, got `{url}`");
                }
                for (k, v) in &self.headers {
                    validate_header(k, v)?;
                }
                Ok(Target::Http {
                    url: url.clone(),
                    client_id: self.client_id.clone(),
                    headers: self.headers.clone(),
                })
            }
            (Some(_), Some(_)) => bail!("set either `command` or `url` in mcp.toml, not both"),
            _ => bail!("set `command` (local server) or `url` (remote server) in mcp.toml"),
        }
    }

    /// `stdio` or `http`, as shown in `omakai mcp list`.
    pub fn transport(&self) -> &'static str {
        if self.url.is_some() && self.command.is_none() { "http" } else { "stdio" }
    }

    /// The URL, or the command line quoted so it can be pasted back.
    pub fn display_target(&self) -> String {
        if let (Some(url), None) = (&self.url, &self.command) {
            return url.clone();
        }
        let mut words = vec![quote(self.command.as_deref().unwrap_or_default())];
        words.extend(self.args.iter().map(|a| quote(a)));
        words.join(" ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpFile {
    #[serde(default)]
    pub servers: BTreeMap<String, ServerEntry>,
}

impl McpFile {
    /// A missing file is an empty list.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let file: Self = toml::from_str(&text)
            .with_context(|| format!("{} is not valid; fix it or delete it and add the servers again", path.display()))?;
        for (name, entry) in &file.servers {
            validate_name(name).with_context(|| format!("in {}", path.display()))?;
            if is_reserved_name(name) {
                bail!(
                    "`{name}` in {} is reserved for Omakai's own `{}__*` tools, so an MCP server cannot use it. Rename or remove `[servers.{name}]` in {} and run `omakai daemon restart`.",
                    path.display(),
                    name.to_ascii_lowercase(),
                    path.display()
                );
            }
            validate_tool_overrides(name, entry).with_context(|| format!("in {}", path.display()))?;
            validate_inherit_env(name, entry).with_context(|| format!("in {}", path.display()))?;
        }
        Ok(file)
    }

    pub fn to_toml(&self) -> Result<String> {
        let body = toml::to_string(self).context("cannot write mcp.toml")?;
        Ok(format!("{HEADER}{body}"))
    }

    /// Write through a unique temporary file with 0600 permissions so a crash never leaves
    /// half a config and `env` secrets are never created world-readable.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        for (name, entry) in &self.servers {
            validate_tool_overrides(name, entry)?;
        }
        let text = self.to_toml()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("mcp.toml");
        let tmp = path.with_file_name(format!(".{file_name}.{}.{n}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
        if let Err(e) = file.write_all(text.as_bytes()).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("cannot write {}", tmp.display()));
        }
        drop(file);
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("cannot replace {}", path.display()));
        }
        Ok(())
    }
}

/// Server names become the prefix of tool names (`<server>__<tool>`), so keep them plain.
pub fn validate_name(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !name.contains("__");
    if !plain {
        bail!(
            "`{name}` is not a usable server name: use 1-32 letters, digits, `-` or `_`, without a double underscore"
        );
    }
    Ok(())
}

/// The prefixes of Omakai's own deferred tools (`browser__open`, `vault__exec`,
/// `trigger__add`, `computer__screenshot`, `session__recall`). A server's tools are named
/// `<server>__<tool>`, so a server with one of these names could offer a tool under a
/// built-in tool's name.
pub const RESERVED_NAMES: [&str; 15] = [
    "omakai", "model", "mcp", "skill", "trigger", "channel", "site", "browser", "vault", "space", "artifact", "recipe",
    "keystone", "computer", "session",
];

/// Whether `name` is one of [`RESERVED_NAMES`], whatever its case.
pub fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.iter().any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// Stricter check applied when adding a new server so newly added names never start with
/// `-` or `_` (avoiding flag confusion in CLIs and keyring tools) and never take the
/// prefix of Omakai's own tools, while existing entries in `mcp.toml` keep loading.
pub fn validate_new_name(name: &str) -> Result<()> {
    validate_name(name)?;
    if !name.as_bytes()[0].is_ascii_alphanumeric() {
        bail!(
            "`{name}` is not a usable server name: start with a letter or digit, then use 1-32 letters, digits, `-` or `_`, without a double underscore"
        );
    }
    if is_reserved_name(name) {
        bail!(
            "`{name}` is the name of Omakai's own `{}__*` tools, so a server cannot have it. Pick another name, for example `my-{}` (--name with a preset).",
            name.to_ascii_lowercase(),
            name.to_ascii_lowercase()
        );
    }
    Ok(())
}

fn validate_tool_overrides(server: &str, entry: &ServerEntry) -> Result<()> {
    for (field, patterns) in [("always_ask", &entry.always_ask), ("deny", &entry.deny)] {
        if patterns.iter().any(|p| p.trim().is_empty()) {
            bail!(
                "`{field}` for server `{server}` contains an empty tool pattern; remove it or set a tool name, `{server}__<tool>`, or `*`"
            );
        }
    }
    for (tool, usage) in &entry.tool_usage {
        if tool.trim().is_empty() {
            bail!(
                "`tool_usage` for server `{server}` contains an empty tool name; remove it or set `<tool>` or `{server}__<tool>`"
            );
        }
        if usage.trim().is_empty() {
            bail!(
                "`tool_usage` for tool `{tool}` on server `{server}` has an empty description; provide a short description or remove the entry"
            );
        }
    }
    Ok(())
}

fn validate_inherit_env(server: &str, entry: &ServerEntry) -> Result<()> {
    for name in &entry.inherit_env {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed != name
            || name.contains('=')
            || name.contains('\0')
            || name.chars().any(char::is_whitespace)
        {
            bail!(
                "`inherit_env` for server `{server}` contains an invalid environment variable name `{name}`; list variable names without whitespace or `=`"
            );
        }
    }
    Ok(())
}

/// Split a command line like a shell would: whitespace separates words, single and double
/// quotes group, backslash escapes. No variables, globs or pipes; the command is never run
/// through a shell.
pub fn split_command(line: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => bail!("unclosed single quote in `{line}`"),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => bail!("unclosed double quote in `{line}`"),
                        },
                        Some(c) => word.push(c),
                        None => bail!("unclosed double quote in `{line}`"),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(c) => word.push(c),
                    None => bail!("`{line}` ends with a lone backslash"),
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

pub(crate) fn quote(word: &str) -> String {
    let safe = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
    if safe { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_a_shell() {
        assert_eq!(split_command("npx -y pkg /home/me").unwrap(), ["npx", "-y", "pkg", "/home/me"]);
        assert_eq!(split_command("  run  'a b'  \"c \\\"d\\\"\" e\\ f ''").unwrap(), ["run", "a b", "c \"d\"", "e f", ""]);
        assert!(split_command("run 'oops").is_err());
        assert!(split_command("").unwrap().is_empty());
    }

    #[test]
    fn target_decides_the_transport() {
        let http = ServerEntry::from_target("https://mcp.example.com/mcp", &[]).unwrap();
        assert_eq!(http.url.as_deref(), Some("https://mcp.example.com/mcp"));
        assert_eq!(http.transport(), "http");
        assert_eq!(http.display_target(), "https://mcp.example.com/mcp");

        let env = [("TOKEN".to_string(), "abc".to_string())];
        let stdio = ServerEntry::from_target("npx -y 'some pkg'", &env).unwrap();
        assert_eq!(stdio.command.as_deref(), Some("npx"));
        assert_eq!(stdio.args, ["-y", "some pkg"]);
        assert_eq!(stdio.env["TOKEN"], "abc");
        assert_eq!(stdio.transport(), "stdio");
        assert_eq!(stdio.display_target(), "npx -y 'some pkg'");

        assert!(ServerEntry::from_target("   ", &[]).is_err());
        assert!(ServerEntry::from_target("https://x.example", &env).is_err());
    }

    #[test]
    fn file_round_trips_and_stays_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("mcp.toml");
        assert_eq!(McpFile::load(&path).unwrap(), McpFile::default());

        let mut file = McpFile::default();
        let env = [("TOKEN".to_string(), "abc".to_string())];
        file.servers.insert("files".into(), ServerEntry::from_target("npx -y pkg", &env).unwrap());
        let mut remote = ServerEntry::from_target("https://mcp.example.com/mcp", &[]).unwrap();
        remote.enabled = false;
        file.servers.insert("remote".into(), remote);
        file.save(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[servers.files]"), "{text}");
        assert!(text.contains("command = \"npx\""), "{text}");
        assert!(text.contains("args = [\"-y\", \"pkg\"]"), "{text}");
        assert!(text.contains("[servers.remote]"), "{text}");
        assert!(text.contains("url = \"https://mcp.example.com/mcp\""), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
        assert_eq!(McpFile::load(&path).unwrap(), file);
        // Byte-stable: saving what was loaded changes nothing.
        McpFile::load(&path).unwrap().save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn hand_written_file_defaults_to_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        std::fs::write(&path, "[servers.a]\ncommand = \"x\"\n").unwrap();
        let file = McpFile::load(&path).unwrap();
        assert!(file.servers["a"].enabled);

        std::fs::write(&path, "[servers.a]\ncommand = \"x\"\nurl = \"https://y.example\"\n").unwrap();
        assert!(McpFile::load(&path).unwrap().servers["a"].target().is_err());

        std::fs::write(&path, "[servers.a\n").unwrap();
        let err = format!("{:#}", McpFile::load(&path).unwrap_err());
        assert!(err.contains("mcp.toml"), "{err}");
    }

    #[test]
    fn names_are_checked() {
        for good in ["github", "my-server", "a_b", "S3"] {
            validate_name(good).unwrap();
        }
        for bad in ["", "a b", "a__b", "a.b", "a/b", &"x".repeat(33)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
        // Existing `_foo` still loads, while `validate_new_name` rejects leading `-` / `_`.
        validate_name("_legacy").unwrap();
        assert!(validate_new_name("_legacy").is_err());
        assert!(validate_new_name("-flag").is_err());
        validate_new_name("github").unwrap();
        // A new server cannot take the prefix of Omakai's own tools; `validate_name`
        // checks syntax only (so token cleanup can still address legacy entries), while
        // `validate_new_name` and `McpFile::load` both reject reserved names.
        for reserved in RESERVED_NAMES {
            let err = validate_new_name(reserved).unwrap_err().to_string();
            assert!(err.contains("Pick another name"), "{err}");
            validate_name(reserved).unwrap();
        }
        assert!(RESERVED_NAMES.contains(&"computer"));
        assert!(RESERVED_NAMES.contains(&"session"));
        assert!(validate_new_name("computer").is_err());
        assert!(validate_new_name("Computer").is_err());
        assert!(validate_new_name("session").is_err());
        assert!(validate_new_name("Session").is_err());
        assert!(validate_new_name("Vault").is_err());
        validate_new_name("vault-notes").unwrap();
        validate_new_name("computer-lab").unwrap();
        validate_new_name("session-notes").unwrap();
    }

    #[test]
    fn loading_mcp_toml_rejects_reserved_server_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");

        for reserved in ["computer", "Computer", "session", "Session", "vault", "browser"] {
            std::fs::write(&path, format!("[servers.{reserved}]\ncommand = \"npx\"\n")).unwrap();
            let err = format!("{:#}", McpFile::load(&path).unwrap_err());
            assert!(
                err.contains(reserved) && err.contains("reserved") && err.contains("mcp.toml"),
                "expected reserved-name rejection for `{reserved}`, got: {err}"
            );
        }

        // Non-reserved names with a similar prefix still load cleanly.
        std::fs::write(&path, "[servers.computer-tools]\ncommand = \"npx\"\n").unwrap();
        let loaded = McpFile::load(&path).unwrap();
        assert!(loaded.servers.contains_key("computer-tools"));
    }

    #[test]
    fn save_writes_atomically_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");
        let mut file = McpFile::default();
        file.servers.insert("_legacy".into(), ServerEntry::from_target("echo hi", &[]).unwrap());
        file.save(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let reloaded = McpFile::load(&path).unwrap();
        assert!(reloaded.servers.contains_key("_legacy"));
    }

    #[test]
    fn tool_overrides_round_trip_default_empty_and_reject_blank_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");

        // Existing files without always_ask/deny load cleanly and omit empty lists when saved.
        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\n").unwrap();
        let loaded = McpFile::load(&path).unwrap();
        assert!(loaded.servers["files"].always_ask.is_empty());
        assert!(loaded.servers["files"].deny.is_empty());
        let saved = loaded.to_toml().unwrap();
        assert!(!saved.contains("always_ask") && !saved.contains("deny"), "{saved}");

        // Populated overrides round-trip intact.
        let mut with_overrides = loaded;
        let entry = with_overrides.servers.get_mut("files").unwrap();
        entry.always_ask = vec!["read_file".into(), "files__list_dir".into()];
        entry.deny = vec!["delete_file".into(), "*".into()];
        with_overrides.save(&path).unwrap();
        let reloaded = McpFile::load(&path).unwrap();
        assert_eq!(reloaded.servers["files"].always_ask, ["read_file", "files__list_dir"]);
        assert_eq!(reloaded.servers["files"].deny, ["delete_file", "*"]);

        // Blank entries fail with a plain message telling the user what to fix.
        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\nalways_ask = [\"  \"]\n").unwrap();
        let err = format!("{:#}", McpFile::load(&path).unwrap_err());
        assert!(err.contains("always_ask") && err.contains("files") && err.contains("files__<tool>"), "{err}");

        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\ndeny = [\"\"]\n").unwrap();
        let err = format!("{:#}", McpFile::load(&path).unwrap_err());
        assert!(err.contains("deny") && err.contains("files") && err.contains("files__<tool>"), "{err}");
    }

    #[test]
    fn tool_usage_round_trips_defaults_empty_and_rejects_blank_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");

        // Existing files without tool_usage load cleanly and omit the table when saved.
        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\n").unwrap();
        let loaded = McpFile::load(&path).unwrap();
        assert!(loaded.servers["files"].tool_usage.is_empty());
        assert!(!loaded.to_toml().unwrap().contains("tool_usage"));

        // Populated tool_usage entries round-trip intact.
        let mut with_usage = loaded;
        let entry = with_usage.servers.get_mut("files").unwrap();
        entry.tool_usage.insert("read_file".into(), "Read one UTF-8 file".into());
        entry.tool_usage.insert("files__list_dir".into(), "List directory contents".into());
        with_usage.save(&path).unwrap();
        let reloaded = McpFile::load(&path).unwrap();
        assert_eq!(reloaded.servers["files"].tool_usage["read_file"], "Read one UTF-8 file");
        assert_eq!(reloaded.servers["files"].tool_usage["files__list_dir"], "List directory contents");

        // Blank keys and values fail on load with an actionable message.
        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\n[servers.files.tool_usage]\n\"  \" = \"Read\"\n").unwrap();
        let err = format!("{:#}", McpFile::load(&path).unwrap_err());
        assert!(err.contains("tool_usage") && err.contains("files") && err.contains("files__<tool>"), "{err}");

        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\n[servers.files.tool_usage]\nread_file = \"   \"\n").unwrap();
        let err = format!("{:#}", McpFile::load(&path).unwrap_err());
        assert!(err.contains("tool_usage") && err.contains("read_file") && err.contains("files"), "{err}");

        // Blank keys and values are also rejected on save.
        let mut bad_key = McpFile::default();
        let mut e1 = ServerEntry::from_target("npx -y pkg", &[]).unwrap();
        e1.tool_usage.insert("".into(), "Short".into());
        bad_key.servers.insert("files".into(), e1);
        assert!(bad_key.save(&path).is_err());

        let mut bad_val = McpFile::default();
        let mut e2 = ServerEntry::from_target("npx -y pkg", &[]).unwrap();
        e2.tool_usage.insert("read_file".into(), "  ".into());
        bad_val.servers.insert("files".into(), e2);
        assert!(bad_val.save(&path).is_err());
    }

    #[test]
    fn headers_are_http_only_and_never_echo_values_on_error() {
        let headers = [("Authorization".to_string(), "Bearer ${secret:api_key}".to_string())];
        let http = ServerEntry::from_target_with_headers("https://mcp.example.com/mcp", &[], &headers).unwrap();
        assert_eq!(http.headers["Authorization"], "Bearer ${secret:api_key}");
        assert!(matches!(http.target().unwrap(), Target::Http { headers, .. } if headers["Authorization"] == "Bearer ${secret:api_key}"));

        // Headers on stdio are rejected with an actionable message.
        let err = ServerEntry::from_target_with_headers("npx -y pkg", &[], &headers).unwrap_err().to_string();
        assert!(err.contains("remote URL") && err.contains("omakai mcp add"), "{err}");

        // Hand-edited mcp.toml with `headers` on stdio is also rejected by `target()`.
        let mut bad_stdio = ServerEntry::from_target("npx -y pkg", &[]).unwrap();
        bad_stdio.headers.insert("X-Key".into(), "abc".into());
        let err = bad_stdio.target().unwrap_err().to_string();
        assert!(err.contains("remote URL") && err.contains("mcp.toml"), "{err}");

        // Invalid header value never leaks the raw secret text in the error.
        let secret = "super-secret-value-123";
        let err = validate_header("X-Api-Key", &format!("{secret}\r\nInjected: bad")).unwrap_err().to_string();
        assert!(err.contains("X-Api-Key") && !err.contains(secret), "{err}");

        // Invalid header name gives an actionable error.
        let err = validate_header("Bad Header: tail-of-a-value", "val").unwrap_err().to_string();
        assert!(err.contains("--header") && !err.contains("tail-of-a-value"), "{err}");
    }

    #[test]
    fn inherit_env_round_trips_defaults_empty_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp.toml");

        std::fs::write(&path, "[servers.files]\ncommand = \"npx\"\n").unwrap();
        let loaded = McpFile::load(&path).unwrap();
        assert!(loaded.servers["files"].inherit_env.is_empty());
        assert!(!loaded.to_toml().unwrap().contains("inherit_env"));

        let mut with_inherit = loaded;
        with_inherit.servers.get_mut("files").unwrap().inherit_env = vec!["CARGO_HOME".into(), "DOCKER_HOST".into()];
        with_inherit.save(&path).unwrap();
        let reloaded = McpFile::load(&path).unwrap();
        assert_eq!(reloaded.servers["files"].inherit_env, ["CARGO_HOME", "DOCKER_HOST"]);
        assert!(matches!(
            reloaded.servers["files"].target().unwrap(),
            Target::Stdio { inherit_env, .. } if inherit_env == ["CARGO_HOME", "DOCKER_HOST"]
        ));

        // Blank, whitespace, or `=` entries are rejected.
        for bad in ["\"\"", "\"  \"", "\"FOO=BAR\"", "\"FOO BAR\""] {
            std::fs::write(&path, format!("[servers.files]\ncommand = \"npx\"\ninherit_env = [{bad}]\n")).unwrap();
            let err = format!("{:#}", McpFile::load(&path).unwrap_err());
            assert!(err.contains("inherit_env") && err.contains("files"), "{err}");
        }

        // `inherit_env` on an HTTP server is rejected by `target()`.
        let mut http = ServerEntry::from_target("https://mcp.example.com/mcp", &[]).unwrap();
        http.inherit_env = vec!["CUSTOM_VAR".into()];
        let err = http.target().unwrap_err().to_string();
        assert!(err.contains("inherit_env") && err.contains("local `command`"), "{err}");
    }
}
