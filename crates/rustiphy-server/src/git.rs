//! Fetching repositories with the `git` binary. Remotes and their content are
//! untrusted: no shell, no hooks, no symbolic links, no redirects, and an
//! environment holding nothing but what git needs.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::Url;
use tokio::process::Command;

use crate::config::Config;
use crate::error::AppError;

/// Holds the last fetched commit.
const REF: &str = "refs/rustiphy/head";
/// Left behind by a git killed halfway; they would block every later sync.
const LOCKS: &[&str] = &["index.lock", "shallow.lock", "refs/rustiphy/head.lock"];
/// Variables git may inherit. The secrets of the server are not among them.
const INHERITED: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
];
const SAFE_CONFIG: &[&str] = &[
    // A link could point outside the repository, at the code of another tenant.
    "core.symlinks=false",
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.longpaths=true",
    "http.followRedirects=false",
    "gc.autoDetach=false",
];

/// How often the size of a folder is checked while git writes to it.
const SIZE_CHECK: Duration = Duration::from_millis(500);
/// What a file or folder takes on disk at least, so that many tiny ones count.
const BLOCK: u64 = 4096;

fn host_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// The remote in the form it is stored, or why it is refused.
pub fn check_remote(config: &Config, remote: &str) -> Result<String, AppError> {
    let url = Url::parse(remote.trim()).map_err(|_| {
        AppError::invalid("the remote must be a URL such as https://github.com/acme/api")
    })?;
    if url.scheme() == "file" && config.allow_local_remotes {
        return Ok(url.to_string());
    }
    if url.scheme() != "https" {
        return Err(AppError::invalid("the remote must use https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::invalid(
            "no credentials in the remote: the operator declares them as git_credential",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() || url.path().len() < 2 {
        return Err(AppError::invalid(
            "the remote must be a plain repository URL",
        ));
    }
    if !config.allowed_git_hosts.contains(&host_of(&url)) {
        return Err(AppError::Invalid(format!(
            "repositories of {} are not allowed on this server",
            host_of(&url)
        )));
    }
    Ok(url.to_string())
}

pub fn check_branch(branch: &str) -> Result<(), AppError> {
    let valid = (1..=200).contains(&branch.len())
        && branch.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.ends_with(['/', '.'])
        && !branch.ends_with(".lock");
    if valid {
        Ok(())
    } else {
        Err(AppError::invalid("this is not a branch name"))
    }
}

/// What two spellings of one remote have in common, to match webhook payloads.
pub fn remote_id(remote: &str) -> Option<String> {
    let url = Url::parse(remote).ok()?;
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    Some(format!("{}{path}", host_of(&url)).to_lowercase())
}

/// Downloads the tip of `branch` into `dir`, without touching its files, and returns the commit.
pub async fn fetch(
    config: &Config,
    org: &str,
    dir: &Path,
    remote: &str,
    branch: &str,
) -> Result<String, String> {
    // Stored values are checked again: the allowed hosts may have changed.
    let remote = check_remote(config, remote).map_err(|e| e.to_string())?;
    check_branch(branch).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let first = !dir.join(".git").is_dir();
    if first {
        git(config, dir, &["init", "--quiet"], None).await?;
    } else {
        unlock(dir);
    }
    let refspec = format!("+refs/heads/{branch}:{REF}");
    let depth = format!("--depth={}", config.git_clone_depth);
    let args = [
        "fetch",
        "--quiet",
        &depth,
        "--no-tags",
        "--no-recurse-submodules",
        "--",
        &remote,
        &refspec,
    ];
    let secret = credential(config, org, &remote);
    let mut fits = bounded(config, dir, &args, secret.clone()).await;
    if fits == Ok(false) && !first {
        // Commits of earlier syncs may be what fills the folder.
        prune(config, dir).await;
        fits = bounded(config, dir, &args, secret).await;
    }
    if fits != Ok(true) {
        if first {
            remove(dir).await;
        } else {
            discard(config, dir).await;
        }
        fits?;
        return Err(too_big(config));
    }
    let commit = git(config, dir, &["rev-parse", "--verify", REF], None).await?;
    Ok(commit.trim().to_owned())
}

/// Puts the files of the last fetched commit in place, or leaves the previous ones.
pub async fn checkout(config: &Config, dir: &Path) -> Result<(), String> {
    let previous = head(config, dir).await;
    let args = ["checkout", "--quiet", "--force", "--detach", REF];
    let fits = bounded(config, dir, &args, None).await;
    if fits == Ok(true) {
        return Ok(());
    }
    revert(config, dir, previous).await;
    fits?;
    Err(too_big(config))
}

/// The commit the folder is at, when it has one.
pub async fn head(config: &Config, dir: &Path) -> Option<String> {
    let args = ["rev-parse", "--quiet", "--verify", "HEAD"];
    git(config, dir, &args, None).await.ok()
}

/// Puts the folder back as it was before a sync that cannot be used: at
/// `previous` with the new commit forgotten, or deleted when there was none.
pub async fn revert(config: &Config, dir: &Path, previous: Option<String>) {
    match previous {
        Some(commit) => {
            unlock(dir);
            let args = ["checkout", "--quiet", "--force", "--detach", commit.trim()];
            let _ = git(config, dir, &args, None).await;
            // A stopped checkout leaves files the previous commit does not have.
            let args = ["clean", "--quiet", "-ffdx", "-e", "/.rustiphy"];
            let _ = git(config, dir, &args, None).await;
            discard(config, dir).await;
        }
        None => remove(dir).await,
    }
}

fn too_big(config: &Config) -> String {
    format!(
        "the repository takes more than {} MB, the limit of this server",
        config.max_repo_mb
    )
}

fn unlock(dir: &Path) {
    for lock in LOCKS {
        let _ = std::fs::remove_file(dir.join(".git").join(lock));
    }
}

/// Forgets a commit that cannot be used, and what was downloaded of it.
async fn discard(config: &Config, dir: &Path) {
    unlock(dir);
    let _ = git(config, dir, &["update-ref", "-d", REF], None).await;
    prune(config, dir).await;
}

/// Deletes the history no longer in use. Best effort: the next sync tries again.
async fn prune(config: &Config, dir: &Path) {
    unlock(dir);
    let expire = ["reflog", "expire", "--expire=now", "--all"];
    let _ = git(config, dir, &expire, None).await;
    let _ = git(config, dir, &["gc", "--quiet", "--prune=now"], None).await;
}

/// Deletes a clone that failed. Windows refuses while a stopped git still
/// holds a file, hence the few attempts.
async fn remove(dir: &Path) {
    for _ in 0..10 {
        match tokio::fs::remove_dir_all(dir).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            _ => return,
        }
    }
    crate::log(
        "error",
        serde_json::json!({ "cause": format!("cannot delete the failed clone {}", dir.display()) }),
    );
}

enum RunEnd {
    Done(std::io::Result<std::process::ExitStatus>),
    Outgrown,
    Timeout,
}

type PipeTask = tokio::task::JoinHandle<Vec<u8>>;
const PIPE_GRACE: Duration = Duration::from_millis(500);

struct Running {
    child: tokio::process::Child,
    stdout: Option<PipeTask>,
    stderr: Option<PipeTask>,
}

fn read_pipe<R: tokio::io::AsyncRead + Unpin + Send + 'static>(mut pipe: R) -> PipeTask {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf).await;
        buf
    })
}

