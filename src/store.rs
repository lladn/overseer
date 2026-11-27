//! SQLite state: tasks and their reports. Timestamps are unix seconds.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub struct Store {
    db: Connection,
}

pub struct NewTask<'a> {
    pub name: &'a str,
    pub shape: &'a str,
    pub rule: &'a str,
    pub profile_json: &'a str,
    pub branch: &'a str,
    pub worktree: &'a str,
}

#[derive(Debug, Serialize)]
pub struct Task {
    pub id: i64,
    pub name: String,
    pub shape: String,
    pub rule: String,
    pub profile_json: String,
    pub status: String,
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    pub branch: String,
    pub worktree: String,
    pub brief_path: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, shape TEXT NOT NULL,
  rule TEXT NOT NULL, profile_json TEXT NOT NULL, status TEXT NOT NULL, workspace_id TEXT,
  pane_id TEXT, branch TEXT NOT NULL, worktree TEXT NOT NULL, brief_path TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS reports (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  verb TEXT NOT NULL, msg TEXT NOT NULL, at INTEGER NOT NULL);";

const NOW: &str = "CAST(strftime('%s','now') AS INTEGER)";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db })
    }

    pub fn insert_task(&self, t: &NewTask) -> Result<i64> {
        self.db.execute(
            &format!(
                "INSERT INTO tasks (name, shape, rule, profile_json, status, branch, worktree, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'starting', ?5, ?6, {NOW}, {NOW})"
            ),
            params![t.name, t.shape, t.rule, t.profile_json, t.branch, t.worktree],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn set_pane(&self, id: i64, workspace_id: &str, pane_id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE tasks SET workspace_id = ?2, pane_id = ?3 WHERE id = ?1",
            params![id, workspace_id, pane_id],
        )?;
        Ok(())
    }

    pub fn set_brief(&self, id: i64, path: &Path) -> Result<()> {
        self.db.execute(
            "UPDATE tasks SET brief_path = ?2 WHERE id = ?1",
            params![id, path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Record a report and move the task to that status, atomically.
    pub fn report(&mut self, id: i64, verb: &str, msg: &str) -> Result<()> {
        let tx = self.db.transaction()?;
        let n = tx.execute(
            &format!("UPDATE tasks SET status = ?2, updated_at = {NOW} WHERE id = ?1"),
            params![id, verb],
        )?;
        if n == 0 {
            bail!("no such task t_{id}");
        }
        tx.execute(
            &format!("INSERT INTO reports (task_id, verb, msg, at) VALUES (?1, ?2, ?3, {NOW})"),
            params![id, verb, msg],
        )?;
        Ok(tx.commit()?)
    }

    pub fn tasks(&self) -> Result<Vec<Task>> {
        let mut st = self.db.prepare(
            "SELECT id, name, shape, rule, profile_json, status, workspace_id, pane_id, branch,
                    worktree, brief_path, created_at, updated_at FROM tasks ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Task {
                id: r.get(0)?,
                name: r.get(1)?,
                shape: r.get(2)?,
                rule: r.get(3)?,
                profile_json: r.get(4)?,
                status: r.get(5)?,
                workspace_id: r.get(6)?,
                pane_id: r.get(7)?,
                branch: r.get(8)?,
                worktree: r.get(9)?,
                brief_path: r.get(10)?,
                created_at: r.get(11)?,
                updated_at: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Tasks not yet done or failed.
    pub fn active_count(&self) -> Result<u32> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status NOT IN ('done', 'failed')",
            [],
            |r| r.get(0),
        )?)
    }

    /// Reports for one task as (verb, msg), oldest first.
    pub fn reports(&self, id: i64) -> Result<Vec<(String, String)>> {
        let mut st = self
            .db
            .prepare("SELECT verb, msg FROM reports WHERE task_id = ?1 ORDER BY id")?;
        let rows = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// `t_3` or `3`.
pub fn parse_task_id(s: &str) -> Result<i64> {
    s.strip_prefix("t_")
        .unwrap_or(s)
        .parse()
        .with_context(|| format!("bad task id {s:?}"))
}

/// `$XDG_STATE_HOME` or `~/.local/state`, then `overseer/<repo dir name>`.
pub fn state_dir(repo_root: &Path) -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(p) => PathBuf::from(p),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local/state")
        }
    };
    let name = repo_root.file_name().context("repo root has no name")?;
    Ok(base.join("overseer").join(name))
}
