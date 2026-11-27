use overseer::store::{NewTask, Store};
use overseer::{git, watcher};
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(cwd: &Path, args: &[&str]) {
    let s = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(s.success(), "git {args:?}");
}

/// Repo with a bare origin and shipped tasks a (merged), b (unmerged), c (remote branch deleted).
fn setup() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("overseer-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (origin, repo) = (dir.join("origin.git"), dir.join("repo"));
    std::fs::create_dir_all(&repo).unwrap();
    run(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    run(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    run(&repo, &["push", "-q", "origin", "main"]);
    let repo = repo.canonicalize().unwrap();
    let db = dir.join("state/state.db");
    let mut s = Store::open(&db).unwrap();
    for name in ["a", "b", "c"] {
        let (wt, branch) = git::worktree_add(&repo, name).unwrap();
        run(&wt, &["commit", "-q", "--allow-empty", "-m", name]);
        run(&wt, &["push", "-q", "origin", &branch]);
        let id = s
            .insert_task(&NewTask {
                name,
                shape: "ship",
                rule: "default",
                profile_json: "{}",
                branch: &branch,
                worktree: wt.to_str().unwrap(),
                validation: None,
            })
            .unwrap();
        s.report(id, "shipped", "pushed").unwrap();
    }
    // a lands on main; c is deleted on origin
    run(&repo, &["merge", "-q", "ov/a"]);
    run(&repo, &["push", "-q", "origin", "main"]);
    run(&repo, &["push", "-q", "origin", "--delete", "ov/c"]);
    (repo, db)
}

#[test]
fn merged_and_deleted_branches_are_cleaned_up() {
    let (repo, db) = setup();
    let log = watcher::poll_merges(&repo, &db).unwrap();
    assert_eq!(log.len(), 2, "{log:?}");
    let status: Vec<_> = (Store::open(&db).unwrap().tasks().unwrap().into_iter())
        .map(|t| t.status)
        .collect();
    assert_eq!(status, ["merged", "shipped", "merged"]);
    assert!(!repo.join(".overseer/worktrees/a").exists());
    assert!(repo.join(".overseer/worktrees/b").exists());
    assert!(!repo.join(".overseer/worktrees/c").exists());
    // nothing left to do for the merged ones
    assert!(watcher::poll_merges(&repo, &db).unwrap().is_empty());
}
