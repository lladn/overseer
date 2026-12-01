mod fake_herdr;

use fake_herdr::Fake;
use overseer::herdr::Client;
use overseer::store::{NewTask, Store};
use overseer::watcher::{TickCfg, tick};
use std::path::{Path, PathBuf};

const NOW: i64 = 4_000_000_000;
const FRESH: u64 = u64::MAX / 2;

fn cfg(d: &Path, close_done_panes: bool) -> TickCfg {
    TickCfg {
        exe: "ov".into(),
        repo: d.to_path_buf(),
        db: d.join("s.db"),
        stale_after_s: FRESH,
        max_workers: 4,
        max_relays: 3,
        close_done_panes,
        validator_kind: "claude".into(),
        validator_args: vec!["--model".into(), "m".into()],
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("overseer-watcher-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Store with one "working" task on pane w1:p5.
fn store(d: &Path) -> Store {
    let mut s = Store::open(&d.join("s.db")).unwrap();
    let id = s
        .insert_task(&NewTask {
            name: "a",
            shape: "ship",
            rule: "default",
            profile_json: "{}",
            branch: "ov/a",
            worktree: "/x",
            validation: None,
        })
        .unwrap();
    s.set_pane(id, "w1", "w1:p5").unwrap();
    s.report(id, "working", "go").unwrap();
    s
}

#[test]
fn missing_agent_becomes_gone_once() {
    let d = dir("gone");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    let log = tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(s.tasks().unwrap()[0].status, "gone");
    assert_eq!(s.wakes(true).unwrap().len(), 1);
    assert!(tick(&c, &mut s, &cfg(&d, true), NOW).unwrap().is_empty());
    assert_eq!(s.wakes(true).unwrap().len(), 1);
}

#[test]
fn stuck_starting_task_becomes_gone_with_its_paths() {
    let d = dir("stuck");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    s.report(1, "starting", "x").unwrap();
    // still inside the launch window: left alone
    let t0 = s.tasks().unwrap()[0].updated_at;
    tick(&c, &mut s, &cfg(&d, true), t0 + 10).unwrap();
    assert_eq!(s.tasks().unwrap()[0].status, "starting");
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(s.tasks().unwrap()[0].status, "gone");
    let msg = s.wakes(true).unwrap()[0].msg.clone();
    assert!(msg.contains("/x") && msg.contains("ov/a"), "{msg}");
}

#[test]
fn idle_manager_gets_one_prompt() {
    let d = dir("idle");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    s.set_meta("manager_pane_id", "w1:p1").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    let p = f.calls("agent.prompt");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0]["target"], "w1:p1");
    assert!(
        p[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("overseer wake: 1 new.")
    );
    assert_eq!(s.unpushed_count().unwrap(), 0);
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("agent.prompt").len(), 1);
}

#[test]
fn busy_manager_gets_nothing() {
    let d = dir("busy");
    let f = Fake::start(&d, true, &[]);
    *f.status.lock().unwrap() = "working".into();
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    s.set_meta("manager_pane_id", "w1:p1").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert!(f.calls("agent.prompt").is_empty());
    assert_eq!(s.unpushed_count().unwrap(), 1);
}

#[test]
fn unreachable_herdr_changes_nothing() {
    let d = dir("down");
    let c = Client::new(d.join("nope.sock"));
    let mut s = store(&d);
    let log = tick(
        &c,
        &mut s,
        &TickCfg {
            stale_after_s: 1,
            ..cfg(&d, true)
        },
        NOW,
    )
    .unwrap();
    assert!(log[0].starts_with("herdr unreachable"), "{log:?}");
    assert_eq!(s.tasks().unwrap()[0].status, "working");
    assert!(s.wakes(true).unwrap().is_empty());
}

/// `store` with its task reported done.
fn done_store(d: &Path) -> Store {
    let mut s = store(d);
    s.report(1, "done", "ok").unwrap();
    s
}

#[test]
fn done_pane_is_purged_once() {
    let d = dir("purge");
    let f = Fake::start(&d, true, &["w1:p5"]);
    let c = Client::new(&f.sock);
    let mut s = done_store(&d);
    let log = tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(log, ["a: purged"]);
    let closed = f.calls("pane.close");
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["pane_id"], "w1:p5");
    assert_eq!(s.tasks().unwrap()[0].pane_id, None);
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("pane.close").len(), 1);
}

