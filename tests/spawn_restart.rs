#[path = "fake_herdr.rs"]
mod fake_herdr;

use fake_herdr::Fake;
use overseer::ctl::{SpawnReq, list_json, spawn_task};
use overseer::herdr::Client;
use overseer::store::Store;
use overseer::watcher::{TickCfg, tick};
use std::path::{Path, PathBuf};
use std::process::Command;

const BRIEF: &str = "# Task\nx\n## Done when\ny\n## Delivery\nz\n";

/// Temp dir holding a git repo with one commit, a state dir and a fake herdr.
struct Env {
    dir: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

fn git(cwd: &Path, args: &[&str]) {
    let s = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(s.success(), "git {args:?}");
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("overseer-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let repo = repo.canonicalize().unwrap();
    std::fs::write(dir.join("brief.md"), BRIEF).unwrap();
    let db = dir.join("state/state.db");
    Env { dir, repo, db }
}

fn req(e: &Env, name: &str) -> SpawnReq {
    SpawnReq {
        name: name.into(),
        shape: "ship".into(),
        rule: "default".into(),
        profile_json: "{}".into(),
        kind: "claude".into(),
        args: vec!["--model".into(), "m".into()],
        brief: e.dir.join("brief.md"),
        validate: false,
    }
}

fn spawn(e: &Env, f: &Fake, name: &str, max: u32) -> anyhow::Result<overseer::store::Task> {
    spawn_task(
        &Client::new(&f.sock),
        &e.db,
        &e.repo,
        "w1",
        &req(e, name),
        max,
    )
}

#[test]
fn spawn_creates_tab_worktree_brief() {
    let e = env("first");
    let f = Fake::start(&e.dir, false, &[]);
    let t = spawn(&e, &f, "alpha", 4).unwrap();
    assert_eq!(
        (t.id, t.status.as_str(), t.pane_id.as_deref()),
        (1, "working", Some("w1:p2"))
    );
    let create = &f.calls("tab.create")[0];
    assert_eq!(create["env"]["OVERSEER_TASK"], "t_1");
    assert_eq!(create["env"]["OVERSEER_STATE"], e.db.to_str().unwrap());
    assert_eq!(create["cwd"], t.worktree.as_str());
    for m in ["agent.start", "agent.get", "agent.prompt"] {
        assert_eq!(f.calls(m).len(), 1, "{m}");
    }
    assert!(Path::new(&t.worktree).is_dir());
    assert_eq!(t.branch, "ov/alpha");
    let brief = std::fs::read_to_string(t.brief_path.unwrap()).unwrap();
    assert!(brief.contains("task t_1, shape ship"), "{brief}");
    let exclude = std::fs::read_to_string(e.repo.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|l| l == "/.overseer/"));
}

fn spawn_validated(e: &Env, f: &Fake, name: &str, validate: bool) -> overseer::store::Task {
    let req = SpawnReq {
        validate,
        ..req(e, name)
    };
    spawn_task(&Client::new(&f.sock), &e.db, &e.repo, "w1", &req, 4).unwrap()
}

#[test]
fn validation_needs_an_initialized_repo() {
    let e = env("validation");
    let f = Fake::start(&e.dir, false, &[]);
    // no `no-mistakes` remote: off
    let t = spawn_validated(&e, &f, "alpha", true);
    assert_eq!(t.validation, None);
    git(&e.repo, &["remote", "add", "no-mistakes", "/nowhere"]);
    let t = spawn_validated(&e, &f, "beta", true);
    assert_eq!(t.validation.as_deref(), Some("pending"));
    let brief = std::fs::read_to_string(t.brief_path.unwrap()).unwrap();
    assert!(brief.contains("Do not push"), "{brief}");
    assert!(e.dir.join("state/briefs/t_2.intent.md").exists());
    // --no-validate or tool "none"
    let t = spawn_validated(&e, &f, "gamma", false);
    assert_eq!(t.validation, None);
}

#[test]
fn each_spawn_gets_its_own_tab() {
    let e = env("split");
    let f = Fake::start(&e.dir, true, &[]);
    spawn(&e, &f, "alpha", 4).unwrap();
    spawn(&e, &f, "beta", 4).unwrap();
    let labels: Vec<_> = f
        .calls("tab.create")
        .iter()
        .map(|c| c["label"].clone())
        .collect();
    assert_eq!(labels, ["alpha", "beta"]);
    assert!(f.calls("pane.split").is_empty());
}

#[test]
fn brief_missing_delivery_refused() {
    let e = env("brief");
    std::fs::write(e.dir.join("brief.md"), "# Task\n# Done-when\n").unwrap();
    let f = Fake::start(&e.dir, false, &[]);
    let err = spawn(&e, &f, "alpha", 4).unwrap_err().to_string();
    assert!(err.contains("delivery"), "{err}");
    assert!(!e.repo.join(".overseer/worktrees/alpha").exists());
    assert!(Store::open(&e.db).unwrap().tasks().unwrap().is_empty());
}

#[test]
fn spawn_at_cap_queues_and_a_free_slot_launches_it() {
    let e = env("max");
    let f = Fake::start(&e.dir, false, &[]);
    spawn(&e, &f, "alpha", 1).unwrap();
    let t = spawn(&e, &f, "beta", 1).unwrap();
    assert_eq!((t.status.as_str(), t.pane_id), ("queued", None));
    assert!(!e.repo.join(".overseer/worktrees/beta").exists());
    assert_eq!(f.calls("agent.start").len(), 1);
    let mut s = Store::open(&e.db).unwrap();
    assert_eq!(s.active_count().unwrap(), 1);
    let cfg = TickCfg {
        exe: "ov".into(),
        repo: e.repo.clone(),
        db: e.db.clone(),
        stale_after_s: u64::MAX / 2,
        max_workers: 1,
        max_relays: 3,
        close_done_panes: true,
        validator_kind: "claude".into(),
        validator_args: vec![],
    };
    let c = Client::new(&f.sock);
    // no free slot: the queued task stays queued
    tick(&c, &mut s, &cfg, 4_000_000_000).unwrap();
    assert_eq!(f.calls("agent.start").len(), 1);
    s.report(1, "done", "ok").unwrap();
    tick(&c, &mut s, &cfg, 4_000_000_000).unwrap();
    // the launch runs on a thread
    for _ in 0..100 {
        if s.tasks().unwrap()[1].status == "working" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(s.tasks().unwrap()[1].status, "working");
    assert!(e.repo.join(".overseer/worktrees/beta").is_dir());
    assert_eq!(f.calls("agent.start").len(), 2);
}

#[test]
fn report_survives_restart() {
    let e = env("restart");
    let f = Fake::start(&e.dir, false, &[]);
    spawn(&e, &f, "alpha", 4).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_overseer"))
        .args(["ctl", "report", "done", "ok"])
        .env("OVERSEER_STATE", &e.db)
        .env("OVERSEER_TASK", "t_1")
        .output()
        .unwrap();
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    let s = Store::open(&e.db).unwrap();
    assert_eq!(s.tasks().unwrap()[0].status, "done");
    let reports = s.reports(1).unwrap();
    assert_eq!(
        reports.last().unwrap(),
        &("done".to_string(), "ok".to_string())
    );
    let gone = Fake::start(&e.dir, false, &[]);
    let v = list_json(&Client::new(&gone.sock), &e.db).unwrap();
    assert_eq!(v[0]["herdr"], "gone");
    let f2 = Fake::start(&e.dir, false, &["w1:p2"]);
    let v = list_json(&Client::new(&f2.sock), &e.db).unwrap();
    assert_eq!(v[0]["herdr"], "idle");
}

#[test]
fn bad_verb_fails() {
    let out = Command::new(env!("CARGO_BIN_EXE_overseer"))
        .args(["ctl", "report", "bogus", "x"])
        .env("OVERSEER_STATE", "/nonexistent/x.db")
        .env("OVERSEER_TASK", "t_1")
        .output()
        .unwrap();
    assert!(!out.status.success());
}
