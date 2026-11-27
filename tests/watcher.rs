mod fake_herdr;

use fake_herdr::Fake;
use overseer::herdr::Client;
use overseer::store::{NewTask, Store};
use overseer::watcher::tick;
use std::path::{Path, PathBuf};

const NOW: i64 = 4_000_000_000;
const FRESH: u64 = u64::MAX / 2;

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
    let log = tick(&c, &mut s, "ov", NOW, FRESH).unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(s.tasks().unwrap()[0].status, "gone");
    assert_eq!(s.wakes(true).unwrap().len(), 1);
    assert!(tick(&c, &mut s, "ov", NOW, FRESH).unwrap().is_empty());
    assert_eq!(s.wakes(true).unwrap().len(), 1);
}

#[test]
fn idle_manager_gets_one_prompt() {
    let d = dir("idle");
    let f = Fake::start(&d, true, &[]);
    let c = Client::new(&f.sock);
    let mut s = store(&d);
    s.set_meta("manager_pane_id", "w1:p1").unwrap();
    tick(&c, &mut s, "ov", NOW, FRESH).unwrap();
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
    tick(&c, &mut s, "ov", NOW, FRESH).unwrap();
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
    tick(&c, &mut s, "ov", NOW, FRESH).unwrap();
    assert!(f.calls("agent.prompt").is_empty());
    assert_eq!(s.unpushed_count().unwrap(), 1);
}

#[test]
fn unreachable_herdr_changes_nothing() {
    let d = dir("down");
    let c = Client::new(d.join("nope.sock"));
    let mut s = store(&d);
    let log = tick(&c, &mut s, "ov", NOW, 1).unwrap();
    assert!(log[0].starts_with("herdr unreachable"), "{log:?}");
    assert_eq!(s.tasks().unwrap()[0].status, "working");
    assert!(s.wakes(true).unwrap().is_empty());
}
