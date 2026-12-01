#[path = "fake_herdr.rs"]
mod fake_herdr;

use fake_herdr::Fake;
use overseer::ctl::{SpawnReq, spawn_task};
use overseer::herdr::Client;
use overseer::store::{Store, Task};
use overseer::watcher::{TickCfg, tick};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NOW: i64 = 4_000_000_000;
const BRIEF: &str = "# Task\nbuild x\n## Done when\ny\n## Delivery\nz\n";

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
    let dir = std::env::temp_dir().join(format!("overseer-relay-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    std::fs::write(dir.join("brief.md"), BRIEF).unwrap();
    Env {
        db: dir.join("state/state.db"),
        repo: repo.canonicalize().unwrap(),
        dir,
    }
}

fn cfg(e: &Env, max_relays: u32) -> TickCfg {
    TickCfg {
        exe: "ov".into(),
        repo: e.repo.clone(),
        db: e.db.clone(),
        stale_after_s: u64::MAX / 2,
        max_workers: 4,
        max_relays,
        close_done_panes: true,
        validator_kind: "claude".into(),
        validator_args: vec![],
    }
}

fn spawn(e: &Env, f: &Fake) -> Task {
    let req = SpawnReq {
        name: "alpha".into(),
        shape: "ship".into(),
        rule: "default".into(),
        profile_json: "{}".into(),
        kind: "claude".into(),
        args: vec!["--model".into(), "m".into()],
        brief: e.dir.join("brief.md"),
        validate: false,
    };
    spawn_task(&Client::new(&f.sock), &e.db, &e.repo, "w1", &req, 4).unwrap()
}

/// The worker writes a handoff and reports it, as the stop hook asks.
fn hand_off(e: &Env, s: &mut Store, text: &str) {
    let path = e.dir.join("state/handoffs/t_1.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    s.report(1, "handoff", &path.to_string_lossy()).unwrap();
}

fn wait_working(s: &Store) {
    for _ in 0..100 {
        if s.tasks().unwrap()[0].status == "working" {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("relaunch never reported working");
}

#[test]
fn handoff_relays_into_the_same_worktree_branch_and_task() {
    let e = env("relay");
    let f = Fake::start(&e.dir, false, &["w1:p2"]);
    let first = spawn(&e, &f);
    std::fs::write(Path::new(&first.worktree).join("wip.txt"), "half done").unwrap();
    let c = Client::new(&f.sock);
    let mut s = Store::open(&e.db).unwrap();
    hand_off(&e, &mut s, "DONE: a. LEFT: b. GOTCHA: c.");
    let log = tick(&c, &mut s, &cfg(&e, 3), NOW).unwrap();
    assert!(log[0].contains("relay 1/3"), "{log:?}");
    wait_working(&s);
    let t = &s.tasks().unwrap()[0];
    assert_eq!(
        (
            t.id,
            t.name.as_str(),
            t.branch.as_str(),
            t.worktree.as_str()
        ),
        (1, "alpha", "ov/alpha", first.worktree.as_str())
    );
    // old pane closed, fresh agent started in the same worktree with the same task env
    assert_eq!(f.calls("pane.close").len(), 1);
    assert_eq!(f.calls("agent.start").len(), 2);
    let create = &f.calls("tab.create")[1];
    assert_eq!(create["cwd"], first.worktree.as_str());
    assert_eq!(create["env"]["OVERSEER_TASK"], "t_1");
    assert_eq!(
        std::fs::read_to_string(Path::new(&t.worktree).join("wip.txt")).unwrap(),
        "half done"
    );
    let brief = std::fs::read_to_string(t.brief_path.as_ref().unwrap()).unwrap();
    assert!(
        brief.contains("build x") && brief.contains("shape ship"),
        "{brief}"
    );
    assert!(brief.contains("GOTCHA: c."), "{brief}");
    let wakes = s.wakes(false).unwrap();
    assert_eq!((wakes.len(), wakes[0].reason.as_str()), (1, "relayed"));
    assert!(wakes[0].msg.contains("1/3"), "{wakes:?}");
    // a repeat tick does not relay again
    assert!(tick(&c, &mut s, &cfg(&e, 3), NOW).unwrap().is_empty());
    assert_eq!(f.calls("tab.create").len(), 2);
}

#[test]
fn past_the_cap_the_task_needs_a_decision_and_keeps_its_pane() {
    let e = env("cap");
    let f = Fake::start(&e.dir, false, &["w1:p2"]);
    spawn(&e, &f);
    let c = Client::new(&f.sock);
    let mut s = Store::open(&e.db).unwrap();
    hand_off(&e, &mut s, "one");
    tick(&c, &mut s, &cfg(&e, 1), NOW).unwrap();
    wait_working(&s);
    hand_off(&e, &mut s, "two");
    tick(&c, &mut s, &cfg(&e, 1), NOW).unwrap();
    let t = &s.tasks().unwrap()[0];
    assert_eq!(t.status, "needs-decision");
    assert!(t.pane_id.is_some());
    assert_eq!(
        f.calls("pane.close").len(),
        1,
        "only the first relay closed a pane"
    );
    assert_eq!(f.calls("tab.create").len(), 2);
    let w = s.wakes(false).unwrap();
    let last = w.last().unwrap();
    assert_eq!(last.reason, "needs-decision");
    assert!(
        last.msg.contains("cap 1") && last.msg.contains("ov/alpha"),
        "{}",
        last.msg
    );
}

#[test]
fn unreadable_handoff_needs_a_decision() {
    let e = env("missing");
    let f = Fake::start(&e.dir, false, &["w1:p2"]);
    spawn(&e, &f);
    let mut s = Store::open(&e.db).unwrap();
    s.report(1, "handoff", "/nonexistent/h.md").unwrap();
    tick(&Client::new(&f.sock), &mut s, &cfg(&e, 3), NOW).unwrap();
    assert_eq!(s.tasks().unwrap()[0].status, "needs-decision");
    assert!(f.calls("pane.close").is_empty());
}

#[test]
fn handoff_is_a_report_verb() {
    let e = env("verb");
    let f = Fake::start(&e.dir, false, &[]);
    spawn(&e, &f);
    let out = Command::new(env!("CARGO_BIN_EXE_overseer"))
        .args(["ctl", "report", "handoff", "/p/h.md"])
        .env("OVERSEER_STATE", &e.db)
        .env("OVERSEER_TASK", "t_1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let s = Store::open(&e.db).unwrap();
    assert_eq!(s.tasks().unwrap()[0].status, "handoff");
    // the watcher relays it: no manager wake for the handoff itself
    assert!(s.wakes(false).unwrap().is_empty());
}

/// Run the stop hook for a transcript with `tokens` of context; returns stdout.
fn stop_hook(e: &Env, session: &str, tokens: u64, limit: u64) -> String {
    let home = e.dir.join("home");
    std::fs::create_dir_all(home.join(".config/overseer")).unwrap();
    std::fs::write(
        home.join(".config/overseer/config.toml"),
        format!("[limits]\ncontext_tokens = {limit}\n"),
    )
    .unwrap();
    let transcript = e.dir.join("t.jsonl");
    std::fs::write(
        &transcript,
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"usage\":{{\"input_tokens\":{tokens},\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_overseer"))
        .args(["ctl", "stop-hook"])
        .env("HOME", &home)
        .env("OVERSEER_STATE", &e.db)
        .env("OVERSEER_TASK", "t_1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({"session_id": session, "transcript_path": transcript});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn stop_hook_blocks_once_past_the_limit() {
    let e = env("hook");
    assert_eq!(stop_hook(&e, "s1", 99, 100), "", "under the limit");
    let out = stop_hook(&e, "s1", 150, 100);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let reason = v["reason"].as_str().unwrap();
    assert_eq!(v["decision"], "block");
    assert!(
        reason.contains("ctl report handoff") && reason.contains("handoffs/t_1.md"),
        "{reason}"
    );
    assert_eq!(stop_hook(&e, "s1", 150, 100), "", "fires once per session");
    assert!(
        !stop_hook(&e, "s2", 150, 100).is_empty(),
        "a fresh session fires again"
    );
}

#[test]
fn stop_hook_leaves_a_finished_worker_alone() {
    let e = env("hook-done");
    let f = Fake::start(&e.dir, false, &[]);
    spawn(&e, &f);
    let mut s = Store::open(&e.db).unwrap();
    s.report(1, "done", "ok").unwrap();
    assert_eq!(stop_hook(&e, "s1", 150, 100), "");
    s.report(1, "working", "more").unwrap();
    assert!(
        !stop_hook(&e, "s1", 150, 100).is_empty(),
        "no flag was spent"
    );
}
