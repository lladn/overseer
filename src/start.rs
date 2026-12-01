//! Entry points: `overseer` (start the manager and watcher) and `ctl attach-manager`.

use crate::dispatch::{self, Dispatch, Profile};
use crate::herdr::Client;
use crate::store::Store;
use crate::{config, git, harness, store, watcher};
use anyhow::{Context, Result, bail};
use std::fs::{File, TryLockError};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MANAGER: &str = include_str!("prompts/manager.md");

pub fn manager_prompt(exe: &str, state: &Path, d: &Dispatch) -> String {
    let mut rules: Vec<String> = (d.rules.iter().enumerate())
        .map(|(i, r)| match &r.why {
            Some(why) => format!("- rule {i}: {} (why: {why})", r.when),
            None => format!("- rule {i}: {}", r.when),
        })
        .collect();
    rules.push("- default: anything no rule covers".into());
    MANAGER
        .replace("{overseer}", exe)
        .replace("{drafts}", &state.join("drafts").to_string_lossy())
        .replace("{rules}", &rules.join("\n"))
}

/// Repo root, state dir and db path for the current directory; creates `drafts`.
fn project() -> Result<(PathBuf, PathBuf, PathBuf)> {
    let repo = git::root(&std::env::current_dir()?)?;
    let state = store::state_dir(&repo)?;
    std::fs::create_dir_all(state.join("drafts"))?;
    let db = state.join("state.db");
    Ok((repo, state, db))
}

fn lock_file(state: &Path) -> Result<File> {
    let path = state.join("lock");
    File::options()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// True if this call took the lock, false if someone else holds it.
fn try_lock(f: &File) -> Result<bool> {
    match f.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Require HERDR_ENV=1 and the given vars; returns their values in order.
fn herdr_env(vars: &[&str]) -> Result<Vec<String>> {
    let vals = vars.iter().map(|k| std::env::var(k).ok());
    match vals.collect::<Option<Vec<_>>>() {
        Some(v) if std::env::var("HERDR_ENV").is_ok_and(|e| e == "1") => Ok(v),
        _ => bail!(
            "run this inside a herdr pane (HERDR_ENV, HERDR_PANE_ID or HERDR_WORKSPACE_ID is missing)"
        ),
    }
}

fn exe() -> Result<String> {
    Ok(std::env::current_exe()?.to_string_lossy().into_owned())
}

fn load_dispatch(cfg: &config::Config) -> Result<Dispatch> {
    let (d, warnings) = dispatch::load(&dispatch::find(cfg)?)?;
    for w in &warnings {
        eprintln!("warn: {w}");
    }
    Ok(d)
}

/// True if no watcher holds the project lock.
fn watcher_free(state: &Path) -> Result<bool> {
    try_lock(&lock_file(state)?)
}

/// Run the watcher as a detached background process logging to `watcher.log`.
/// It takes the project lock itself and exits once the manager agent is gone.
fn start_watcher(repo: &Path, state: &Path, db: &Path) -> Result<()> {
    let log = File::options()
        .create(true)
        .append(true)
        .open(state.join("watcher.log"))?;
    // its own process group keeps it out of the pane's job control and hangups
    Command::new(exe()?)
        .arg("watch")
        .current_dir(repo)
        .env("OVERSEER_STATE", db)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("starting the watcher")?;
    Ok(())
}

/// No-arg `overseer`: run in a herdr pane. Starts the background watcher, then
/// this pane becomes the manager (the process execs the harness).
pub fn start() -> Result<()> {
    let mut env = herdr_env(&["HERDR_PANE_ID", "HERDR_WORKSPACE_ID"])?;
    let own = env.remove(0);
    let (repo, state, db) = project()?;
    if !watcher_free(&state)? {
        bail!(
            "overseer already runs for this project: switch to its manager pane, or close that pane to start over"
        );
    }
    let cfg = config::load()?;
    let d = load_dispatch(&cfg)?;
    let store = Store::open(&db)?;
    let c = Client::from_env()?;
    let known = match store.meta("manager_pane_id")? {
        Some(p) if c.agents()?.iter().any(|a| a.pane_id == p) => Some(p),
        _ => None,
    };
    let m = &cfg.manager;
    let mut l = harness::launch(&Profile {
        harness: m.harness.clone(),
        model: Some(m.model.clone()),
        effort: Some(m.effort.clone()),
        provider: None,
        auth: None,
        api_key_helper: None,
    })?;
    l.warnings.iter().for_each(|w| eprintln!("warn: {w}"));
    if let Some(p) = known {
        println!("manager in pane {p}");
        return start_watcher(&repo, &state, &db);
    }
    // the harness takes the prompt by file: herdr rejects multi-line args
    let prompt = state.join("manager.md");
    std::fs::write(&prompt, manager_prompt(&exe()?, &state, &d))?;
    l.args.push("--append-system-prompt-file".into());
    l.args.push(prompt.to_string_lossy().into_owned());
    store.set_meta("manager_pane_id", &own)?;
    drop(store);
    start_watcher(&repo, &state, &db)?;
    // only returns on failure
    Err(Command::new(l.kind)
        .args(&l.args)
        .env("OVERSEER_STATE", &db)
        .exec()
        .into())
}

/// Hidden `overseer watch`: the background watcher process. Holds the project lock.
pub fn watch() -> Result<()> {
    let (repo, state, db) = project()?;
    let lock = lock_file(&state)?;
    if !try_lock(&lock)? {
        bail!("a watcher already runs for this project");
    }
    let cfg = config::load()?;
    let c = Client::from_env()?;
    // `lock` stays held for the life of the process
    watcher::run(&c, &db, &repo, &cfg)
}

/// `ctl attach-manager`: make the calling session the manager and print its instructions.
pub fn attach_manager() -> Result<()> {
    let pane = herdr_env(&["HERDR_PANE_ID", "HERDR_WORKSPACE_ID"])?.remove(0);
    let (repo, state, db) = project()?;
    Store::open(&db)?.set_meta("manager_pane_id", &pane)?;
    if watcher_free(&state)? {
        start_watcher(&repo, &state, &db)?;
    }
    let d = load_dispatch(&config::load()?)?;
    println!("{}", manager_prompt(&exe()?, &state, &d));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_fills_placeholders() {
        let d = dispatch::parse(
            r#"{"rules":[{"when":"big refactor","use":{"harness":"claude"},"why":"hard"}],
                "default":{"harness":"claude"}}"#,
        )
        .unwrap()
        .0;
        let p = manager_prompt("/bin/overseer", Path::new("/st"), &d);
        assert!(p.contains("- rule 0: big refactor (why: hard)"));
        assert!(p.contains("- default: anything no rule covers"));
        assert!(p.contains("/bin/overseer ctl spawn") && p.contains("/st/drafts"));
        assert!(!p.contains('{'), "{p}");
    }
}
