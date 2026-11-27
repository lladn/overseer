//! Entry points: `overseer` (start the manager and watcher) and `ctl attach-manager`.

use crate::dispatch::{self, Dispatch, Profile};
use crate::herdr::Client;
use crate::store::Store;
use crate::{config, git, harness, store, watcher};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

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
        _ => bail!("start herdr first"),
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

fn pane_below(c: &Client, pane: &str, repo: &Path, db: &Path) -> Result<String> {
    let r = c.call(
        "pane.split",
        json!({"target_pane_id": pane, "direction": "down", "ratio": 0.7, "cwd": repo,
               "env": {"OVERSEER_STATE": db}}),
    )?;
    let id = r["pane"]["pane_id"].as_str();
    Ok(id.context("herdr reply has no pane_id")?.to_string())
}

/// No-arg `overseer`: run in a herdr pane; spawns the manager above and watches.
pub fn start() -> Result<()> {
    let own = herdr_env(&["HERDR_PANE_ID", "HERDR_WORKSPACE_ID"])?.remove(0);
    let (repo, state, db) = project()?;
    let lock = lock_file(&state)?;
    if !try_lock(&lock)? {
        bail!("overseer already runs for this project");
    }
    let cfg = config::load()?;
    let d = load_dispatch(&cfg)?;
    let store = Store::open(&db)?;
    let c = Client::from_env()?;
    let known = match store.meta("manager_pane_id")? {
        Some(p) if c.agents()?.iter().any(|a| a.pane_id == p) => Some(p),
        _ => None,
    };
    if let Some(p) = known {
        println!("manager in pane {p}");
    } else {
        let new = pane_below(&c, &own, &repo, &db)?;
        c.call(
            "pane.swap",
            json!({"source_pane_id": own, "target_pane_id": new}),
        )?;
        let m = &cfg.manager;
        let mut l = harness::launch(&Profile {
            harness: m.harness.clone(),
            model: Some(m.model.clone()),
            effort: Some(m.effort.clone()),
            provider: None,
        })?;
        l.warnings.iter().for_each(|w| eprintln!("warn: {w}"));
        // herdr rejects multi-line args, so the prompt goes by file
        let prompt = state.join("manager.md");
        std::fs::write(&prompt, manager_prompt(&exe()?, &state, &d))?;
        l.args.push("--append-system-prompt-file".into());
        l.args.push(prompt.to_string_lossy().into_owned());
        let started = c.call(
            "agent.start",
            json!({"pane_id": new, "name": "manager", "kind": l.kind, "args": l.args}),
        );
        if let Err(e) = started {
            let _ = c.call("pane.close", json!({"pane_id": new}));
            return Err(e);
        }
        store.set_meta("manager_pane_id", &new)?;
        println!("manager started in pane {new}");
    }
    drop(store);
    // `lock` stays alive until the watcher returns, which is the life of the process
    let r = watcher::run(&c, &db, cfg.limits.task_timeout_s);
    drop(lock);
    r
}

/// `ctl attach-manager`: make the calling session the manager and print its instructions.
pub fn attach_manager() -> Result<()> {
    let pane = herdr_env(&["HERDR_PANE_ID"])?.remove(0);
    let (repo, state, db) = project()?;
    Store::open(&db)?.set_meta("manager_pane_id", &pane)?;
    let lock = lock_file(&state)?;
    if try_lock(&lock)? {
        drop(lock);
        let c = Client::from_env()?;
        let new = pane_below(&c, &pane, &repo, &db)?;
        let text = format!("'{}'\n", exe()?);
        c.call("pane.send_text", json!({"pane_id": new, "text": text}))?;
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
