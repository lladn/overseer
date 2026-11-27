//! Open config.toml and dispatch.json in the user's editor, and notice when they change.

use crate::herdr::Client;
use anyhow::{Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Polls a file's mtime. A missing file reads as `None`.
pub struct Watch {
    pub path: PathBuf,
    seen: Option<SystemTime>,
}

impl Watch {
    pub fn new(path: PathBuf) -> Self {
        let seen = mtime(&path);
        Self { path, seen }
    }

    pub fn changed(&mut self) -> bool {
        let now = mtime(&self.path);
        std::mem::replace(&mut self.seen, now) != now
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// The line typed into the new pane's shell, which expands the editor variables.
fn command(path: &Path) -> String {
    let q = path.to_string_lossy().replace('\'', r"'\''");
    format!("exec ${{VISUAL:-${{EDITOR:-vi}}}} '{q}'\n")
}

/// Split below `own_pane` and run the editor there. Blocks ~2s: call it off the UI thread.
pub fn open(c: &Client, own_pane: &str, repo: &Path, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let r = c.call(
        "pane.split",
        json!({"target_pane_id": own_pane, "direction": "down", "cwd": repo, "focus": true}),
    )?;
    let pane = r["pane"]["pane_id"].as_str();
    let pane = pane.context("herdr reply has no pane_id")?;
    // a fresh pane's shell may not read input for a moment
    std::thread::sleep(Duration::from_secs(2));
    c.call(
        "pane.send_text",
        json!({"pane_id": pane, "text": command(path)}),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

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
    fn command_quotes_path() {
        let c = command(Path::new("/a b/it's.toml"));
        assert_eq!(c, "exec ${VISUAL:-${EDITOR:-vi}} '/a b/it'\\''s.toml'\n");
    }
}
