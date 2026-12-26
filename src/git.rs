//! A thin wrapper around the `git` binary.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{process::Command, time::timeout};

/// Set in clones that we created, because we discard local changes in them.
const MANAGED_KEY: &str = "mini-md-mcp.managed";

const NETWORK_TIMEOUT: Duration = Duration::from_secs(30);
const CLONE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct Repo {
    dir: PathBuf,
    branch: String,
}

impl Repo {
    /// Open the clone at `dir`, creating it if needed.
    pub async fn open(remote: &str, branch: &str, dir: &Path) -> Result<Self> {
        let repo = Self {
            dir: dir.to_owned(),
            branch: branch.to_owned(),
        };

        let is_empty = match std::fs::read_dir(dir) {
            Ok(mut entries) => entries.next().is_none(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(e) => return Err(e).with_context(|| format!("could not read {}", dir.display())),
        };
        if is_empty {
            let mut clone = command();
            clone
                .args(["clone", "--quiet", "--branch", branch])
                .args(["--config", &format!("{MANAGED_KEY}=true"), "--", remote])
                .arg(dir);
            run(clone, CLONE_TIMEOUT)
                .await
                .with_context(|| format!("could not clone branch {branch:?} of the remote"))?;
            return Ok(repo);
        }

        ensure!(
            dir.join(".git").is_dir()
                && repo
                    .git(["config", "--local", "--get", MANAGED_KEY])
                    .await
                    .is_ok(),
            "{} was not created by mini-md-mcp, and it would discard local changes there: \
             choose an empty or missing directory",
            dir.display()
        );
        // Left behind if we were killed during a git command.
        let _ = std::fs::remove_file(dir.join(".git/index.lock"));
        repo.git(["remote", "set-url", "origin", remote]).await?;
        repo.git(["checkout", "--quiet", "--force", "-B", branch])
            .await?;
        Ok(repo)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn remote_ref(&self) -> String {
        format!("refs/remotes/origin/{}", self.branch)
    }

    pub async fn fetch(&self) -> Result<()> {
        let refspec = format!("+refs/heads/{}:{}", self.branch, self.remote_ref());
        self.git_within(NETWORK_TIMEOUT, ["fetch", "--quiet", "origin", &refspec])
            .await
            .context("could not fetch from the remote")?;
        Ok(())
    }

    pub async fn push(&self) -> Result<()> {
        let refspec = format!("HEAD:refs/heads/{}", self.branch);
        self.git_within(NETWORK_TIMEOUT, ["push", "--quiet", "origin", &refspec])
            .await
            .context("could not push to the remote")?;
        Ok(())
    }

    /// The remote's commit, as of the last fetch or push.
    pub async fn remote_head(&self) -> Result<String> {
        self.git(["rev-parse", "--verify", &self.remote_ref()])
            .await
    }

    /// Has the remote got our latest commit, as of the last fetch or push?
    pub async fn is_pushed(&self) -> bool {
        self.git(["merge-base", "--is-ancestor", "HEAD", &self.remote_ref()])
            .await
            .is_ok()
    }

    /// Make the working tree match the remote, discarding everything else.
    pub async fn reset_to_remote(&self) -> Result<()> {
        self.git(["reset", "--quiet", "--hard", &self.remote_ref()])
            .await?;
        // Also removes empty directories.
        self.git(["clean", "--quiet", "-ffdx"]).await?;
        Ok(())
    }

    /// Commit all changes, returning the short commit hash, or `None` if there
    /// was nothing to commit.
    pub async fn commit(&self, author: &str, message: &str) -> Result<Option<String>> {
        // Force, so that .gitignore can't hide a note we were asked to save.
        self.git(["add", "--all", "--force"]).await?;
        if self.git(["diff", "--cached", "--quiet"]).await.is_ok() {
            return Ok(None);
        }

        let mut commit = self.command();
        commit
            .args(["-c", "commit.gpgsign=false", "commit", "--quiet"])
            .args(["--no-verify", "-m", message]);
        for role in ["AUTHOR", "COMMITTER"] {
            commit
                .env(format!("GIT_{role}_NAME"), author)
                .env(format!("GIT_{role}_EMAIL"), format!("{author}@mini-md-mcp"));
        }
        run(commit, NETWORK_TIMEOUT).await?;
        Ok(Some(self.git(["rev-parse", "--short", "HEAD"]).await?))
    }

    /// Recent commits, newest first. Includes diffs if `path` is given.
    pub async fn log(
        &self,
        since: Option<&str>,
        path: Option<&str>,
        limit: usize,
    ) -> Result<String> {
        let mut args = vec![
            "log".to_owned(),
            format!("--max-count={limit}"),
            "--date=iso-strict".to_owned(),
            "--format=%n%h %ad %an%n%w(0,4,4)%B%w(0,0,0)".to_owned(),
        ];
        if let Some(since) = since {
            args.push(format!("--since={since}"));
        }
        match path {
            Some(path) => {
                args.push("--patch".to_owned());
                if path.ends_with(".md") {
                    args.push("--follow".to_owned());
                }
                args.extend([self.remote_ref(), "--".to_owned(), path.to_owned()]);
            }
            None => args.extend(["--name-status".to_owned(), self.remote_ref()]),
        }
        self.git(args).await
    }

    fn command(&self) -> Command {
        let mut command = command();
        command.current_dir(&self.dir);
        command
    }

    async fn git<S: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = S>) -> Result<String> {
        self.git_within(NETWORK_TIMEOUT, args).await
    }

    async fn git_within<S: AsRef<OsStr>>(
        &self,
        limit: Duration,
        args: impl IntoIterator<Item = S>,
    ) -> Result<String> {
        let mut command = self.command();
        command.args(args);
        run(command, limit).await
    }
}

fn command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Run a git command and return its trimmed stdout.
async fn run(mut command: Command, limit: Duration) -> Result<String> {
    let output = timeout(limit, command.output())
        .await
        .with_context(|| format!("git took longer than {} seconds", limit.as_secs()))?
        .context("could not run git")?;
    if !output.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