async fn finish_pipe(task: Option<PipeTask>) -> Vec<u8> {
    match task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    }
}

impl Running {
    fn spawn(
        config: &Config,
        dir: &Path,
        args: &[&str],
        credential: Option<(String, String)>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env_clear()
            .envs(
                INHERITED
                    .iter()
                    .filter_map(|n| Some((n, std::env::var_os(n)?))),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env(
                "GIT_ALLOW_PROTOCOL",
                if config.allow_local_remotes {
                    "https:file"
                } else {
                    "https"
                },
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for setting in SAFE_CONFIG {
            cmd.args(["-c", setting]);
        }
        // Through the environment: arguments show in the process list.
        if let Some((key, value)) = credential {
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", key)
                .env("GIT_CONFIG_VALUE_0", value);
        }
        cmd.args(args);
        let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
        let stdout = child.stdout.take().map(read_pipe);
        let stderr = child.stderr.take().map(read_pipe);
        Ok(Self {
            child,
            stdout,
            stderr,
        })
    }

    /// Kills git and waits for it to be gone. Its pipes get a short grace only:
    /// `git-remote-https` outlives git and holds them while its server is silent.
    async fn stop(&mut self) {
        let _ = self.child.kill().await;
        for mut task in [self.stdout.take(), self.stderr.take()]
            .into_iter()
            .flatten()
        {
            if tokio::time::timeout(PIPE_GRACE, &mut task).await.is_err() {
                task.abort();
            }
        }
    }

    async fn output(
        mut self,
        limit: Duration,
        dir: &Path,
        name: &str,
    ) -> Result<std::process::Output, String> {
        let outcome = {
            let wait = self.child.wait();
            tokio::pin!(wait);
            tokio::select! {
                res = &mut wait => Some(res),
                _ = tokio::time::sleep(limit) => None,
            }
        };
        let status = match outcome {
            Some(Ok(status)) => status,
            Some(Err(e)) => {
                self.stop().await;
                unlock(dir);
                return Err(format!("cannot run git: {e}"));
            }
            None => {
                self.stop().await;
                unlock(dir);
                return Err(format!("git {name} timed out after {} s", limit.as_secs()));
            }
        };
        let stdout = finish_pipe(self.stdout.take()).await;
        let stderr = finish_pipe(self.stderr.take()).await;
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    }
}

/// Runs git while the folder stays under the size limit; false once it does not.
async fn bounded(
    config: &Config,
    dir: &Path,
    args: &[&str],
    credential: Option<(String, String)>,
) -> Result<bool, String> {
    let mut run = Running::spawn(config, dir, args, credential)?;
    let limit = Duration::from_secs(config.git_timeout_secs);
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut check = tokio::time::interval_at(tokio::time::Instant::now() + SIZE_CHECK, SIZE_CHECK);
    let end = loop {
        let wait = run.child.wait();
        tokio::pin!(wait);
        let end = tokio::select! {
            res = &mut wait => RunEnd::Done(res),
            _ = check.tick() => {
                if fits(config, dir).await {
                    continue;
                }
                RunEnd::Outgrown
            }
            _ = &mut deadline => RunEnd::Timeout,
        };
        break end;
    };
    let status = match end {
        RunEnd::Done(Ok(status)) => status,
        RunEnd::Done(Err(e)) => {
            run.stop().await;
            unlock(dir);
            return Err(format!("cannot run git: {e}"));
        }
        RunEnd::Outgrown => {
            run.stop().await;
            unlock(dir);
            return Ok(false);
        }
        RunEnd::Timeout => {
            run.stop().await;
            unlock(dir);
            return Err(format!(
                "git {} timed out after {} s",
                args[0],
                limit.as_secs()
            ));
        }
    };
    let _ = finish_pipe(run.stdout.take()).await;
    if !status.success() {
        let stderr = finish_pipe(run.stderr.take()).await;
        return Err(git_failed(args[0], &stderr));
    }
    let _ = finish_pipe(run.stderr.take()).await;
    Ok(fits(config, dir).await)
}

fn git_failed(name: &str, stderr: &[u8]) -> String {
    let why = String::from_utf8_lossy(stderr);
    let why: String = why
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    format!("git {name} failed: {}", why.trim())
}

async fn fits(config: &Config, dir: &Path) -> bool {
    let (dir, limit) = (dir.to_owned(), config.max_repo_mb.saturating_mul(1 << 20));
    tokio::task::spawn_blocking(move || is_within(dir, limit))
        .await
        .unwrap_or(false)
}

/// Whether everything under `dir` takes at most `limit` bytes. Links are not followed.
fn is_within(dir: PathBuf, limit: u64) -> bool {
    let mut left = limit;
    let mut folders = vec![dir];
    while let Some(folder) = folders.pop() {
        // git deletes temporary files while they are being counted.
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let Some(rest) = left.checked_sub(meta.len().max(BLOCK)) else {
                return false;
            };
            left = rest;
            if meta.is_dir() {
                folders.push(entry.path());
            }
        }
    }
    true
}

/// Extra header, for the host it belongs to only.
fn credential(config: &Config, org: &str, remote: &str) -> Option<(String, String)> {
    let host = host_of(&Url::parse(remote).ok()?);
    let c = config
        .git_credentials
        .iter()
        .find(|c| c.org == org && c.host == host)?;
    let basic = STANDARD.encode(format!("{}:{}", c.username, c.token.expose()));
    Some((
        format!("http.https://{host}/.extraHeader"),
        format!("Authorization: Basic {basic}"),
    ))
}

async fn git(
    config: &Config,
    dir: &Path,
    args: &[&str],
    credential: Option<(String, String)>,
) -> Result<String, String> {
    let limit = Duration::from_secs(config.git_timeout_secs);
    let run = Running::spawn(config, dir, args, credential)?;
    let out = run.output(limit, dir, args[0]).await?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(git_failed(args[0], &out.stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_https_remotes_of_allowed_hosts_pass() {
        let config = Config::default();
        let ok = |r| check_remote(&config, r).is_ok();
        assert!(ok("https://github.com/acme/api.git"));
        for bad in [
            "http://github.com/a/b",
            "https://user:token@github.com/a/b",
            "https://169.254.169.254/latest",
            "https://github.com:8443/a/b",
            "https://github.com.evil.test/a/b",
            "file:///srv/other",
            "ext::sh -c id",
            "--upload-pack=touch /tmp/x",
            "git@github.com:a/b.git",
            "https://github.com/a/b?x=1",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        for bad in ["", "-x", "a..b", "a b", "a/", "x.lock", "a;b", "$(id)"] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
        assert!(check_branch("release/1.x").is_ok());
        assert_eq!(
            remote_id("https://GitHub.com/Acme/Api.git"),
            remote_id("https://github.com/acme/api/")
        );
    }

    #[test]
    fn a_credential_serves_its_organization_only() {
        let config = Config {
            git_credentials: vec![crate::config::GitCredential {
                org: "acme".to_owned(),
                host: "github.com".to_owned(),
                username: "x-access-token".to_owned(),
                token_env: String::new(),
                token: crate::config::Secret::new("t".to_owned()),
            }],
            ..Config::default()
        };
        let url = "https://github.com/acme/api";
        assert!(credential(&config, "acme", url).is_some());
        assert!(credential(&config, "globex", url).is_none());
        assert!(credential(&config, "acme", "https://gitlab.com/acme/api").is_none());
    }

    #[tokio::test]
    async fn a_timed_out_git_is_reaped_and_leaves_no_lock_behind() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let lock = repo.join(".git/shallow.lock");
        std::fs::write(&lock, "lock").unwrap();
        let config = Config {
            git_timeout_secs: 0,
            ..Config::default()
        };
        let err = git(
            &config,
            &repo,
            &["fetch", "--quiet", "--", "https://127.0.0.1:1/none"],
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(!lock.exists(), "the lock outlived the timed out git");
    }

    /// Killing git leaves its `git-remote-https` child alive, which holds the
    /// pipes for as long as the server stays silent.
    #[tokio::test]
    async fn a_silent_server_does_not_outlast_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/none", server.local_addr().unwrap());
        let config = Config {
            git_timeout_secs: 2,
            ..Config::default()
        };
        git(&config, dir.path(), &["init", "--quiet"], None)
            .await
            .unwrap();
        let fetch = ["fetch", "--quiet", "--", &url];
        let started = std::time::Instant::now();
        let run = async {
            tokio::join!(
                git(&config, dir.path(), &fetch, None),
                bounded(&config, dir.path(), &fetch, None),
            )
        };
        let (plain, sized) = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("git was not given up on");
        assert!(plain.unwrap_err().contains("timed out"));
        assert!(sized.unwrap_err().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(server);
    }
}
