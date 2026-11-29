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

    let enrich = rustiphy(&["enrich", root, "--llm-url", OFFLINE]);
    assert!(enrich.status.success(), "{}", text(&enrich.stderr));

    let query = rustiphy(&["query", "parse", "--path", root, "--budget", "300"]);
    assert!(query.status.success(), "{}", text(&query.stderr));
    let dsl = text(&query.stdout);
    assert!(dsl.starts_with("# META: repo="), "{dsl}");
    assert!(dsl.contains("|fn|"), "{dsl}");
    assert!(!dsl.contains("|sum)"), "no summaries without an LLM");
}
