//! `rustiphy setup`: registers the MCP server and installs the `rustiphy` skill for every AI
//! agent on the machine. Existing configs are merged, never replaced, and copied once to
//! `<file>.rustiphy-bak` before their first change. `rustiphy disconnect` undoes it.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

const NAME: &str = "rustiphy";
const SKILL: &str = include_str!("../skill/SKILL.md");
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Under the home directory; holds the version that last completed a setup.
const MARKER: &str = ".rustiphy/setup_version";
/// In the marker after `rustiphy disconnect`: a later version must not register itself again.
const DISCONNECTED: &str = "disconnected";
const OPT_OUT: &str = "set RUSTIPHY_NO_AUTO_SETUP=1 to turn automatic setup off";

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

impl Format {
    /// The table that holds the servers, and the entry written under it.
    fn entry(self) -> (&'static str, Value) {
        let args = json!(["mcp", "."]);
        match self {
            Self::McpServers => ("mcpServers", json!({ "command": NAME, "args": args })),
            Self::Claude => (
                "mcpServers",
                json!({ "type": "stdio", "command": NAME, "args": args, "env": {} }),
            ),
            Self::Codex => ("mcp_servers", json!({ "command": NAME, "args": args })),
            Self::OpenCode => (
                "mcp",
                json!({ "type": "local", "command": [NAME, "mcp", "."], "enabled": true }),
            ),
        }
    }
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
    Created,
    /// With the backup, when this change is the one that made it.
    Updated(Option<PathBuf>),
    AlreadySet,
    NotInstalled,
    Removed(Option<PathBuf>),
    /// Registered by hand with another command: not ours to remove.
    Custom,
    NotSet,
}

impl Change {
    fn describe(&self, dry_run: bool) -> String {
        let backup = |b: &Option<PathBuf>| {
            b.as_ref()
                .map_or_else(String::new, |b| format!(" (backup: {})", b.display()))
        };
        match self {
            Self::Created => "created".to_owned(),
            Self::Updated(b) => format!("updated{}", backup(b)),
            Self::AlreadySet => "already set".to_owned(),
            Self::NotInstalled => "not installed".to_owned(),
            Self::Removed(_) if dry_run => "would remove".to_owned(),
            Self::Removed(b) => format!("removed{}", backup(b)),
            Self::Custom => "kept: this entry is not the one rustiphy writes".to_owned(),
            Self::NotSet => "nothing to remove".to_owned(),
        }
    }
}

pub struct Outcome {
    pub agent: &'static str,
    pub what: &'static str,
    pub path: PathBuf,
    pub result: Result<Change>,
}

