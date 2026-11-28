//! Watcher: turns herdr state into wakes and pushes one prompt to an idle manager.

use crate::ctl::{Start, start_agent};
use crate::git;
use crate::herdr::Client;
use crate::store::{Store, Task};
use anyhow::{Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

const VALIDATOR: &str = include_str!("prompts/validator.md");
/// Statuses nothing more is expected from; no stale/blocked/gone wakes.
const TERMINAL: &[&str] = &["done", "failed", "gone", "shipped", "merged"];
/// A validator pane may exist a moment before its agent does.
const VALIDATOR_GRACE_S: i64 = 30;

pub struct TickCfg {
    pub exe: String,
    pub repo: PathBuf,
    pub db: PathBuf,
    pub stale_after_s: u64,
    pub close_done_panes: bool,
    /// Launch (herdr kind and args) for the validator agent.
    pub validator_kind: String,
    pub validator_args: Vec<String>,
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
                if t.status == "starting"
                    || (t.status == "validating" && now - t.updated_at < VALIDATOR_GRACE_S)
                {
                    continue;
                }
                let Some(a) = agents.iter().find(|a| &a.pane_id == pane) else {
                    if !TERMINAL.contains(&t.status.as_str()) {
                        store.report(t.id, "gone", "herdr pane has no agent")?;
                        log.push(format!("{}: gone", t.name));
                    }
                    store.clear_pane(t.id)?;
                    continue;
                };
                // a finished turn reads "done" until the pane is viewed, else "idle"
                if matches!(t.status.as_str(), "done" | "shipped")
                    && cfg.close_done_panes
                    && matches!(a.agent_status.as_str(), "idle" | "done")
                {
                    c.call("pane.close", json!({"pane_id": pane}))?;
                    store.clear_pane(t.id)?;
                    let what = if t.validation.as_deref() == Some("started") {
                        "validator purged"
                    } else {
                        "purged"
                    };
                    log.push(format!("{}: {what}", t.name));
                    if t.shape == "scout"
                        && let Err(e) = git::worktree_remove(&cfg.repo, &t.worktree, &t.branch)
                    {
                        if store.wake_once(t.id, "unlanded", &format!("{e:#}"))? {
                            log.push(format!("{}: worktree kept: {e:#}", t.name));
                        }
                    }
                    if t.status == "done" && t.validation.as_deref() == Some("pending") {
                        store.set_validation(t.id, "started")?;
                        store.report(t.id, "validating", "starting validator")?;
                        log.push(format!("{}: validator starting", t.name));
                        start_validator(c, cfg, t);
                    }
                    continue;
                }
                if TERMINAL.contains(&t.status.as_str()) {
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

/// Start the validator on a thread: the readiness wait must not block the tick.
fn start_validator(c: &Client, cfg: &TickCfg, t: Task) {
    let (c, db, exe) = (c.clone(), cfg.db.clone(), cfg.exe.clone());
    let launch = (cfg.validator_kind.clone(), cfg.validator_args.clone());
    std::thread::spawn(move || {
        if let Err(e) = run_validator(&c, &db, &exe, &launch, &t)
            && let Ok(mut s) = Store::open(&db)
        {
            let _ = s.report(t.id, "failed", &format!("validator start failed: {e:#}"));
        }
    });
}

fn run_validator(
    c: &Client,
    db: &Path,
    exe: &str,
    (kind, args): &(String, Vec<String>),
    t: &Task,
) -> Result<()> {
    let task = format!("t_{}", t.id);
    let briefs = db.parent().context("db has no parent dir")?.join("briefs");
    let brief = briefs.join(format!("{task}.validate.md"));
    let intent = briefs.join(format!("{task}.intent.md"));
    let text = VALIDATOR
        .replace("{overseer}", exe)
        .replace("{task}", &task)
        .replace("{branch}", &t.branch)
        .replace("{intent}", &intent.to_string_lossy());
    std::fs::write(&brief, text)?;
    let prompt = format!(
        "Your overseer validator brief is at {}. Read it fully and follow it.",
        brief.display()
    );
    let start = Start {
        workspace: t.workspace_id.as_deref().context("task has no workspace")?,
        cwd: &t.worktree,
        env: &json!({"OVERSEER_STATE": db, "OVERSEER_TASK": task}),
        name: &format!("{}-validate", t.name),
        kind,
        args,
        text: &prompt,
    };
    start_agent(c, &mut Store::open(db)?, t.id, &start)
}

/// Remove the worktree of every shipped task whose branch was merged on origin.
/// Git-only: a branch deleted on origin or contained in its default branch counts. Returns log lines.
pub fn poll_merges(repo: &Path, db: &Path) -> Result<Vec<String>> {
    let mut store = Store::open(db)?;
    let shipped: Vec<Task> = (store.tasks()?.into_iter())
        .filter(|t| t.status == "shipped")
        .collect();
    let mut log = Vec::new();
    if shipped.is_empty() {
        return Ok(log);
    }
    git::fetch_prune(repo)?;
    let default = git::origin_default(repo)?;
    for t in shipped
        .iter()
        .filter(|t| git::merged(repo, &t.branch, &default))
    {
        match git::worktree_remove(repo, &t.worktree, &t.branch) {
            Ok(()) => {
                let msg = format!("{} merged into {default}", t.branch);
                store.report(t.id, "merged", &msg)?;
                log.push(format!("{}: merged, worktree removed", t.name));
            }
            Err(e) => {
                if store.wake_once(t.id, "unlanded", &format!("{e:#}"))? {
                    log.push(format!("{}: worktree kept: {e:#}", t.name));
                }
            }
        }
    }
    Ok(log)
}
