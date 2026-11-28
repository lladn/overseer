//! Shell-outs to git.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn root(cwd: &Path) -> Result<PathBuf> {
    Ok(git(cwd, &["rev-parse", "--show-toplevel"])
        .context("run overseer from inside a git repository")?
        .into())
}

/// Where `worktree_add` puts `<name>`: (path, branch).
pub fn worktree_path(root: &Path, name: &str) -> (PathBuf, String) {
    (
        root.join(".overseer/worktrees").join(name),
        format!("ov/{name}"),
    )
}

/// Add `<root>/.overseer/worktrees/<name>` on new branch `ov/<name>`; returns (path, branch).
pub fn worktree_add(root: &Path, name: &str) -> Result<(PathBuf, String)> {
    let common = root.join(git(root, &["rev-parse", "--git-common-dir"])?);
    let exclude = common.join("info/exclude");
    let text = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !text.lines().any(|l| l == "/.overseer/") {
        std::fs::create_dir_all(common.join("info"))?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude)?;
        let nl = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        writeln!(f, "{nl}/.overseer/")?;
    }
    let (path, branch) = worktree_path(root, name);
    git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &path.to_string_lossy(),
            "HEAD",
        ],
    )?;
    Ok((path, branch))
}

/// Remove a worktree and its branch. Refuses when that would lose work (R3): uncommitted
/// changes, or commits that no remote-tracking ref and no other local branch contains.
/// Call after a fetch so remote refs are current.
pub fn worktree_remove(root: &Path, path: &str, branch: &str) -> Result<()> {
    let wt = Path::new(path);
    if wt.exists() && !git(wt, &["status", "--porcelain"])?.is_empty() {
        bail!("unlanded work: uncommitted changes in {path}");
    }
    let only_here = git(
        root,
        &[
            "rev-list",
            "--count",
            branch,
            "--not",
            "--remotes",
            &format!("--exclude={branch}"),
            "--branches",
        ],
    )?;
    if only_here != "0" {
        bail!("unlanded work: {only_here} commit(s) on {branch} exist nowhere else");
    }
    git(root, &["worktree", "remove", path])?;
    git(root, &["branch", "-D", branch])?;
    Ok(())
}

/// True if remote `name` exists (no-mistakes adds a `no-mistakes` remote on init).
pub fn has_remote(root: &Path, name: &str) -> bool {
    git(root, &["remote", "get-url", name]).is_ok()
}

/// Update remote-tracking refs from origin, dropping deleted branches.
pub fn fetch_prune(root: &Path) -> Result<()> {
    git(root, &["fetch", "--prune", "origin"]).map(drop)
}

/// Origin's default branch, from `ref: refs/heads/<x>\tHEAD`.
pub fn origin_default(root: &Path) -> Result<String> {
    let out = git(root, &["ls-remote", "--symref", "origin", "HEAD"])?;
    (out.lines())
        .find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"))
        .map(String::from)
        .context("origin has no default branch: check that `origin` is reachable and has a HEAD")
}

/// True if `branch` is gone from origin or contained in origin's `default` (call after a fetch).
pub fn merged(root: &Path, branch: &str, default: &str) -> bool {
    let remote = format!("origin/{branch}");
    let gone = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/remotes/{remote}"),
        ],
    );
    let into = format!("origin/{default}");
    gone.is_err() || git(root, &["merge-base", "--is-ancestor", &remote, &into]).is_ok()
}