impl Outcome {
    fn line(&self, tag: &str, dry_run: bool) -> String {
        let status = match &self.result {
            Ok(change) => change.describe(dry_run),
            Err(e) => format!("failed: {e:#}"),
        };
        format!(
            "[{tag}] {:<12} {:<6} {}  {status}",
            self.agent,
            self.what,
            self.path.display()
        )
    }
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
                _ => register_json(&path, format),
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

/// Takes out of the files under `home` what [`configure`] put there, and nothing else.
pub fn remove(home: &Path, dry_run: bool) -> Vec<Outcome> {
    let mut out = Vec::new();
    for agent in AGENTS {
        if let Some(dir) = agent.skills {
            let path = under(home, dir).join(NAME).join("SKILL.md");
            let result = remove_skill(&path, dry_run);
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
                Format::Codex => unregister_toml(&path, dry_run),
                _ => unregister_json(&path, format, dry_run),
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

/// What each agent has today: `Removed` reads as "set by rustiphy". Changes nothing.
pub fn inspect() -> Result<Vec<Outcome>> {
    Ok(remove(&home()?, true))
}

/// Whether the next launch registers rustiphy by itself.
pub fn auto_state() -> Result<String> {
    let done = fs::read_to_string(under(&home()?, MARKER)).unwrap_or_default();
    Ok(match done.trim() {
        _ if opted_out() => "off, RUSTIPHY_NO_AUTO_SETUP=1".to_owned(),
        DISCONNECTED => "off since `rustiphy disconnect`".to_owned(),
        VERSION => "done for this version".to_owned(),
        _ => "runs at the next launch, RUSTIPHY_NO_AUTO_SETUP=1 prevents it".to_owned(),
    })
}

fn opted_out() -> bool {
    std::env::var_os("RUSTIPHY_NO_AUTO_SETUP").is_some_and(|v| v == "1")
}

/// `rustiphy setup`.
pub fn run() -> Result<()> {
    let home = home()?;
    report(&configure(&home), "setup", false)?;
    write_marker(&home, VERSION)?;
    println!("[setup] done; restart running agents to load the rustiphy MCP server");
    println!("[setup] undo with `rustiphy disconnect`; {OPT_OUT}");
    Ok(())
}

/// `rustiphy disconnect`.
pub fn disconnect(dry_run: bool) -> Result<()> {
    let home = home()?;
    // Before the files: a partial failure must not let the next version register again.
    if !dry_run {
        write_marker(&home, DISCONNECTED)?;
    }
    report(&remove(&home, dry_run), "disconnect", dry_run)?;
    if dry_run {
        println!("[disconnect] dry run, nothing was changed");
        return Ok(());
    }
    println!("[disconnect] done; restart running agents. Backups and `.rustiphy` indexes are kept");
    println!(
        "[disconnect] automatic setup stays off until `rustiphy setup`; remove the binary with `cargo uninstall rustiphy`"
    );
    Ok(())
}

fn report(outcomes: &[Outcome], tag: &str, dry_run: bool) -> Result<()> {
    for o in outcomes {
        println!("{}", o.line(tag, dry_run));
    }
    let failed = outcomes.iter().filter(|o| o.result.is_err()).count();
    if failed > 0 {
        bail!("{failed} agent files could not be updated; they were left untouched");
    }
    Ok(())
}

/// First launch of a new version: configures agents and names every file it touched, on stderr
/// since stdout may be an MCP stdio channel. Disabled with `RUSTIPHY_NO_AUTO_SETUP=1`.
pub fn auto() {
    if opted_out() {
        return;
    }
    let Ok(home) = home() else { return };
    let current = fs::read_to_string(under(&home, MARKER)).unwrap_or_default();
    if [VERSION, DISCONNECTED].contains(&current.trim()) {
        return;
    }
    let outcomes = configure(&home);
    let mut quiet = true;
    for o in &outcomes {
        if !matches!(o.result, Ok(Change::AlreadySet | Change::NotInstalled)) {
            eprintln!("{}", o.line("setup", false));
            quiet = false;
        }
    }
    if !quiet {
        eprintln!("[setup] undo with `rustiphy disconnect`; {OPT_OUT}");
    }
    // A failed file is retried on the next launch.
    if outcomes.iter().all(|o| o.result.is_ok()) {
        let _ = write_marker(&home, VERSION);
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

fn write_marker(home: &Path, state: &str) -> Result<()> {
    write_atomic(&under(home, MARKER), state)
}

fn install_skill(path: &Path) -> Result<Change> {
    if fs::read_to_string(path).is_ok_and(|s| s == SKILL) {
        return Ok(Change::AlreadySet);
    }
    save(path, SKILL)
}

fn remove_skill(path: &Path, dry_run: bool) -> Result<Change> {
    let text = match fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Change::NotSet),
        text => text.context("cannot read")?,
    };
    if dry_run {
        return Ok(Change::Removed(None));
    }
    // Another version wrote it, or the user edited it: only the second is worth a copy,
    // and they look the same.
    let kept = if text == SKILL { None } else { backup(path)? };
    fs::remove_file(path).context("cannot delete")?;
    if let Some(dir) = path.parent() {
        // Fails when the folder holds anything else, which is then kept.
        let _ = fs::remove_dir(dir);
    }
    Ok(Change::Removed(kept))
}

fn register_json(path: &Path, format: Format) -> Result<Change> {
    let (key, entry) = format.entry();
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
    save(path, &(serde_json::to_string_pretty(&root)? + "\n"))
}

/// Same launch command as ours. Other keys do not matter: agents add their own settings to it.
fn is_ours(found: &Value, entry: &Value) -> bool {
    found.get("command") == entry.get("command") && found.get("args") == entry.get("args")
}

fn unregister_json(path: &Path, format: Format, dry_run: bool) -> Result<Change> {
    let (key, entry) = format.entry();
    let text = read_existing(path)?;
    if text.trim().is_empty() {
        return Ok(Change::NotSet);
    }
    let mut root: Value = serde_json::from_str(&text).context("not plain JSON")?;
    let Some(servers) = root.get_mut(key).and_then(Value::as_object_mut) else {
        return Ok(Change::NotSet);
    };
    match servers.get(NAME) {
        None => return Ok(Change::NotSet),
        Some(found) if !is_ours(found, &entry) => return Ok(Change::Custom),
        Some(_) if dry_run => return Ok(Change::Removed(None)),
        Some(_) => {}
    }
    // `remove` would move the last entry into the gap.
    servers.shift_remove(NAME);
    let table_is_empty = servers.is_empty();
    let root = root.as_object_mut().context("top level is not an object")?;
    if table_is_empty {
        root.shift_remove(key);
    }
    let empty = root.is_empty();
    let text = serde_json::to_string_pretty(&root)? + "\n";
    save_or_delete(path, (!empty).then_some(&text))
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
    save(path, &doc.to_string())
}

fn unregister_toml(path: &Path, dry_run: bool) -> Result<Change> {
    let mut doc: DocumentMut = read_existing(path)?.parse().context("not valid TOML")?;
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return Ok(Change::NotSet);
    };
    let Some(found) = servers.get(NAME) else {
        return Ok(Change::NotSet);
    };
    let command = found.get("command").and_then(Item::as_str);
    let args = found.get("args").and_then(Item::as_array);
    let same_args = args.is_some_and(|a| a.iter().map(|v| v.as_str()).eq([Some("mcp"), Some(".")]));
    if command != Some(NAME) || !same_args {
        return Ok(Change::Custom);
    }
    if dry_run {
        return Ok(Change::Removed(None));
    }
    servers.remove(NAME);
    if servers.is_empty() {
        doc.remove("mcp_servers");
    }
    let text = doc.to_string();
    save_or_delete(path, (!text.trim().is_empty()).then_some(&text))
}

fn read_existing(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).context("cannot read"),
    }
}

/// Writes `text`, after a backup when the file already exists.
fn save(path: &Path, text: &str) -> Result<Change> {
    let existed = path.exists();
    let kept = backup(path)?;
    write_atomic(path, text)?;
    Ok(if existed {
        Change::Updated(kept)
    } else {
        Change::Created
    })
}

/// `None` when nothing but our entry was in the file.
fn save_or_delete(path: &Path, text: Option<&String>) -> Result<Change> {
    let kept = backup(path)?;
    match text {
        Some(text) => write_atomic(path, text)?,
        None => fs::remove_file(path).context("cannot delete")?,
    }
    Ok(Change::Removed(kept))
}

/// Copies `path` to `<path>.rustiphy-bak`, once: later calls keep the first copy, the only one
/// that predates rustiphy. Returns the copy when this call made it.
fn backup(path: &Path) -> Result<Option<PathBuf>> {
    let sibling = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let kept = sibling(".rustiphy-bak");
    if !path.exists() || kept.exists() {
        return Ok(None);
    }
    // Copy then rename: an interrupted copy must not pass for the backup.
    let tmp = sibling(".rustiphy-bak-tmp");
    fs::copy(path, &tmp).context("cannot back it up")?;
    fs::rename(&tmp, &kept).context("cannot back it up")?;
    Ok(Some(kept))
}

/// A new file only its owner can read, whatever the umask: it receives configs
/// that may hold tokens.
fn create_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // A copy left by an interrupted run keeps the mode it was made with.
    let _ = fs::remove_file(path);
    options.open(path)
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
    // Keep restrictive permissions on configs that may hold tokens, from the
    // first byte: the copy is never open to more accounts than the original.
    let keep = fs::metadata(&path).ok().map(|m| m.permissions());
    create_private(&tmp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .context("cannot write")?;
    // A replaced config gets its permissions back; a new one stays private.
    if let Some(keep) = keep {
        let _ = fs::set_permissions(&tmp, keep);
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

    #[cfg(unix)]
    #[test]
    fn the_copy_of_a_config_is_closed_to_other_accounts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let open_to = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        // Left wide open by an interrupted run.
        let tmp = dir.path().join("config.toml.rustiphy-tmp");
        fs::write(&tmp, "old").unwrap();
        open_to(&tmp, 0o644);
        create_private(&tmp).unwrap();
        assert_eq!(mode(&tmp) & 0o077, 0);

        let config = dir.path().join("config.toml");
        fs::write(&config, "a").unwrap();
        for kept in [0o600, 0o644] {
            open_to(&config, kept);
            write_atomic(&config, "b").unwrap();
            assert_eq!(mode(&config), kept);
        }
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

    fn bak(path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.rustiphy-bak", path.display()))
    }

    #[test]
    fn backs_up_an_existing_file_once() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".claude.json");
        let original = r#"{"mcpServers":{"other":{"command":"x"}}}"#;
        fs::write(&claude, original).unwrap();

        let all = configure(home.path());
        assert_eq!(
            outcome(&all, "Claude Code", "mcp").result.as_ref().unwrap(),
            &Change::Updated(Some(bak(&claude)))
        );
        let codex = outcome(&all, "Codex CLI", "mcp");
        assert_eq!(codex.result.as_ref().unwrap(), &Change::Created);
        assert!(!bak(&codex.path).exists(), "nothing to back up");

        // The user drops the entry, then setup runs again: the first backup stays.
        fs::write(&claude, r#"{"later": true}"#).unwrap();
        let all = configure(home.path());
        assert_eq!(
            outcome(&all, "Claude Code", "mcp").result.as_ref().unwrap(),
            &Change::Updated(None)
        );
        assert_eq!(fs::read_to_string(bak(&claude)).unwrap(), original);
    }

    #[test]
    fn remove_takes_out_only_what_configure_added() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let claude = h.join(".claude.json");
        let before = r#"{"a": 1, "mcpServers": {"x": {"command": "x"}, "y": {}}, "b": 2, "c": 3}"#;
        fs::write(&claude, before).unwrap();
        fs::create_dir_all(h.join(".codex")).unwrap();
        let codex = h.join(".codex/config.toml");
        let toml = "# mine\nmodel = \"gpt\"\n\n[mcp_servers.other]\ncommand = \"x\" # keep\n";
        fs::write(&codex, toml).unwrap();
        fs::create_dir_all(h.join(".cursor")).unwrap();
        configure(h);
        // An agent stores its own settings in our entry, and the user adds a server after it.
        let mut text = fs::read_to_string(&codex).unwrap();
        text.push_str("\n[mcp_servers.rustiphy.tools.find_callers]\napproval_mode = \"approve\"\n");
        let later = "\n# added later\n[mcp_servers.late]\ncommand = \"z\"\n";
        text.push_str(later);
        fs::write(&codex, text).unwrap();
        let notes = h.join(".codex/skills/rustiphy/notes.md");
        fs::write(&notes, "mine").unwrap();

        let snapshot = || -> Vec<String> {
            [&claude, &codex]
                .map(|p| fs::read_to_string(p).unwrap())
                .to_vec()
        };
        let connected = snapshot();
        let dry = remove(h, true);
        assert_eq!(snapshot(), connected, "a dry run writes nothing");
        assert!(h.join(".agents/skills/rustiphy/SKILL.md").exists());
        assert_eq!(
            outcome(&dry, "Claude Code", "mcp").result.as_ref().unwrap(),
            &Change::Removed(None)
        );

        assert!(remove(h, false).iter().all(|o| o.result.is_ok()));
        let after = json_at(&claude);
        assert_eq!(after, serde_json::from_str::<Value>(before).unwrap());
        let keys: Vec<_> = after.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["a", "mcpServers", "b", "c"], "key order kept");
        assert_eq!(
            fs::read_to_string(&codex).unwrap(),
            format!("{toml}{later}")
        );
        for created in [
            ".config/opencode/opencode.json",
            ".cursor/mcp.json",
            ".claude/skills/rustiphy",
            ".agents/skills/rustiphy",
        ] {
            assert!(!h.join(created).exists(), "{created}");
        }
        assert_eq!(fs::read_to_string(&notes).unwrap(), "mine");
        assert_eq!(fs::read_to_string(bak(&claude)).unwrap(), before);

        for o in remove(h, false) {
            assert_eq!(o.result.unwrap(), Change::NotSet, "{}", o.path.display());
        }
    }

    #[test]
    fn remove_keeps_a_custom_entry_and_backs_up_an_edited_skill() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let custom = r#"{"mcpServers": {"rustiphy": {"command": "C:/bin/rustiphy.exe"}}}"#;
        fs::write(h.join(".claude.json"), custom).unwrap();
        configure(h);
        let skill = h.join(".claude/skills/rustiphy/SKILL.md");
        fs::write(&skill, "edited").unwrap();

        let all = remove(h, false);
        assert_eq!(
            outcome(&all, "Claude Code", "mcp").result.as_ref().unwrap(),
            &Change::Custom
        );
        assert_eq!(fs::read_to_string(h.join(".claude.json")).unwrap(), custom);
        assert!(!skill.exists());
        assert_eq!(fs::read_to_string(bak(&skill)).unwrap(), "edited");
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
