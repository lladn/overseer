//! Watcher: turns herdr state into wakes and pushes one prompt to an idle manager.

use crate::ctl::{READY_TIMEOUT, Start, launch_task, start_agent};
use crate::dispatch::{self, Profile, Target};
use crate::herdr::{Agent, Client, Events};
use crate::store::{QUIET_KEY, Store, Task};
use crate::{config, git, harness};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VALIDATOR: &str = include_str!("prompts/validator.md");
/// Statuses nothing more is expected from; no stale/blocked/gone wakes.
const TERMINAL: &[&str] = &["done", "failed", "gone", "shipped", "merged"];
/// A validator pane may exist a moment before its agent does.
const VALIDATOR_GRACE_S: i64 = 30;
/// A launch gets the ready timeout plus this long to set the pane and report; then it is stuck.
const STARTING_GRACE_S: i64 = READY_TIMEOUT.as_secs() as i64 + 30;
const UNREACHABLE: &str = "herdr unreachable";
const FALLBACK_TICK: Duration = Duration::from_secs(30);

pub struct TickCfg {
    pub exe: String,
    pub repo: PathBuf,
    pub db: PathBuf,
    pub stale_after_s: u64,
    pub max_workers: u32,
    pub max_relays: u32,
    pub close_done_panes: bool,
    /// Launch (herdr kind and args) for the validator agent.
    pub validator_kind: String,
    pub validator_args: Vec<String>,
}

impl TickCfg {
    /// Tick settings for `cfg`; the validator runs on `profile` (dispatch.json), else the manager's.
    pub fn new(
        cfg: &config::Config,
        repo: &Path,
        db: &Path,
        profile: Option<Profile>,
    ) -> Result<Self> {
        let m = &cfg.manager;
        let validator = harness::launch(&profile.unwrap_or_else(|| Profile {
            harness: m.harness.clone(),
            model: Some(m.model.clone()),
            effort: Some(m.effort.clone()),
            provider: None,
            auth: None,
            api_key_helper: None,
        }))?;
        Ok(Self {
            exe: std::env::current_exe()?.to_string_lossy().into_owned(),
            repo: repo.to_path_buf(),
            db: db.to_path_buf(),
            stale_after_s: cfg.limits.task_timeout_s,
            max_workers: cfg.limits.max_workers,
            max_relays: cfg.limits.max_relays,
            close_done_panes: cfg.cleanup.close_done_panes,
            validator_kind: validator.kind.into(),
            validator_args: validator.args,
        })
    }
}