#[test]
fn done_pane_kept_when_cleanup_off() {
    let d = dir("keep");
    let f = Fake::start(&d, true, &["w1:p5"]);
    let c = Client::new(&f.sock);
    let mut s = done_store(&d);
    tick(&c, &mut s, &cfg(&d, false), NOW).unwrap();
    assert!(f.calls("pane.close").is_empty());
    assert_eq!(s.tasks().unwrap()[0].pane_id.as_deref(), Some("w1:p5"));
}

#[test]
fn done_task_without_agent_just_clears_pane() {
    let d = dir("orphan");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = done_store(&d);
    assert_eq!(s.wakes(true).unwrap().len(), 1);
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(s.tasks().unwrap()[0].pane_id, None);
    assert_eq!(s.wakes(true).unwrap().len(), 1);
}

#[test]
fn done_task_with_validation_starts_validator() {
    let d = dir("validate");
    std::fs::create_dir_all(d.join("briefs")).unwrap();
    let f = Fake::start(&d, true, &["w1:p5"]);
    let c = Client::new(&f.sock);
    let mut s = done_store(&d);
    s.set_validation(1, "pending").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("pane.close").len(), 1);
    let t = &s.tasks().unwrap()[0];
    assert_eq!(
        (t.status.as_str(), t.validation.as_deref()),
        ("validating", Some("started"))
    );
    // the validator starts on a thread
    for _ in 0..100 {
        if !f.calls("agent.prompt").is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(f.calls("agent.start")[0]["name"], "a-validate");
    let tab = &f.calls("tab.create")[0];
    assert_eq!(
        (tab["label"].as_str(), tab["cwd"].as_str()),
        (Some("a-validate"), Some("/x"))
    );
    assert_eq!(f.calls("agent.prompt").len(), 1);
    assert!(d.join("briefs/t_1.validate.md").exists());
    // a second tick does not start another
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("agent.start").len(), 1);
}

#[test]
fn shipped_task_without_agent_is_not_gone() {
    let d = dir("shipped");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    s.report(1, "shipped", "pr").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    let t = &s.tasks().unwrap()[0];
    assert_eq!((t.status.as_str(), t.pane_id.as_deref()), ("shipped", None));
    assert_eq!(s.wakes(true).unwrap().len(), 1);
}

#[test]
fn quiet_holds_routine_wakes_until_an_urgent_one() {
    let d = dir("quiet");
    let f = Fake::start(&d, true, &["w1:p5"]);
    let c = Client::new(&f.sock);
    let mut s = done_store(&d);
    s.set_meta("manager_pane_id", "w1:p1").unwrap();
    s.set_meta("quiet", "on").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert!(f.calls("agent.prompt").is_empty());
    assert_eq!(s.unpushed_count().unwrap(), 1);
    // an urgent wake pushes the whole batch
    s.report(1, "blocked", "stuck").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    let p = f.calls("agent.prompt");
    assert_eq!(p.len(), 1);
    let text = p[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("overseer wake: 2 new (1 urgent, 1 routine"),
        "{text}"
    );
    assert_eq!(s.unpushed_count().unwrap(), 0);
    // quiet off pushes a queued backlog
    s.report(1, "done", "again").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("agent.prompt").len(), 1);
    s.set_meta("quiet", "off").unwrap();
    tick(&c, &mut s, &cfg(&d, true), NOW).unwrap();
    assert_eq!(f.calls("agent.prompt").len(), 2);
}
