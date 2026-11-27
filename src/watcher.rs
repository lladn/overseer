//! Watcher: turns herdr state into wakes and pushes one prompt to an idle manager.

use crate::herdr::Client;
use crate::store::Store;
use anyhow::Result;
use serde_json::json;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One pass: reconcile tasks against herdr, then nudge the manager. Returns log lines.
pub fn tick(
    c: &Client,
    store: &mut Store,
    exe: &str,
    now: i64,
    stale_after_s: u64,
) -> Result<Vec<String>> {
    let mut log = Vec::new();
    match c.agents() {
        Err(e) => log.push(format!("herdr unreachable: {e:#}")),
        Ok(agents) => {
            for t in store.tasks()? {
                let Some(pane) = &t.pane_id else { continue };
                // starting: spawn sets the pane before agent.start, so it may have no agent yet
                if matches!(t.status.as_str(), "starting" | "done" | "failed" | "gone") {
                    continue;
                }
                let Some(a) = agents.iter().find(|a| &a.pane_id == pane) else {
                    store.report(t.id, "gone", "herdr pane has no agent")?;
                    log.push(format!("{}: gone", t.name));
                    continue;
                };
                let mut wakes = Vec::new();
                if a.agent_status == "blocked"
                    && !matches!(t.status.as_str(), "blocked" | "needs-decision")
                {
                    let msg = "herdr shows the worker blocked without a report".to_string();
                    wakes.push(("herdr-blocked", msg));
                }
                if now - t.updated_at > stale_after_s as i64 {
                    wakes.push(("stale", format!("no report for {}s", now - t.updated_at)));
                }
                for (reason, msg) in wakes {
                    if store.wake_once(t.id, reason, &msg)? {
                        log.push(format!("{}: {reason}: {msg}", t.name));
                    }
                }
            }
        }
    }
    // read every tick: attach-manager can change it
    if let Some(pane) = store.meta("manager_pane_id")? {
        let n = store.unpushed_count()?;
        if n > 0 {
            match c.call("agent.get", json!({"target": pane})) {
                Err(e) => log.push(format!("manager unreachable: {e:#}")),
                // a finished turn reads "done" until the pane is viewed, else "idle"
                Ok(r) if matches!(r["agent"]["agent_status"].as_str(), Some("idle" | "done")) => {
                    let text = format!(
                        "overseer wake: {n} new. Run `{exe} ctl wakes`, handle each, then `{exe} ctl ack <seq>...`."
                    );
                    c.call("agent.prompt", json!({"target": pane, "text": text}))?;
                    store.mark_pushed()?;
                    log.push(format!("pushed {n} wake(s) to manager {pane}"));
                }
                Ok(_) => {}
            }
        }
    }
    Ok(log)
}

pub fn run(c: &Client, db: &Path, stale_after_s: u64) -> Result<()> {
    let mut store = Store::open(db)?;
    store.reset_unacked_pushes()?;
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    // ponytail: 2s poll of agent.list + SQLite; per-pane event subscriptions land with the P5 AGENTS pane
    loop {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        match tick(c, &mut store, &exe, now, stale_after_s) {
            Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
            Err(e) => println!("tick failed: {e:#}"),
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
