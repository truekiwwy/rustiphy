use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const OFFLINE: &str = "http://127.0.0.1:1/v1";

fn rustiphy(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustiphy"))
        .args(args)
        .env_remove("RUSTIPHY_LLM_URL")
        .env("RUSTIPHY_NO_AUTO_SETUP", "1")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn write_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: &str) -> u32 {\n    let n = x.len();\n    check(n as u32)\n}\n\npub fn check(n: u32) -> u32 {\n    n + 1\n}\n",
    )
    .unwrap();
}

#[test]
fn semantic_commands_fall_back_when_llm_is_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    write_repo(dir.path());

    let enrich_without_index = rustiphy(&["enrich", root, "--llm-url", OFFLINE]);
    assert!(!enrich_without_index.status.success());
    assert!(text(&enrich_without_index.stderr).contains("run `rustiphy build` first"));

    let build = rustiphy(&["build", root, "--semantic", "--llm-url", OFFLINE]);
    assert!(build.status.success(), "{}", text(&build.stderr));
    assert!(text(&build.stdout).contains("[build] indexed 1 files"));
    assert!(text(&build.stderr).contains("[semantic] no LLM server at http://127.0.0.1:1/v1"));
    assert!(dir.path().join(".rustiphy/index.redb").is_file());

    let alias = rustiphy(&["index", root]);
    assert!(text(&alias.stdout).contains("index up to date (0 files changed)"));

    let enrich = rustiphy(&["enrich", root, "--llm-url", OFFLINE]);
    assert!(enrich.status.success(), "{}", text(&enrich.stderr));

    let query = rustiphy(&["query", "parse", "--path", root, "--budget", "300"]);
    assert!(query.status.success(), "{}", text(&query.stderr));
    let dsl = text(&query.stdout);
    assert!(dsl.starts_with("# META: repo="), "{dsl}");
    assert!(dsl.contains("\nsrc/lib.rs\n"), "{dsl}");
    assert!(dsl.contains(" 1-4 pub fn parse(x: &str) -> u32\n"), "{dsl}");

    let verbose = rustiphy(&["query", "parse", "--path", root, "--verbose"]);
    let dsl = text(&verbose.stdout);
    assert!(dsl.contains("|fn|"), "{dsl}");
    assert!(!dsl.contains("|sum)"), "no summaries without an LLM");
}

#[test]
fn build_reports_engines_and_languages_lists_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.to_str().unwrap();
    write_repo(root);
    fs::write(root.join("tool.nim"), "proc go() =\n  echo 1\n").unwrap();
    fs::write(root.join("prose.zorg"), "only words\n").unwrap();
    let config = "[[language]]\nid = \"acme\"\nextensions = [\"acme\"]\nblocks = \"braces\"\n\n[language.definitions]\nfunction = ['^job (?P<name>\\w+)']\n";
    fs::write(root.join("rustiphy.toml"), config).unwrap();
    fs::write(root.join("a.acme"), "job deploy {\n  ship it\n}\n").unwrap();

    let build = rustiphy(&["build", path]);
    let out = text(&build.stdout);
    assert!(build.status.success(), "{}", text(&build.stderr));
    assert!(
        out.contains("1 user-config, 1 heuristic | skipped: 1 not code"),
        "{out}"
    );

    let list = text(&rustiphy(&["languages", path]).stdout);
    for row in [
        "acme | custom | - | .acme",
        "rust | tree-sitter | - | .rs",
        "nim | fallback | - | .nim",
    ] {
        assert!(list.contains(row), "{row} in {list}");
    }

    let skeleton = rustiphy(&["skeleton", root.join("a.acme").to_str().unwrap()]);
    assert_eq!(
        text(&skeleton.stdout),
        "job deploy { ... }\n",
        "{}",
        text(&skeleton.stderr)
    );

    fs::write(root.join("rustiphy.toml"), config.replace("+)", "+")).unwrap();
    let broken = rustiphy(&["build", path]);
    let err = text(&broken.stderr);
    assert!(!broken.status.success());
    assert!(
        err.contains("rustiphy.toml") && err.contains("acme"),
        "{err}"
    );
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn first_launch_names_what_it_changes_and_disconnect_undoes_it() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let run = |args: &[&str], opt_out: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
            .args(args)
            .current_dir(h)
            .env("HOME", h)
            .env("USERPROFILE", h)
            .env("RUSTIPHY_NO_AUTO_SETUP", opt_out)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };
    let claude = h.join(".claude.json");
    let backup = h.join(".claude.json.rustiphy-bak");
    let original =
        "{\n  \"mcpServers\": {\n    \"other\": {\n      \"command\": \"x\"\n    }\n  }\n}\n";
    fs::write(&claude, original).unwrap();
    let registered = || fs::read_to_string(&claude).unwrap().contains("rustiphy");

    let (_, err) = run(&["languages"], "1");
    assert!(err.is_empty() && !registered(), "{err}");
    assert!(!h.join(".codex").exists());

    let (out, err) = run(&["languages"], "");
    assert!(!out.contains("[setup]"), "stdout can be an MCP channel");
    for part in [
        ".claude.json  updated (backup: ",
        "config.toml  created",
        "rustiphy disconnect",
        "RUSTIPHY_NO_AUTO_SETUP=1",
    ] {
        assert!(err.contains(part), "{part} in {err}");
    }
    assert!(registered());
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    let (_, again) = run(&["languages"], "");
    assert!(again.is_empty(), "{again}");

    let (out, _) = run(&["disconnect", "--dry-run"], "");
    assert!(
        out.contains("would remove") && out.contains("nothing was changed"),
        "{out}"
    );
    assert!(registered());

    run(&["disconnect"], "");
    assert_eq!(fs::read_to_string(&claude).unwrap(), original);
    assert!(backup.exists());
    let (_, err) = run(&["languages"], "");
    assert!(err.is_empty() && !registered(), "stays off: {err}");

    run(&["setup"], "");
    assert!(registered());
}

