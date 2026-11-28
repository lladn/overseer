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

/// Repo with a bare origin and shipped tasks a (merged), b (unmerged),
/// c (remote branch deleted unmerged), d (merged, uncommitted file left behind).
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
    for name in ["a", "b", "c", "d"] {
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
    // a and d land on main; c is deleted on origin without landing
    run(&repo, &["merge", "-q", "ov/a", "ov/d"]);
    run(&repo, &["push", "-q", "origin", "main"]);
    run(&repo, &["push", "-q", "origin", "--delete", "ov/c"]);
    std::fs::write(repo.join(".overseer/worktrees/d/notes.txt"), "wip").unwrap();
    (repo, db)
}

#[test]
fn merged_branches_are_cleaned_up_and_unlanded_work_is_kept() {
    let (repo, db) = setup();
    let log = watcher::poll_merges(&repo, &db).unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(
        log.iter()
            .any(|l| l.starts_with("c: worktree kept: unlanded work: 1 commit"))
    );
    assert!(
        log.iter()
            .any(|l| l.starts_with("d: worktree kept: unlanded work: uncommitted"))
    );
    let s = Store::open(&db).unwrap();
    let status: Vec<_> = (s.tasks().unwrap().into_iter()).map(|t| t.status).collect();
    assert_eq!(status, ["merged", "shipped", "shipped", "shipped"]);
    assert!(!repo.join(".overseer/worktrees/a").exists());
    for kept in ["b", "c", "d"] {
        assert!(
            repo.join(".overseer/worktrees").join(kept).exists(),
            "{kept}"
        );
    }
    // each refusal wakes the manager once, not on every poll
    let unlanded = |s: &Store| -> Vec<String> {
        (s.wakes(false).unwrap().into_iter())
            .filter(|w| w.reason == "unlanded")
            .map(|w| w.task)
            .collect()
    };
    assert_eq!(unlanded(&s), ["c", "d"]);
    let again = watcher::poll_merges(&repo, &db).unwrap();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(unlanded(&s), ["c", "d"]);
}
