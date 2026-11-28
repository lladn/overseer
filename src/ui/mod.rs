//! The AGENTS pane: a ratatui view over tasks and herdr, ticking the watcher on events.

mod edit;
mod tree;

use crate::dispatch::{self, Profile, Target};
use crate::herdr::{Client, Events};
use crate::store::Store;
use crate::watcher::{self, TickCfg};
use crate::{config, harness};
use anyhow::{Result, bail};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::json;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tree::Row;

const TICKER_LINES: usize = 5;
const FALLBACK_TICK: Duration = Duration::from_secs(30);

enum Msg {
    Key(KeyEvent),
    Herdr,
    /// The stream with this id ended or failed.
    StreamEnded(u64),
    /// Log lines from a finished merge poll.
    Merges(Vec<String>),
    /// A ticker line from a background thread.
    Say(String),
}

/// The live herdr subscription: the pane set it covers and a handle to shut it down.
struct Sub {
    id: u64,
    panes: Vec<String>,
    closer: UnixStream,
}

pub fn run(c: &Client, db: &Path, repo: &Path, cfg: &config::Config) -> Result<()> {
    let mut store = Store::open(db)?;
    store.reset_unacked_pushes()?;
    let m = &cfg.manager;
    let validator = harness::launch(&Profile {
        harness: m.harness.clone(),
        model: Some(m.model.clone()),
        effort: Some(m.effort.clone()),
        provider: None,
    })?;
    let tc = TickCfg {
        exe: std::env::current_exe()?.to_string_lossy().into_owned(),
        repo: repo.to_path_buf(),
        db: db.to_path_buf(),
        stale_after_s: cfg.limits.task_timeout_s,
        close_done_panes: cfg.cleanup.close_done_panes,
        validator_kind: validator.kind.into(),
        validator_args: validator.args,
    };
    let mut term = ratatui::init();
    let r = event_loop(&mut term, c, &mut store, tc, cfg, repo);
    ratatui::restore();
    r
}

fn say(ticker: &mut Vec<String>, store: &Store, line: String) {
    ticker.push(format!("{} {line}", store.clock().unwrap_or_default()));
    if ticker.len() > TICKER_LINES {
        ticker.remove(0);
    }
}

/// Ticker lines for a dispatch.json (re)load.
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

/// The dispatch file to watch and edit: the one `find` picks, else the global
/// location so [d] can create it. Absolute, since the editor pane runs in the repo root.
fn dispatch_path(cfg: &config::Config) -> PathBuf {
    let p = dispatch::find(cfg)
        .ok()
        .or_else(|| Some(config::path()?.with_file_name("dispatch.json")))
        .unwrap_or_else(|| "dispatch.json".into());
    std::path::absolute(&p).unwrap_or(p)
}

fn watch(events: Events, id: u64, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        for e in events {
            if e.is_err() || tx.send(Msg::Herdr).is_err() {
                break;
            }
        }
        let _ = tx.send(Msg::StreamEnded(id));
    });
}

