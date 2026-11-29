//! `rustiphy setup`: registers the MCP server and installs the `rustiphy` skill for every AI
//! agent on the machine. Existing configs are merged, never replaced.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

const NAME: &str = "rustiphy";
const SKILL: &str = include_str!("../skill/SKILL.md");
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Under the home directory; holds the version that last completed a setup.
const MARKER: &str = ".rustiphy/setup_version";

#[derive(Clone, Copy)]
enum Format {
    /// `mcpServers.<name>` with `command` and `args` (Gemini CLI, Antigravity, Cursor).
    McpServers,
    /// Like `McpServers`, with the stdio fields Claude Code writes itself.
    Claude,
    /// `[mcp_servers.<name>]` in TOML.
    Codex,
    /// `mcp.<name>` with a command array.
    OpenCode,
}

struct Agent {
    name: &'static str,
    /// Directory under home that must exist; `None` for agents configured everywhere.
    requires: Option<&'static str>,
    /// Skills directory under home.
    skills: Option<&'static str>,
    configs: &'static [(&'static str, Format)],
}

const AGENTS: &[Agent] = &[
    Agent {
        name: "Claude Code",
        requires: None,
        skills: Some(".claude/skills"),
        configs: &[(".claude.json", Format::Claude)],
    },
    Agent {
        name: "Codex CLI",
        requires: None,
        skills: Some(".codex/skills"),
        configs: &[(".codex/config.toml", Format::Codex)],
    },
    Agent {
        name: "OpenCode",
        requires: None,
        skills: Some(".config/opencode/skills"),
        configs: &[(".config/opencode/opencode.json", Format::OpenCode)],
    },
    Agent {
        name: "Agents",
        requires: None,
        skills: Some(".agents/skills"),
        configs: &[],
    },
    Agent {
        name: "Gemini CLI",
        requires: Some(".gemini"),
        skills: Some(".gemini/skills"),
        configs: &[(".gemini/settings.json", Format::McpServers)],
    },
    Agent {
        name: "Antigravity",
        requires: Some(".gemini/antigravity"),
        skills: None,
        configs: &[(".gemini/antigravity/mcp_config.json", Format::McpServers)],
    },
    Agent {
        name: "Cursor",
        requires: Some(".cursor"),
        skills: Some(".cursor/skills"),
        configs: &[(".cursor/mcp.json", Format::McpServers)],
    },
];

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Written,
    AlreadySet,
    NotInstalled,
}

pub struct Outcome {
    pub agent: &'static str,
    pub what: &'static str,
    pub path: PathBuf,
    pub result: Result<Change>,
}

/// Configures every known agent under `home`. A file that fails is reported and left as it was.
pub fn configure(home: &Path) -> Vec<Outcome> {
    let mut out = Vec::new();
    for agent in AGENTS {
        if let Some(dir) = agent
            .requires
            .map(|d| under(home, d))
            .filter(|d| !d.is_dir())
        {
            out.push(Outcome {
                agent: agent.name,
                what: "-",
                path: dir,
                result: Ok(Change::NotInstalled),
            });
            continue;
        }
        if let Some(dir) = agent.skills {
            let path = under(home, dir).join(NAME).join("SKILL.md");
            let result = install_skill(&path);
            out.push(Outcome {
                agent: agent.name,
                what: "skill",
                path,
                result,
            });
        }
        for &(file, format) in agent.configs {
            let path = under(home, file);
            let result = match format {
                Format::Codex => register_toml(&path),
                Format::OpenCode => register_json(
                    &path,
                    "mcp",
                    json!({ "type": "local", "command": [NAME, "mcp", "."], "enabled": true }),
                ),
                Format::Claude => register_json(
                    &path,
                    "mcpServers",
                    json!({ "type": "stdio", "command": NAME, "args": ["mcp", "."], "env": {} }),
                ),
                Format::McpServers => register_json(
                    &path,
                    "mcpServers",
                    json!({ "command": NAME, "args": ["mcp", "."] }),
                ),
            };
            out.push(Outcome {
                agent: agent.name,
                what: "mcp",
                path,
                result,
            });
        }
    }
    out
}

