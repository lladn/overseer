//! Watcher: turns herdr state into wakes and pushes one prompt to an idle manager.

use crate::git;
use crate::herdr::Client;
use crate::store::Store;
use anyhow::Result;
use serde_json::json;
use std::path::PathBuf;

pub struct TickCfg {
    pub exe: String,
    pub repo: PathBuf,
    pub stale_after_s: u64,
    pub close_done_panes: bool,
}

/// One pass: reconcile tasks against herdr, then nudge the manager. Returns log lines.
pub fn tick(c: &Client, store: &mut Store, cfg: &TickCfg, now: i64) -> Result<Vec<String>> {
    let exe = &cfg.exe;
    let mut log = Vec::new();
    match c.agents() {
        Err(e) => log.push(format!("herdr unreachable: {e:#}")),
        Ok(agents) => {
            for t in store.tasks()? {
                let Some(pane) = &t.pane_id else { continue };
                // starting: spawn sets the pane before agent.start, so it may have no agent yet
                if t.status == "starting" {
                    continue;
                }
                let Some(a) = agents.iter().find(|a| &a.pane_id == pane) else {
                    if !matches!(t.status.as_str(), "done" | "failed" | "gone") {
                        store.report(t.id, "gone", "herdr pane has no agent")?;
                        log.push(format!("{}: gone", t.name));
                    }
                    store.clear_pane(t.id)?;
                    continue;
                };
                // a finished turn reads "done" until the pane is viewed, else "idle"
                if t.status == "done"
                    && cfg.close_done_panes
                    && matches!(a.agent_status.as_str(), "idle" | "done")
                {
                    c.call("pane.close", json!({"pane_id": pane}))?;
                    store.clear_pane(t.id)?;
                    log.push(format!("{}: purged", t.name));
                    if t.shape == "scout"
                        && let Err(e) = git::worktree_remove(&cfg.repo, &t.worktree, &t.branch)
                    {
                        log.push(format!("{}: worktree remove failed: {e:#}", t.name));
                    }
                    continue;
                }
                if matches!(t.status.as_str(), "done" | "failed" | "gone") {
                    continue;
                }
                let mut wakes = Vec::new();
                if a.agent_status == "blocked"
                    && !matches!(t.status.as_str(), "blocked" | "needs-decision")
                {
                    let msg = "herdr shows the worker blocked without a report".to_string();
                    wakes.push(("herdr-blocked", msg));
                }
                if now - t.updated_at > cfg.stale_after_s as i64 {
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
