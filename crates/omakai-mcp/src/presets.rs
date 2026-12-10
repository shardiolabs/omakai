//! The built-in catalog of MCP connectors: a name instead of a URL or a command line.
//!
//! Each entry was checked against its vendor's own documentation. A package the vendor has
//! deprecated or archived does not belong here: drop the entry instead of keeping it.
//!
//! A local preset downloads and runs someone else's program, so its target names one exact
//! version: what runs is what was looked at when the entry was written, not whatever was
//! published since. A test refuses a target without one. To move a preset forward, read the
//! vendor's release notes, change the version here and in `docs/mcp.md`, and say so in the
//! pull request; see this crate's `AGENTS.md`.

use crate::config::{quote, validate_new_name};
use anyhow::{Result, bail};
use omakai_proto::McpAddParams;

/// Where a value given with `--env` ends up, said wherever a key is asked for. The path is
/// the one in use, which `OMAKAI_CONFIG_DIR` or `XDG_CONFIG_HOME` may have moved.
pub fn key_storage() -> String {
    format!("stored in {} (mode 0600)", omakai_proto::paths::config_dir().join("mcp.toml").display())
}

/// One connector in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub description: &'static str,
    /// A URL for a remote server, or the command line of a local one.
    pub target: &'static str,
    pub auth: Auth,
    /// What a local server needs installed, such as `Node.js (npx)`. Empty for a remote one.
    pub needs: &'static str,
    /// What must follow the command line, such as `<directory>`.
    pub argument: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    None,
    /// Signed in to with `omakai mcp login`.
    OAuth,
    /// A key the user gets from the vendor, passed in this environment variable.
    Env(&'static str),
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "filesystem",
        description: "Read and edit files inside the directories you allow",
        target: "npx -y @modelcontextprotocol/server-filesystem@2.4.2",
        auth: Auth::None,
        needs: "Node.js (npx)",
        argument: Some("<directory>"),
    },
    Preset {
        id: "fetch",
        description: "Fetch a web page as readable text",
        target: "uvx --from mcp-server-fetch==2026.12.5 mcp-server-fetch",
        auth: Auth::None,
        needs: "uv (uvx)",
        argument: None,
    },
    Preset {
        id: "memory",
        description: "Notes that last across sessions, kept as a knowledge graph",
        target: "npx -y @modelcontextprotocol/server-memory@2.2.3",
        auth: Auth::None,
        needs: "Node.js (npx)",
        argument: None,
    },
    Preset {
        id: "playwright",
        description: "Open and drive web pages in a browser",
        target: "npx -y @playwright/mcp@0.0.86",
        auth: Auth::None,
        needs: "Node.js (npx)",
        argument: None,
    },
    Preset {
        id: "context7",
        description: "Current documentation for programming libraries",
        target: "https://mcp.context7.com/mcp",
        auth: Auth::None,
        needs: "",
        argument: None,
    },
    Preset {
        id: "linear",
        description: "Issues, projects and cycles in Linear",
        target: "https://mcp.linear.app/mcp",
        auth: Auth::OAuth,
        needs: "",
        argument: None,
    },
    Preset {
        id: "notion",
        description: "Search and edit Notion pages and databases",
        target: "https://mcp.notion.com/mcp",
        auth: Auth::OAuth,
        needs: "",
        argument: None,
    },
    Preset {
        id: "github",
        description: "Issues, pull requests, repositories and code search",
        target: "docker run -i --rm -e GITHUB_PERSONAL_ACCESS_TOKEN ghcr.io/github/github-mcp-server:v2.3.0",
        auth: Auth::Env("GITHUB_PERSONAL_ACCESS_TOKEN"),
        needs: "Docker",
        argument: None,
    },
    Preset {
        id: "brave-search",
        description: "Web search through the Brave Search API",
        target: "npx -y @brave/brave-search-mcp-server@2.2.0 --transport stdio",
        auth: Auth::Env("BRAVE_API_KEY"),
        needs: "Node.js (npx)",
        argument: None,
    },
];

/// Every connector in the catalog, in the order it is shown.
pub fn catalog() -> &'static [Preset] {
    PRESETS
}