/// One pass: reconcile tasks against herdr, then nudge the manager. Returns log lines.
pub fn tick(c: &Client, store: &mut Store, cfg: &TickCfg, now: i64) -> Result<Vec<String>> {
    let exe = &cfg.exe;
    let mut log = Vec::new();
    match c.agents() {
        Err(e) => log.push(format!("{UNREACHABLE}: {e:#}")),
        Ok(agents) => {
            for t in store.tasks()? {
                let starting = t.status == "starting";
                // spawn sets the pane before agent.start, so a fresh launch may have no agent yet
                if starting && now - t.updated_at < STARTING_GRACE_S {
                    continue;
                }
                let Some(pane) = &t.pane_id else {
                    if starting {
                        store.report(t.id, "gone", &gone_msg(&t, "launch never finished"))?;
                        log.push(format!("{}: gone", t.name));
                    }
                    continue;
                };
                if t.status == "validating" && now - t.updated_at < VALIDATOR_GRACE_S {
                    continue;
                }
                let Some(a) = agents.iter().find(|a| &a.pane_id == pane) else {
                    if !TERMINAL.contains(&t.status.as_str()) {
                        store.report(t.id, "gone", &gone_msg(&t, "herdr pane has no agent"))?;
                        log.push(format!("{}: gone", t.name));
                    }
                    store.clear_pane(t.id)?;
                    continue;
                };
                // a finished turn reads "done" until the pane is viewed, else "idle"
                if t.status == "handoff" && matches!(a.agent_status.as_str(), "idle" | "done") {
                    log.push(relay(c, store, cfg, &t, pane)?);
                    continue;
                }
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
                        && store.wake_once(t.id, "unlanded", &format!("{e:#}"))?
                    {
                        log.push(format!("{}: worktree kept: {e:#}", t.name));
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
            // slots freed above count: launch the oldest queued tasks into them
            for id in store.claim_queued(cfg.max_workers)? {
                log.push(format!("t_{id}: leaving the queue"));
                start_queued(c, cfg, id);
            }
        }
    }
    // read every tick: attach-manager can change it
    if let Some(pane) = store.meta("manager_pane_id")? {
        let reasons = store.unpushed_reasons()?;
        let n = reasons.len();
        let urgent = reasons.iter().filter(|r| is_urgent(r)).count();
        let quiet = store.meta(QUIET_KEY)?.as_deref() == Some("on");
        if n > 0 && (!quiet || urgent > 0) {
            match c.call("agent.get", json!({"target": pane})) {
                Err(e) => log.push(format!("manager unreachable: {e:#}")),
                // a finished turn reads "done" until the pane is viewed, else "idle"
                Ok(r) if matches!(r["agent"]["agent_status"].as_str(), Some("idle" | "done")) => {
                    let count = if quiet {
                        format!(
                            "{n} new ({urgent} urgent, {} routine, quiet mode)",
                            n - urgent
                        )
                    } else {
                        format!("{n} new")
                    };
                    let text = format!(
                        "overseer wake: {count}. Run `{exe} ctl wakes`, handle each, then `{exe} ctl ack <seq>...`."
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

/// Wake reasons that interrupt the manager in quiet mode; everything else waits for a batch.
fn is_urgent(reason: &str) -> bool {
    matches!(
        reason,
        "needs-decision" | "blocked" | "herdr-blocked" | "failed" | "gone" | "stale"
    )
}

/// The gone wake says what is left on disk, so the manager can act on it.
fn gone_msg(t: &Task, why: &str) -> String {
    format!(
        "{why}; worktree {} and branch {} are kept",
        t.worktree, t.branch
    )
}

/// Log "herdr unreachable" on the first failed tick only, and "herdr back" when it answers again.
fn herdr_edge(down: &mut bool, lines: &mut Vec<String>) {
    let now_down = lines.iter().any(|l| l.starts_with(UNREACHABLE));
    if *down && now_down {
        lines.retain(|l| !l.starts_with(UNREACHABLE));
    } else if *down {
        lines.push("herdr back".into());
    }
    *down = now_down;
}

/// A worker over its context limit reported `handoff`: close its pane and start a fresh agent
/// on the same task, worktree and branch, with the handoff appended to the original brief.
/// Past `max_relays` (or with no readable handoff) the task goes to needs-decision and its pane
/// stays open for the user.
fn relay(c: &Client, store: &mut Store, cfg: &TickCfg, t: &Task, pane: &str) -> Result<String> {
    let paths: Vec<String> = (store.reports(t.id)?.into_iter())
        .filter(|(v, _)| v == "handoff")
        .map(|(_, m)| m)
        .collect();
    let (n, path) = (paths.len(), paths.last().context("no handoff report")?);
    let kept = format!(
        "worktree {} and branch {} are kept, pane left open",
        t.worktree, t.branch
    );
    let max = cfg.max_relays;
    let stop = |store: &mut Store, why: String| -> Result<String> {
        store.report(t.id, "needs-decision", &format!("{why}; {kept}"))?;
        Ok(format!("{}: relay stopped: {why}", t.name))
    };
    if n as u32 > max {
        return stop(
            store,
            format!("context relay cap {max} reached, latest handoff {path}"),
        );
    }
    let handoff = match std::fs::read_to_string(path) {
        Ok(h) => h,
        Err(e) => return stop(store, format!("handoff file {path} unreadable: {e}")),
    };
    let briefs = cfg
        .db
        .parent()
        .context("db has no parent dir")?
        .join("briefs");
    let original = std::fs::read_to_string(briefs.join(format!("t_{}.md", t.id)))?;
    let brief = briefs.join(format!("t_{}.relay.md", t.id));
    std::fs::write(
        &brief,
        format!(
            "{original}\n\n## Handoff from the previous agent (relay {n}/{max})\n\nYou continue this task in the same worktree and branch. Do not start over.\n\n{handoff}"
        ),
    )?;
    store.set_brief(t.id, &brief)?;
    c.call("pane.close", json!({"pane_id": pane}))?;
    store.clear_pane(t.id)?;
    let msg =
        format!("relay {n}/{max}: context limit reached, a fresh agent continues from the handoff");
    store.report(t.id, "starting", &msg)?;
    store.wake_once(t.id, "relayed", &msg)?;
    start_queued(c, cfg, t.id);
    Ok(format!("{}: {msg}", t.name))
}

/// Launch a claimed or relayed task on a thread: the readiness wait must not block the tick.
/// `launch_task` reports `failed` itself, which wakes the manager.
fn start_queued(c: &Client, cfg: &TickCfg, id: i64) {
    let (c, db, repo) = (c.clone(), cfg.db.clone(), cfg.repo.clone());
    std::thread::spawn(move || {
        let _ = launch_task(&c, &db, &repo, id);
    });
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

enum Msg {
    Herdr,
    /// The stream with this id ended or failed.
    StreamEnded(u64),
    /// Log lines from a finished merge poll.
    Merges(Vec<String>),
}

/// The live herdr subscription: the pane set it covers and a handle to shut it down.
struct Sub {
    id: u64,
    panes: Vec<String>,
    closer: UnixStream,
}

/// Polls a file's mtime. A missing file reads as `None`.
struct Watch {
    path: PathBuf,
    seen: Option<SystemTime>,
}

impl Watch {
    fn new(path: PathBuf) -> Self {
        let seen = mtime(&path);
        Self { path, seen }
    }

    fn changed(&mut self) -> bool {
        let now = mtime(&self.path);
        std::mem::replace(&mut self.seen, now) != now
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// One timestamped log line on stdout per entry.
fn say(store: &Store, lines: impl IntoIterator<Item = String>) {
    for l in lines {
        println!("{} {l}", store.clock().unwrap_or_default());
    }
}

/// Log lines for a dispatch.json (re)load.
fn dispatch_report(path: &Path) -> Vec<String> {
    let (d, warnings) = match dispatch::load(path) {
        Ok(x) => x,
        Err(e) => return vec![format!("dispatch error: {e:#}")],
    };
    let mut lines = vec![format!("dispatch reloaded: {} rules", d.rules.len())];
    lines.extend(warnings.into_iter().map(|w| format!("warn: {w}")));
    let targets = (0..d.rules.len())
        .map(Target::Rule)
        .chain([Target::Default]);
    for t in targets {
        if let Err(e) = d.resolve(t, harness::installed) {
            lines.push(format!("{e:#}"));
        }
    }
    lines
}

/// Tick settings with the validator profile read from the dispatch file at `path`.
fn tick_cfg(cfg: &config::Config, repo: &Path, db: &Path, path: &Path) -> Result<TickCfg> {
    let profile = dispatch::load(path)
        .ok()
        .and_then(|(d, _)| d.validator?.into_iter().next());
    TickCfg::new(cfg, repo, db, profile)
}

/// The dispatch file to watch: the one `find` picks, else the global location.
fn dispatch_path(cfg: &config::Config) -> PathBuf {
    let p = dispatch::find(cfg)
        .ok()
        .or_else(|| Some(config::path()?.with_file_name("dispatch.json")))
        .unwrap_or_else(|| "dispatch.json".into());
    std::path::absolute(&p).unwrap_or(p)
}

/// True once the manager's agent, after being seen alive, is no longer in herdr.
/// A new manager pane (attach-manager) starts unseen, so a fresh launch gets time to appear.
fn manager_gone(seen: &mut Option<String>, manager: Option<&str>, agents: &[Agent]) -> bool {
    let Some(m) = manager else { return false };
    if agents.iter().any(|a| a.pane_id == m) {
        *seen = Some(m.to_string());
        return false;
    }
    seen.as_deref() == Some(m)
}

fn watch_events(events: Events, id: u64, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        for e in events {
            if e.is_err() || tx.send(Msg::Herdr).is_err() {
                break;
            }
        }
        let _ = tx.send(Msg::StreamEnded(id));
    });
}

/// The headless watcher loop: ticks on herdr events and db changes, polls merges,
/// reloads config and dispatch, and logs one line per event. Runs until a fatal error.
pub fn run(c: &Client, db: &Path, repo: &Path, cfg: &config::Config) -> Result<()> {
    let mut store = Store::open(db)?;
    store.reset_unacked_pushes()?;
    let mut tc = tick_cfg(cfg, repo, db, &dispatch_path(cfg))?;
    let mut merge_poll = Duration::from_secs(cfg.cleanup.merge_poll_s);
    let mut config_watch = Watch::new(config::path().unwrap_or_default());
    let mut dispatch_watch = Watch::new(dispatch_path(cfg));
    let mut live_cfg = None::<config::Config>;
    let (tx, rx) = mpsc::channel();
    let mut sub: Option<Sub> = None;
    let mut next_id = 0;
    let mut dirty = true;
    let mut last_tick = Instant::now();
    let mut last_poll = None::<Instant>;
    let polling = AtomicBool::new(false);
    let mut herdr_down = false;
    let mut version = store.data_version()?;
    say(&store, [format!("watcher started for {}", repo.display())]);
    let mut manager_seen = None::<String>;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Msg::Herdr) => dirty = true,
            Ok(Msg::Merges(lines)) => {
                polling.store(false, Ordering::Relaxed);
                say(&store, lines);
            }
            Ok(Msg::StreamEnded(id)) => {
                if sub.as_ref().is_some_and(|s| s.id == id) {
                    sub = None;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("event threads ended"),
        }
        if config_watch.changed() {
            match config::load()
                .and_then(|new| Ok((tick_cfg(&new, repo, db, &dispatch_path(&new))?, new)))
            {
                Ok((new_tc, new)) => {
                    tc = new_tc;
                    merge_poll = Duration::from_secs(new.cleanup.merge_poll_s);
                    say(&store, ["config reloaded".to_string()]);
                    live_cfg = Some(new);
                }
                Err(e) => say(&store, [format!("config error: {e:#}")]),
            }
        }
        // dispatch.path may have moved, a missing file may now exist elsewhere,
        // or a new ./dispatch.json may now shadow the global one
        let p = dispatch_path(live_cfg.as_ref().unwrap_or(cfg));
        let moved = p != dispatch_watch.path;
        if moved {
            dispatch_watch = Watch::new(p);
        }
        if dispatch_watch.changed() || moved {
            say(&store, dispatch_report(&dispatch_watch.path));
            let cur = live_cfg.as_ref().unwrap_or(cfg);
            match tick_cfg(cur, repo, db, &dispatch_watch.path) {
                Ok(new_tc) => tc = new_tc,
                Err(e) => say(&store, [format!("validator profile error: {e:#}")]),
            }
        }
        if last_poll.is_none_or(|t| t.elapsed() >= merge_poll)
            && !polling.swap(true, Ordering::Relaxed)
        {
            last_poll = Some(Instant::now());
            let tx = tx.clone();
            let (repo, db) = (tc.repo.clone(), tc.db.clone());
            std::thread::spawn(move || {
                let lines = poll_merges(&repo, &db)
                    .unwrap_or_else(|e| vec![format!("merge poll failed: {e:#}")]);
                // the loop clears `polling` on receipt; if it is gone nothing matters
                let _ = tx.send(Msg::Merges(lines));
            });
        }
        let v = store.data_version()?;
        dirty |= v != version;
        version = v;
        if dirty || last_tick.elapsed() >= FALLBACK_TICK {
            dirty = false;
            last_tick = Instant::now();
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
            match tick(c, &mut store, &tc, now) {
                Ok(mut lines) => {
                    herdr_edge(&mut herdr_down, &mut lines);
                    say(&store, lines);
                }
                Err(e) => say(&store, [format!("tick failed: {e:#}")]),
            }
            if let Ok(agents) = c.agents() {
                let manager = store.meta("manager_pane_id")?;
                if manager_gone(&mut manager_seen, manager.as_deref(), &agents) {
                    say(&store, ["manager gone, watcher exiting".to_string()]);
                    return Ok(());
                }
            }
            let mut panes: Vec<String> = (store.meta("manager_pane_id")?.into_iter())
                .chain(store.tasks()?.into_iter().filter_map(|t| t.pane_id))
                .collect();
            panes.sort();
            panes.dedup();
            if sub.as_ref().is_none_or(|s| s.panes != panes) {
                let mut subs = vec![
                    json!({"type": "pane.closed"}),
                    json!({"type": "tab.closed"}),
                    json!({"type": "pane.agent_detected"}),
                ];
                subs.extend(
                    panes
                        .iter()
                        .map(|p| json!({"type": "pane.agent_status_changed", "pane_id": p})),
                );
                match c.subscribe(subs).and_then(|ev| Ok((ev.closer()?, ev))) {
                    Ok((closer, ev)) => {
                        if let Some(old) = sub.take() {
                            let _ = old.closer.shutdown(Shutdown::Both);
                        }
                        next_id += 1;
                        watch_events(ev, next_id, tx.clone());
                        sub = Some(Sub {
                            id: next_id,
                            panes,
                            closer,
                        });
                    }
                    Err(e) => say(&store, [format!("subscribe failed: {e:#}")]),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn urgent_reasons() {
        for r in [
            "needs-decision",
            "blocked",
            "herdr-blocked",
            "failed",
            "gone",
            "stale",
        ] {
            assert!(is_urgent(r), "{r}");
        }
        for r in ["done", "shipped", "merged", "relay", ""] {
            assert!(!is_urgent(r), "{r}");
        }
    }

    #[test]
    fn manager_gone_only_after_seen() {
        let agent = |p: &str| Agent {
            pane_id: p.into(),
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            agent: Some("claude".into()),
            agent_status: "idle".into(),
            cwd: None,
        };
        let mut seen = None;
        assert!(!manager_gone(&mut seen, Some("p1"), &[]), "not seen yet");
        assert!(!manager_gone(&mut seen, None, &[]));
        assert!(!manager_gone(&mut seen, Some("p1"), &[agent("p1")]));
        assert!(manager_gone(&mut seen, Some("p1"), &[agent("p2")]));
        assert!(
            !manager_gone(&mut seen, Some("p2"), &[]),
            "new manager unseen"
        );
    }

    #[test]
    fn watch_sees_create_and_modify() {
        let p = std::env::temp_dir().join(format!("overseer-watch-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let mut w = Watch::new(p.clone());
        assert!(!w.changed());
        let f = File::create(&p).unwrap();
        assert!(w.changed());
        assert!(!w.changed());
        f.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(w.changed());
        assert!(!w.changed());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn herdr_down_logs_once_then_back() {
        let down = || vec![format!("{UNREACHABLE}: x")];
        let (mut is_down, mut l) = (false, down());
        herdr_edge(&mut is_down, &mut l);
        assert_eq!(l.len(), 1);
        l = down();
        herdr_edge(&mut is_down, &mut l);
        assert!(l.is_empty());
        herdr_edge(&mut is_down, &mut l);
        assert_eq!(l, ["herdr back"]);
        l.clear();
        herdr_edge(&mut is_down, &mut l);
        assert!(l.is_empty());
    }

    #[test]
    fn reload_rederives_validator_launch() {
        let mut cfg = config::Config::default();
        let new = |cfg: &config::Config, p| TickCfg::new(cfg, Path::new("/r"), Path::new("/d"), p);
        let old = new(&cfg, None).unwrap();
        cfg.manager.model = "other-model".into();
        cfg.limits.task_timeout_s = 7;
        let dispatch = Profile {
            harness: "claude".into(),
            model: Some("dispatch-model".into()),
            effort: Some("medium".into()),
            provider: None,
            auth: None,
            api_key_helper: None,
        };
        let from_dispatch = new(&cfg, Some(dispatch)).unwrap();
        let new = new(&cfg, None).unwrap();
        assert!(old.validator_args.contains(&"claude-opus-5-5".to_string()));
        assert!(new.validator_args.contains(&"other-model".to_string()));
        assert_eq!(new.stale_after_s, 7);
        assert!(
            from_dispatch
                .validator_args
                .contains(&"dispatch-model".to_string())
        );
    }
}