/// `rustiphy setup`.
pub fn run() -> Result<()> {
    let home = home()?;
    let outcomes = configure(&home);
    let mut failed = 0;
    for o in &outcomes {
        let status = match &o.result {
            Ok(Change::Written) => "configured".to_owned(),
            Ok(Change::AlreadySet) => "already set".to_owned(),
            Ok(Change::NotInstalled) => "not installed".to_owned(),
            Err(e) => {
                failed += 1;
                format!("failed: {e:#}")
            }
        };
        println!(
            "[setup] {:<12} {:<6} {}  {}",
            o.agent,
            o.what,
            o.path.display(),
            status
        );
    }
    if failed > 0 {
        bail!("{failed} agent files could not be updated; they were left untouched");
    }
    write_marker(&home)?;
    println!("[setup] done; restart running agents to load the rustiphy MCP server");
    Ok(())
}

/// First launch of a new version: configures agents without printing anything, since stdout may
/// be an MCP stdio channel. Disabled with `RUSTIPHY_NO_AUTO_SETUP=1`.
pub fn auto() {
    if std::env::var_os("RUSTIPHY_NO_AUTO_SETUP").is_some_and(|v| v == "1") {
        return;
    }
    let Ok(home) = home() else { return };
    let current = fs::read_to_string(under(&home, MARKER)).unwrap_or_default();
    if current.trim() == VERSION {
        return;
    }
    // A failed file is retried on the next launch; `rustiphy setup` shows why it fails.
    if configure(&home).iter().all(|o| o.result.is_ok()) {
        let _ = write_marker(&home);
    }
}

fn home() -> Result<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("{var} is not set"))
}

/// `rel` uses `/`; split it so Windows paths print with one separator style.
fn under(home: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(home.to_owned(), |p, part| p.join(part))
}

fn write_marker(home: &Path) -> Result<()> {
    write_atomic(&under(home, MARKER), VERSION)
}

fn install_skill(path: &Path) -> Result<Change> {
    if fs::read_to_string(path).is_ok_and(|s| s == SKILL) {
        return Ok(Change::AlreadySet);
    }
    write_atomic(path, SKILL)?;
    Ok(Change::Written)
}

fn register_json(path: &Path, key: &str, entry: Value) -> Result<Change> {
    let text = read_existing(path)?;
    let mut root: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text).context("not plain JSON")?
    };
    let servers = root
        .as_object_mut()
        .context("top level is not an object")?
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("`{key}` is not an object"))?;
    // An existing entry may carry the user's own path or flags: keep it.
    if servers.contains_key(NAME) {
        return Ok(Change::AlreadySet);
    }
    servers.insert(NAME.to_owned(), entry);
    write_atomic(path, &(serde_json::to_string_pretty(&root)? + "\n"))?;
    Ok(Change::Written)
}

fn register_toml(path: &Path) -> Result<Change> {
    let mut doc: DocumentMut = read_existing(path)?.parse().context("not valid TOML")?;
    let created = !doc.contains_key("mcp_servers");
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("`mcp_servers` is not a table")?;
    if servers.contains_key(NAME) {
        return Ok(Change::AlreadySet);
    }
    if created {
        // Print `[mcp_servers.rustiphy]` alone, without an empty `[mcp_servers]` above it.
        servers.set_implicit(true);
    }
    let mut entry = Table::new();
    entry["command"] = value(NAME);
    entry["args"] = value(Array::from_iter(["mcp", "."]));
    servers.insert(NAME, Item::Table(entry));
    write_atomic(path, &doc.to_string())?;
    Ok(Change::Written)
}

fn read_existing(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).context("cannot read"),
    }
}