fn event_loop(
    term: &mut DefaultTerminal,
    c: &Client,
    store: &mut Store,
    mut tc: TickCfg,
    cfg: &config::Config,
    repo: &Path,
) -> Result<()> {
    let mut merge_poll = Duration::from_secs(cfg.cleanup.merge_poll_s);
    let own_pane = std::env::var("HERDR_PANE_ID").unwrap_or_default();
    let mut config_watch = edit::Watch::new(config::path().unwrap_or_default());
    let mut dispatch_watch = edit::Watch::new(dispatch_path(cfg));
    let mut live_cfg = None::<config::Config>;
    let (tx, rx) = mpsc::channel();
    let keys = tx.clone();
    std::thread::spawn(move || {
        while let Ok(e) = event::read() {
            if let Event::Key(k) = e
                && k.kind == KeyEventKind::Press
                && keys.send(Msg::Key(k)).is_err()
            {
                break;
            }
        }
    });
    let mut ticker = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    let (mut manager, mut manager_status) = (None::<String>, "?".to_string());
    let mut sub: Option<Sub> = None;
    let mut next_id = 0;
    let mut sel = 0;
    let mut frame = 0;
    let mut dirty = true;
    let mut last_tick = Instant::now();
    let mut last_poll = None::<Instant>;
    let polling = AtomicBool::new(false);
    let mut version = store.data_version()?;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Msg::Key(k)) => match k.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                KeyCode::Char('j') | KeyCode::Down => sel = (sel + 1).min(rows.len()),
                KeyCode::Char('k') | KeyCode::Up => sel = sel.saturating_sub(1),
                KeyCode::Enter => {
                    let pane = match sel {
                        0 => manager.clone(),
                        n => rows[n - 1].pane.clone(),
                    };
                    if let Some(p) = pane
                        && let Err(e) = c.call("agent.focus", json!({"target": p}))
                    {
                        say(&mut ticker, store, format!("focus failed: {e:#}"));
                    }
                }
                KeyCode::Char('a') => {
                    let blocked = rows.iter().enumerate().find_map(|(i, r)| {
                        let p = r.pane.as_ref()?;
                        matches!(r.status.as_str(), "blocked" | "needs-decision")
                            .then_some((i, &r.name, p))
                    });
                    match blocked {
                        None => say(&mut ticker, store, "no blocked worker".into()),
                        Some((i, name, p)) => {
                            sel = i + 1;
                            if let Err(e) = c.call("agent.focus", json!({"target": p})) {
                                say(&mut ticker, store, format!("{name}: focus failed: {e:#}"));
                            }
                        }
                    }
                }
                KeyCode::Char(k @ ('s' | 'd')) => {
                    let path = match k {
                        's' => config_watch.path.clone(),
                        _ => dispatch_watch.path.clone(),
                    };
                    let (c, tx, own, repo) =
                        (c.clone(), tx.clone(), own_pane.clone(), repo.to_path_buf());
                    std::thread::spawn(move || {
                        if let Err(e) = edit::open(&c, &own, &repo, &path) {
                            let _ = tx.send(Msg::Say(format!("editor failed: {e:#}")));
                        }
                    });
                }
                _ => {}
            },
            Ok(Msg::Say(l)) => say(&mut ticker, store, l),
            Ok(Msg::Herdr) => dirty = true,
            Ok(Msg::Merges(lines)) => {
                polling.store(false, Ordering::Relaxed);
                lines.into_iter().for_each(|l| say(&mut ticker, store, l));
            }
            Ok(Msg::StreamEnded(id)) => {
                if sub.as_ref().is_some_and(|s| s.id == id) {
                    sub = None;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("event threads ended"),
        }
        let mut reloaded = false;
        if config_watch.changed() {
            match config::load() {
                Ok(new) => {
                    tc.stale_after_s = new.limits.task_timeout_s;
                    tc.close_done_panes = new.cleanup.close_done_panes;
                    merge_poll = Duration::from_secs(new.cleanup.merge_poll_s);
                    say(&mut ticker, store, "config reloaded".into());
                    live_cfg = Some(new);
                    reloaded = true;
                }
                Err(e) => say(&mut ticker, store, format!("config error: {e:#}")),
            }
        }
        // dispatch.path may have moved, or a missing file may now exist elsewhere
        if reloaded || !dispatch_watch.path.is_file() {
            let p = dispatch_path(live_cfg.as_ref().unwrap_or(cfg));
            if p != dispatch_watch.path {
                dispatch_watch = edit::Watch::new(p);
                dispatch_report(&dispatch_watch.path)
                    .into_iter()
                    .for_each(|l| say(&mut ticker, store, l));
            }
        }
        if dispatch_watch.changed() {
            dispatch_report(&dispatch_watch.path)
                .into_iter()
                .for_each(|l| say(&mut ticker, store, l));
        }
        if last_poll.is_none_or(|t| t.elapsed() >= merge_poll)
            && !polling.swap(true, Ordering::Relaxed)
        {
            last_poll = Some(Instant::now());
            let tx = tx.clone();
            let (repo, db) = (tc.repo.clone(), tc.db.clone());
            std::thread::spawn(move || {
                let lines = watcher::poll_merges(&repo, &db)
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
            match watcher::tick(c, store, &tc, now) {
                Ok(lines) => lines.into_iter().for_each(|l| say(&mut ticker, store, l)),
                Err(e) => say(&mut ticker, store, format!("tick failed: {e:#}")),
            }
            let agents = c.agents().unwrap_or_default();
            manager = store.meta("manager_pane_id")?;
            manager_status = (agents.iter())
                .find(|a| Some(&a.pane_id) == manager.as_ref())
                .map_or("?".into(), |a| a.agent_status.clone());
            rows.clear();
            for t in store.tasks()? {
                if t.pane_id.is_some() || t.status == "starting" {
                    let note = store.reports(t.id)?.pop().map(|r| r.1).unwrap_or_default();
                    rows.push(Row::new(&t, &agents, note, now));
                }
            }
            sel = sel.min(rows.len());
            let mut panes: Vec<String> = (manager.iter())
                .chain(rows.iter().filter_map(|r| r.pane.as_ref()))
                .cloned()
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
                        watch(ev, next_id, tx.clone());
                        sub = Some(Sub {
                            id: next_id,
                            panes,
                            closer,
                        });
                    }
                    Err(e) => say(&mut ticker, store, format!("subscribe failed: {e:#}")),
                }
            }
        }
        frame += 1;
        term.draw(|f| tree::render(f, f.area(), &manager_status, &rows, &ticker, sel, frame))?;
    }
}
