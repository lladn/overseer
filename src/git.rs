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
    Ok(git(cwd, &["rev-parse", "--show-toplevel"])?.into())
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
    let path = root.join(".overseer/worktrees").join(name);
    let branch = format!("ov/{name}");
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

/// Remove a worktree and its branch.
pub fn worktree_remove(root: &Path, path: &str, branch: &str) -> Result<()> {
    git(root, &["worktree", "remove", "--force", path])?;
    git(root, &["branch", "-D", branch])?;
    Ok(())
}