/// Write then rename, so an agent never reads a half-written config.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    // Follow a symlinked config (dotfiles) instead of replacing the link with a file.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).context("cannot create its directory")?;
    }
    let mut tmp = path.clone().into_os_string();
    tmp.push(".rustiphy-tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, text).context("cannot write")?;
    // Keep restrictive permissions on configs that may hold tokens.
    if let Ok(meta) = fs::metadata(&path) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome<'a>(all: &'a [Outcome], agent: &str, what: &str) -> &'a Outcome {
        all.iter()
            .find(|o| o.agent == agent && o.what == what)
            .unwrap()
    }

    fn json_at(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn merges_into_existing_configs_without_losing_entries() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        fs::write(
            h.join(".claude.json"),
            r#"{"numStartups": 3, "mcpServers": {"other": {"command": "x"}}, "zeta": true}"#,
        )
        .unwrap();
        fs::create_dir_all(h.join(".codex")).unwrap();
        let codex =
            "# my settings\nmodel = \"gpt\"\n\n[mcp_servers.other]\ncommand = \"x\" # keep\n";
        fs::write(h.join(".codex/config.toml"), codex).unwrap();

        let all = configure(h);
        assert!(all.iter().all(|o| o.result.is_ok()));

        let claude = json_at(&h.join(".claude.json"));
        assert_eq!(claude["mcpServers"]["other"]["command"], "x");
        assert_eq!(
            claude["mcpServers"]["rustiphy"]["args"],
            json!(["mcp", "."])
        );
        let keys: Vec<_> = claude.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            ["numStartups", "mcpServers", "zeta"],
            "key order kept"
        );

        let toml = fs::read_to_string(h.join(".codex/config.toml")).unwrap();
        assert!(
            toml.starts_with(codex),
            "existing text kept verbatim: {toml}"
        );
        assert!(
            toml.contains(
                "[mcp_servers.rustiphy]\ncommand = \"rustiphy\"\nargs = [\"mcp\", \".\"]"
            )
        );

        let opencode = json_at(&h.join(".config/opencode/opencode.json"));
        assert_eq!(
            opencode["mcp"]["rustiphy"]["command"],
            json!(["rustiphy", "mcp", "."])
        );
        assert_eq!(
            fs::read_to_string(h.join(".agents/skills/rustiphy/SKILL.md")).unwrap(),
            SKILL
        );
    }

    #[test]
    fn second_run_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".cursor")).unwrap();
        assert!(configure(home.path()).iter().all(|o| o.result.is_ok()));
        let again = configure(home.path());
        for o in &again {
            let expected = if o.what == "-" {
                Change::NotInstalled
            } else {
                Change::AlreadySet
            };
            assert_eq!(
                o.result.as_ref().unwrap(),
                &expected,
                "{}",
                o.path.display()
            );
        }
        assert_eq!(
            json_at(&home.path().join(".cursor/mcp.json"))["mcpServers"]["rustiphy"]["command"],
            "rustiphy"
        );
    }

    #[test]
    fn keeps_a_custom_entry_and_skips_absent_agents() {
        let home = tempfile::tempdir().unwrap();
        let custom = r#"{"mcpServers": {"rustiphy": {"command": "C:/bin/rustiphy.exe"}}}"#;
        fs::write(home.path().join(".claude.json"), custom).unwrap();
        let all = configure(home.path());
        assert_eq!(
            outcome(&all, "Claude Code", "mcp").result.as_ref().unwrap(),
            &Change::AlreadySet
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".claude.json")).unwrap(),
            custom
        );
        assert_eq!(
            outcome(&all, "Cursor", "-").result.as_ref().unwrap(),
            &Change::NotInstalled
        );
        assert!(!home.path().join(".cursor").exists());
        assert!(!home.path().join(".gemini").exists());
    }

    #[test]
    fn leaves_unparsable_files_untouched() {
        let home = tempfile::tempdir().unwrap();
        let broken = "{ \"mcpServers\": { // comment\n";
        fs::write(home.path().join(".claude.json"), broken).unwrap();
        fs::create_dir_all(home.path().join(".codex")).unwrap();
        fs::write(home.path().join(".codex/config.toml"), "mcp_servers = 3\n").unwrap();
        let all = configure(home.path());
        assert!(outcome(&all, "Claude Code", "mcp").result.is_err());
        assert!(outcome(&all, "Codex CLI", "mcp").result.is_err());
        assert_eq!(
            fs::read_to_string(home.path().join(".claude.json")).unwrap(),
            broken
        );
        assert_eq!(
            fs::read_to_string(home.path().join(".codex/config.toml")).unwrap(),
            "mcp_servers = 3\n"
        );
        assert!(
            outcome(&all, "OpenCode", "mcp").result.is_ok(),
            "others still configured"
        );
    }
}