#[test]
fn doctor_reports_the_agents_and_the_index_without_touching_them() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let h = home.path();
    let root = repo.path();
    write_repo(root);
    let bin = Path::new(env!("CARGO_BIN_EXE_rustiphy")).parent().unwrap();
    let run = |args: &[&str], path: &Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
            .args(args)
            .arg(root)
            .env("HOME", h)
            .env("USERPROFILE", h)
            .env("PATH", path)
            .env_remove("RUSTIPHY_NO_AUTO_SETUP")
            .output()
            .unwrap();
        (out.status.success(), text(&out.stdout))
    };
    let has = |out: &str, parts: &[&str]| {
        for part in parts {
            assert!(out.contains(part), "{part} in {out}");
        }
    };

    let (ok, out) = run(&["doctor"], bin);
    assert!(ok, "{out}");
    has(
        &out,
        &[
            "runs at the next launch",
            ".claude.json  not set",
            "index        none",
            "1 to index",
            "no problem found",
        ],
    );
    assert_eq!(fs::read_dir(h).unwrap().count(), 0, "home was written to");
    assert!(!root.join(".rustiphy").exists());

    // A file of the last two seconds is never trusted as unchanged.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let source = fs::File::options()
        .write(true)
        .open(root.join("src/lib.rs"));
    source.unwrap().set_modified(old).unwrap();
    assert!(run(&["build"], bin).0);
    let (ok, out) = run(&["doctor"], bin);
    assert!(ok, "{out}");
    has(
        &out,
        &[
            "done for this version",
            ".claude.json  set",
            "index.redb  up to date",
            "files        1 tree-sitter",
        ],
    );

    let index = root.join(".rustiphy/index.redb");
    let before = fs::read(&index).unwrap();
    fs::write(root.join("src/new.rs"), "pub fn late() {}\n").unwrap();
    let claude = r#"{"mcpServers":{"rustiphy":{"command":"/opt/rustiphy","args":["mcp"]}}}"#;
    fs::write(h.join(".claude.json"), claude).unwrap();
    fs::write(h.join(".codex/config.toml"), "token = \"s3cret\nx").unwrap();
    let (ok, out) = run(&["doctor"], h);
    assert!(!ok);
    has(
        &out,
        &[
            "PROBLEM: no `rustiphy` on PATH",
            ".claude.json  set, with your own command",
            "config.toml: not valid TOML",
            "behind the files on disk",
        ],
    );
    assert!(!out.contains("s3cret"), "{out}");
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::read_to_string(h.join(".claude.json")).unwrap(), claude);

    fs::write(&index, "not an index").unwrap();
    let (ok, out) = run(&["doctor"], bin);
    assert!(!ok);
    has(&out, &["PROBLEM: the index cannot be read"]);
    assert_eq!(fs::read(&index).unwrap(), b"not an index");
}