/// A connector by its id, whatever the case.
pub fn find_preset(id: &str) -> Option<&'static Preset> {
    let id = id.trim();
    PRESETS.iter().find(|p| p.id.eq_ignore_ascii_case(id))
}

/// What the user chose when adding a preset. Everything but the preset itself is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetOptions {
    /// The server name, when it should not be the preset's id.
    pub name: Option<String>,
    /// Words added to a local server's command line.
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// HTTP headers for a remote server.
    pub headers: Vec<(String, String)>,
    pub sandbox: bool,
    pub sandbox_rw: Vec<String>,
    pub sandbox_ro: Vec<String>,
    pub sandbox_no_net: bool,
}

impl Preset {
    pub fn transport(&self) -> &'static str {
        if self.target.starts_with("https://") { "http" } else { "stdio" }
    }

    /// `none`, `sign-in` or `key`, for the catalog table.
    pub fn auth_label(&self) -> &'static str {
        match self.auth {
            Auth::None => "none",
            Auth::OAuth => "sign-in",
            Auth::Env(_) => "key",
        }
    }

    /// Adding it takes more than its name: a key or an argument only the user has.
    pub fn needs_input(&self) -> bool {
        self.argument.is_some() || matches!(self.auth, Auth::Env(_))
    }

    /// The whole command that adds this preset, with a placeholder for what only the user has.
    pub fn add_command(&self, name: Option<&str>) -> String {
        let mut command = format!("omakai mcp add --preset {}", self.id);
        if let Some(name) = name.filter(|name| *name != self.id) {
            command.push_str(&format!(" --name {name}"));
        }
        if let Auth::Env(var) = self.auth {
            command.push_str(&format!(" --env {var}=<your key>"));
        }
        if let Some(argument) = self.argument {
            command.push_str(&format!(" {argument}"));
        }
        command
    }

    /// How to set it up, in one line, before it is added.
    pub fn setup_hint(&self) -> String {
        let add = self.add_command(None);
        let needs = if self.needs.is_empty() { String::new() } else { format!(" Needs {}.", self.needs) };
        match self.auth {
            Auth::OAuth => format!("Add with: {add}, then sign in with: omakai mcp login {}", self.id),
            Auth::Env(var) => format!("Add with: {add}. The value of {var} is {}.{needs}", key_storage()),
            Auth::None => format!("Add with: {add}. No sign-in or key.{needs}"),
        }
    }

    /// What to do, or to know, once it has been added under `name`. Nothing when the list
    /// that follows the add already says it all.
    pub fn added_hint(&self, name: &str) -> Option<String> {
        match self.auth {
            Auth::OAuth => Some(format!("Sign in with: omakai mcp login {name}")),
            Auth::Env(var) => Some(format!("The value of {var} is {}.", key_storage())),
            Auth::None => None,
        }
    }

    /// The request that adds this preset. Refuses, with the command to run, when something
    /// the preset cannot work without is missing: a server added without its key would only
    /// fail later, and adding it again would be refused because the name is taken.
    pub fn build_params(&self, options: PresetOptions) -> Result<McpAddParams> {
        let PresetOptions { name, args, env, headers, sandbox, sandbox_rw, sandbox_ro, sandbox_no_net } = options;
        let name = name.as_deref().map(str::trim).unwrap_or(self.id).to_string();
        validate_new_name(&name)?;
        let add = self.add_command(Some(&name));

        if self.transport() == "http" {
            let sandboxed = sandbox || !sandbox_rw.is_empty() || !sandbox_ro.is_empty() || sandbox_no_net;
            if !args.is_empty() || !env.is_empty() || sandboxed {
                bail!(
                    "`{}` is a remote server, so it takes no arguments, --env or sandbox options. Run: {add}",
                    self.id
                );
            }
        }
        if self.transport() == "stdio" && !headers.is_empty() {
            bail!("`{}` is a local server, so it takes no --header; use --env KEY=VALUE instead. Run: {add}", self.id);
        }
        if let Auth::Env(var) = self.auth
            && !env.iter().any(|(key, value)| key == var && !value.is_empty())
        {
            bail!("The `{}` preset needs {var}. Run: {add} (the value is {})", self.id, key_storage());
        }
        if let Some(argument) = self.argument
            && args.is_empty()
        {
            bail!("The `{}` preset needs {argument}. Run: {add}", self.id);
        }

        let mut target = self.target.to_string();
        for arg in &args {
            target.push(' ');
            target.push_str(&quote(arg));
        }
        Ok(McpAddParams { name, target, env, headers, sandbox, sandbox_rw, sandbox_ro, sandbox_no_net })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerEntry;

    fn options(name: Option<&str>, args: &[&str], env: &[(&str, &str)]) -> PresetOptions {
        PresetOptions {
            name: name.map(str::to_string),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Default::default()
        }
    }

    /// What a user would pass to make the preset complete.
    fn complete(preset: &Preset) -> PresetOptions {
        let env = match preset.auth {
            Auth::Env(var) => vec![(var.to_string(), "example".to_string())],
            _ => vec![],
        };
        PresetOptions { args: preset.argument.iter().map(|_| "/srv/files".to_string()).collect(), env, ..Default::default() }
    }

    #[test]
    fn every_preset_is_a_valid_server_and_its_hints_use_only_what_exists() {
        let mut ids = std::collections::BTreeSet::new();
        for preset in catalog() {
            assert!(ids.insert(preset.id), "duplicate preset id {}", preset.id);
            validate_new_name(preset.id).unwrap();
            let params = preset.build_params(complete(preset)).unwrap();
            assert_eq!(params.name, preset.id);
            let entry = ServerEntry::from_target(&params.target, &params.env).unwrap();
            assert_eq!(entry.transport(), preset.transport());
            assert_eq!(preset.needs.is_empty(), preset.transport() == "http", "{}", preset.id);

            let hint = format!("{} {}", preset.setup_hint(), preset.added_hint(preset.id).unwrap_or_default());
            assert!(hint.contains(&format!("omakai mcp add --preset {}", preset.id)), "{hint}");
            // Not in this version: a hint must never send the user to them.
            for absent in ["${", "--header", "secret"] {
                assert!(!hint.contains(absent), "{hint}");
            }
            // Never "add it again": that is refused once the name is taken.
            assert!(!hint.contains("remove"), "{hint}");
            match preset.auth {
                Auth::OAuth => assert!(hint.contains(&format!("omakai mcp login {}", preset.id)), "{hint}"),
                Auth::Env(var) => {
                    assert!(hint.contains(&format!("--env {var}=<your key>")), "{hint}");
                    assert!(hint.contains("mcp.toml (mode 0600)"), "{hint}");
                }
                Auth::None => assert!(!hint.contains("login"), "{hint}"),
            }
        }
    }

    /// The word of a command line that names what is downloaded, and whether it names one
    /// exact version of it.
    fn pinned(target: &str) -> bool {
        let words: Vec<&str> = target.split(' ').collect();
        let exact = |version: &str| version.starts_with(|c: char| c.is_ascii_digit()) && version != "latest";
        match words[0] {
            // `npx -y <package>@<version>`: the last `@`, since a scope starts with one.
            "npx" => words.get(2).and_then(|package| package[1..].rsplit_once('@')).is_some_and(|(_, version)| exact(version)),
            // `uvx --from <package>==<version> <command>`.
            "uvx" => words.get(1) == Some(&"--from") && words.get(2).and_then(|package| package.split_once("==")).is_some_and(|(_, version)| exact(version)),
            // `docker run ... <image>:<tag>`: a tag that is a version, not `latest` or a branch.
            "docker" => words
                .iter()
                .find(|word| word.contains('/'))
                .and_then(|image| image.rsplit_once(':'))
                .is_some_and(|(_, tag)| exact(tag.trim_start_matches('v'))),
            _ => false,
        }
    }

    #[test]
    fn every_local_preset_names_one_exact_version_of_what_it_runs() {
        for (target, expected) in [
            ("npx -y @scope/pkg@1.2.3", true),
            ("npx -y pkg@0.0.86 --flag", true),
            ("npx -y @scope/pkg", false),
            ("npx -y pkg@latest", false),
            ("uvx --from pkg==2026.1.2 pkg", true),
            ("uvx pkg", false),
            ("docker run -i --rm -e KEY ghcr.io/vendor/image:v1.2.3", true),
            ("docker run -i --rm ghcr.io/vendor/image", false),
            ("docker run -i --rm ghcr.io/vendor/image:latest", false),
            ("some-binary", false),
        ] {
            assert_eq!(pinned(target), expected, "{target}");
        }
        for preset in catalog().iter().filter(|preset| preset.transport() == "stdio") {
            assert!(pinned(preset.target), "`{}` runs `{}`, which names no exact version", preset.id, preset.target);
        }
    }

    #[test]
    fn where_a_key_is_stored_is_the_path_in_use() {
        let path = omakai_proto::paths::config_dir().join("mcp.toml");
        assert_eq!(key_storage(), format!("stored in {} (mode 0600)", path.display()));
    }

    #[test]
    fn find_preset_ignores_case_and_spaces() {
        assert_eq!(find_preset("linear").map(|p| p.id), Some("linear"));
        assert_eq!(find_preset("LINEAR").map(|p| p.id), Some("linear"));
        assert_eq!(find_preset("  github ").map(|p| p.id), Some("github"));
        assert_eq!(find_preset("nonexistent"), None);
        // Dropped: the vendor archived the package.
        assert_eq!(find_preset("postgres"), None);
    }

    #[test]
    fn a_preset_takes_a_name_arguments_and_env() {
        let fs = find_preset("filesystem").unwrap();
        let params = fs.build_params(options(Some("docs"), &["/srv/my folder", "/srv/b"], &[])).unwrap();
        assert_eq!(params.name, "docs");
        assert_eq!(params.target, format!("{} '/srv/my folder' /srv/b", fs.target));

        let gh = find_preset("github").unwrap();
        let params = gh.build_params(options(Some("gh"), &[], &[("GITHUB_PERSONAL_ACCESS_TOKEN", "tok123")])).unwrap();
        assert_eq!(params.name, "gh");
        assert_eq!(params.env, vec![("GITHUB_PERSONAL_ACCESS_TOKEN".to_string(), "tok123".to_string())]);

        let linear = find_preset("linear").unwrap();
        let params = linear.build_params(options(Some("work"), &[], &[])).unwrap();
        assert_eq!((params.name.as_str(), params.target.as_str()), ("work", "https://mcp.linear.app/mcp"));
        assert_eq!(linear.added_hint("work").as_deref(), Some("Sign in with: omakai mcp login work"));
        assert_eq!(fs.added_hint("docs"), None);
    }

    #[test]
    fn a_preset_missing_what_it_needs_is_refused_with_the_whole_command() {
        let gh = find_preset("github").unwrap();
        for env in [&[][..], &[("GITHUB_PERSONAL_ACCESS_TOKEN", "")], &[("OTHER", "x")]] {
            let err = gh.build_params(options(Some("gh"), &[], env)).unwrap_err().to_string();
            assert!(
                err.contains("Run: omakai mcp add --preset github --name gh --env GITHUB_PERSONAL_ACCESS_TOKEN=<your key>"),
                "{err}"
            );
            assert!(err.contains("mcp.toml (mode 0600)"), "{err}");
        }

        let err = find_preset("filesystem").unwrap().build_params(options(None, &[], &[])).unwrap_err().to_string();
        assert!(err.contains("Run: omakai mcp add --preset filesystem <directory>"), "{err}");

        let linear = find_preset("linear").unwrap();
        let sandboxed = PresetOptions { sandbox: true, ..Default::default() };
        for bad in [options(None, &["extra"], &[]), options(None, &[], &[("K", "V")]), sandboxed] {
            let err = linear.build_params(bad).unwrap_err().to_string();
            assert!(err.contains("Run: omakai mcp add --preset linear"), "{err}");
        }

        let header = vec![("X-Team".to_string(), "docs".to_string())];
        let params = linear.build_params(PresetOptions { headers: header.clone(), ..Default::default() }).unwrap();
        assert_eq!(params.headers, header);
        let err = find_preset("memory").unwrap().build_params(PresetOptions { headers: header, ..Default::default() }).unwrap_err().to_string();
        assert!(err.contains("--header") && err.contains("Run: omakai mcp add --preset memory"), "{err}");

        let err = linear.build_params(options(Some("-bad"), &[], &[])).unwrap_err().to_string();
        assert!(err.contains("server name"), "{err}");
    }
}
