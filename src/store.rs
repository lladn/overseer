//! SQLite state: tasks and their reports. Timestamps are unix seconds.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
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
    pub validation: Option<&'a str>,
}

/// `meta` key holding "on" while quiet mode is on.
pub const QUIET_KEY: &str = "quiet";

#[derive(Debug, Serialize)]
pub struct Wake {
    pub seq: i64,
    pub task_id: i64,
    pub task: String,
    pub reason: String,
    pub msg: String,
    pub created_at: i64,
    pub pushed_at: Option<i64>,
    pub acked_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub id: i64,
    pub task_id: Option<i64>,
    pub task: Option<String>,
    pub question: String,
    pub created_at: i64,
    pub answer: Option<String>,
    pub answered_at: Option<i64>,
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
    /// NULL = off, `pending` or `started`.
    pub validation: Option<String>,
    /// `{kind, args, workspace}` for starting the agent later; see `ctl::launch_task`.
    #[serde(skip)]
    pub launch_json: Option<String>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, shape TEXT NOT NULL,
  rule TEXT NOT NULL, profile_json TEXT NOT NULL, status TEXT NOT NULL, workspace_id TEXT,
  pane_id TEXT, branch TEXT NOT NULL, worktree TEXT NOT NULL, brief_path TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, validation TEXT);
CREATE TABLE IF NOT EXISTS reports (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  verb TEXT NOT NULL, msg TEXT NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS wakes (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  reason TEXT NOT NULL, msg TEXT NOT NULL, created_at INTEGER NOT NULL, pushed_at INTEGER,
  acked_at INTEGER);
CREATE TABLE IF NOT EXISTS decisions (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER REFERENCES tasks(id), reason TEXT,
  question TEXT NOT NULL, created_at INTEGER NOT NULL, answer TEXT, answered_at INTEGER);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

/// Report verbs that wake the manager. `gone` is only set by the watcher.
const WAKE_VERBS: &[&str] = &[
    "done",
    "shipped",
    "blocked",
    "needs-decision",
    "failed",
    "gone",
];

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
        // existing DBs predate the column; only "duplicate column" is expected
        match db.execute("ALTER TABLE tasks ADD COLUMN validation TEXT", []) {
            Err(e) if !e.to_string().contains("duplicate column") => return Err(e.into()),
            _ => {}
        }
        match db.execute("ALTER TABLE tasks ADD COLUMN launch_json TEXT", []) {
            Err(e) if !e.to_string().contains("duplicate column") => return Err(e.into()),
            _ => {}
        }
        Ok(Self { db })
    }

    pub fn insert_task(&self, t: &NewTask) -> Result<i64> {
        insert(&self.db, t, "starting", None)
    }

    /// Insert as `queued` when at `max_workers` or behind a queued task (FIFO), else `starting`.
    /// The count and the insert are one transaction, so two spawns cannot both pass the cap.
    /// Returns the id and whether it was queued.
    pub fn admit(
        &mut self,
        t: &NewTask,
        launch_json: &str,
        max_workers: u32,
    ) -> Result<(i64, bool)> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let queued = active(&tx)? >= max_workers
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE status = 'queued')",
                [],
                |r| r.get(0),
            )?;
        let status = if queued { "queued" } else { "starting" };
        let id = insert(&tx, t, status, Some(launch_json))?;
        tx.commit()?;
        Ok((id, queued))
    }

    /// Move the oldest queued tasks to `starting` while fewer than `max_workers` are active.
    pub fn claim_queued(&mut self, max_workers: u32) -> Result<Vec<i64>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut ids = Vec::new();
        while active(&tx)? < max_workers {
            let next = tx.query_row(
                "SELECT id FROM tasks WHERE status = 'queued' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            );
            let Some(id) = next.optional()? else { break };
            tx.execute(
                &format!("UPDATE tasks SET status = 'starting', updated_at = {NOW} WHERE id = ?1"),
                [id],
            )?;
            ids.push(id);
        }
        tx.commit()?;
        Ok(ids)
    }

    pub fn set_pane(&self, id: i64, workspace_id: &str, pane_id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE tasks SET workspace_id = ?2, pane_id = ?3 WHERE id = ?1",
            params![id, workspace_id, pane_id],
        )?;
        Ok(())
    }

    pub fn set_validation(&self, id: i64, v: &str) -> Result<()> {
        self.db.execute(
            "UPDATE tasks SET validation = ?2 WHERE id = ?1",
            params![id, v],
        )?;
        Ok(())
    }

    pub fn clear_pane(&self, id: i64) -> Result<()> {
        self.db
            .execute("UPDATE tasks SET pane_id = NULL WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Changes when another connection commits (not on our own commits).
    pub fn data_version(&self) -> Result<i64> {
        Ok(self.db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Local time of day, `HH:MM:SS`.
    pub fn clock(&self) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT strftime('%H:%M:%S','now','localtime')", [], |r| {
                r.get(0)
            })?)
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
        tx.execute(
            &format!(
                "UPDATE decisions SET answer = 'resolved: task reported ' || ?2, answered_at = {NOW}
                 WHERE task_id = ?1 AND reason IS NOT NULL AND reason != ?2 AND answered_at IS NULL"
            ),
            params![id, verb],
        )?;
        if WAKE_VERBS.contains(&verb) {
            tx.execute(
                &format!(
                    "INSERT INTO wakes (task_id, reason, msg, created_at) VALUES (?1, ?2, ?3, {NOW})"
                ),
                params![id, verb, msg],
            )?;
            open_for_wake(&tx, id, verb, msg)?;
        }
        Ok(tx.commit()?)
    }

    pub fn tasks(&self) -> Result<Vec<Task>> {
        let mut st = self.db.prepare(
            "SELECT id, name, shape, rule, profile_json, status, workspace_id, pane_id, branch,
                    worktree, brief_path, created_at, updated_at, validation, launch_json FROM tasks ORDER BY id",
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
                validation: r.get(13)?,
                launch_json: r.get(14)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Tasks not yet done, failed, gone, shipped or merged, and not waiting in the queue.
    pub fn active_count(&self) -> Result<u32> {
        active(&self.db)
    }

    /// Insert a wake unless one with this reason already exists since the task's last update.
    pub fn wake_once(&self, task_id: i64, reason: &str, msg: &str) -> Result<bool> {
        let n = self.db.execute(
            &format!(
                "INSERT INTO wakes (task_id, reason, msg, created_at)
                 SELECT ?1, ?2, ?3, {NOW} WHERE NOT EXISTS (
                   SELECT 1 FROM wakes w JOIN tasks t ON t.id = w.task_id
                   WHERE w.task_id = ?1 AND w.reason = ?2 AND w.created_at >= t.updated_at)"
            ),
            params![task_id, reason, msg],
        )?;
        if n > 0 {
            open_for_wake(&self.db, task_id, reason, msg)?;
        }
        Ok(n > 0)
    }

    /// Record a question put to the user; `task_id` links it to a task.
    pub fn ask(&self, task_id: Option<i64>, question: &str) -> Result<i64> {
        self.db.execute(
            &format!(
                "INSERT INTO decisions (task_id, question, created_at) VALUES (?1, ?2, {NOW})"
            ),
            params![task_id, question],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Unanswered decisions, or all with `all`, oldest first.
    pub fn decisions(&self, all: bool) -> Result<Vec<Decision>> {
        let mut st = self.db.prepare(
            "SELECT d.id, d.task_id, t.name, d.question, d.created_at, d.answer, d.answered_at
             FROM decisions d LEFT JOIN tasks t ON t.id = d.task_id
             WHERE ?1 OR d.answered_at IS NULL ORDER BY d.id",
        )?;
        let rows = st.query_map([all], |r| {
            Ok(Decision {
                id: r.get(0)?,
                task_id: r.get(1)?,
                task: r.get(2)?,
                question: r.get(3)?,
                created_at: r.get(4)?,
                answer: r.get(5)?,
                answered_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Close an open decision with the user's answer.
    pub fn answer(&self, id: i64, answer: &str) -> Result<()> {
        let n = self.db.execute(
            &format!(
                "UPDATE decisions SET answer = ?2, answered_at = {NOW}
                 WHERE id = ?1 AND answered_at IS NULL"
            ),
            params![id, answer],
        )?;
        if n == 0 {
            bail!("no open decision {id}: run `ctl decisions`");
        }
        Ok(())
    }

    pub fn wakes(&self, include_acked: bool) -> Result<Vec<Wake>> {
        let mut st = self.db.prepare(
            "SELECT w.seq, w.task_id, t.name, w.reason, w.msg, w.created_at, w.pushed_at, w.acked_at
             FROM wakes w JOIN tasks t ON t.id = w.task_id
             WHERE ?1 OR w.acked_at IS NULL ORDER BY w.seq",
        )?;
        let rows = st.query_map([include_acked], |r| {
            Ok(Wake {
                seq: r.get(0)?,
                task_id: r.get(1)?,
                task: r.get(2)?,
                reason: r.get(3)?,
                msg: r.get(4)?,
                created_at: r.get(5)?,
                pushed_at: r.get(6)?,
                acked_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Reasons of the wakes neither pushed to the manager nor acked.
    pub fn unpushed_reasons(&self) -> Result<Vec<String>> {
        let mut st = self
            .db
            .prepare("SELECT reason FROM wakes WHERE pushed_at IS NULL AND acked_at IS NULL")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn unpushed_count(&self) -> Result<usize> {
        Ok(self.unpushed_reasons()?.len())
    }

    pub fn mark_pushed(&self) -> Result<usize> {
        Ok(self.db.execute(
            &format!(
                "UPDATE wakes SET pushed_at = {NOW} WHERE pushed_at IS NULL AND acked_at IS NULL"
            ),
            [],
        )?)
    }

    /// Make pushed but unacked wakes pushable again (watcher restart).
    pub fn reset_unacked_pushes(&self) -> Result<usize> {
        Ok(self.db.execute(
            "UPDATE wakes SET pushed_at = NULL WHERE acked_at IS NULL",
            [],
        )?)
    }

    pub fn ack(&self, seqs: &[i64]) -> Result<usize> {
        let mut n = 0;
        for s in seqs {
            n += self.db.execute(
                &format!("UPDATE wakes SET acked_at = {NOW} WHERE seq = ?1 AND acked_at IS NULL"),
                [s],
            )?;
        }
        Ok(n)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let mut st = self.db.prepare("SELECT value FROM meta WHERE key = ?1")?;
        Ok(st.query_map([key], |r| r.get(0))?.next().transpose()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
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

/// A `needs-decision`, `blocked` or `herdr-blocked` wake opens a decision, unless one is
/// already open for this task and reason.
fn open_for_wake(db: &Connection, task_id: i64, reason: &str, msg: &str) -> Result<()> {
    if !matches!(reason, "needs-decision" | "blocked" | "herdr-blocked") {
        return Ok(());
    }
    db.execute(
        &format!(
            "INSERT INTO decisions (task_id, reason, question, created_at)
             SELECT ?1, ?2, ?3, {NOW} WHERE NOT EXISTS (
               SELECT 1 FROM decisions WHERE task_id = ?1 AND reason = ?2 AND answered_at IS NULL)"
        ),
        params![task_id, reason, msg],
    )?;
    Ok(())
}

fn active(db: &Connection) -> Result<u32> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status NOT IN ('queued', 'done', 'failed', 'gone', 'shipped', 'merged')",
        [],
        |r| r.get(0),
    )?)
}

fn insert(db: &Connection, t: &NewTask, status: &str, launch_json: Option<&str>) -> Result<i64> {
    db.execute(
        &format!(
            "INSERT INTO tasks (name, shape, rule, profile_json, status, branch, worktree, created_at, updated_at, validation, launch_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, {NOW}, {NOW}, ?8, ?9)"
        ),
        params![t.name, t.shape, t.rule, t.profile_json, status, t.branch, t.worktree, t.validation, launch_json],
    )?;
    Ok(db.last_insert_rowid())
}

/// `t_3` or `3`.
pub fn parse_task_id(s: &str) -> Result<i64> {
    s.strip_prefix("t_")
        .unwrap_or(s)
        .parse()
        .with_context(|| format!("bad task id {s:?}: use t_3 or 3"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Store, i64) {
        let dir = std::env::temp_dir().join(format!(
            "overseer-store-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Store::open(&dir.join("s.db")).unwrap();
        let id = s
            .insert_task(&NewTask {
                name: "a",
                shape: "ship",
                rule: "default",
                profile_json: "{}",
                branch: "ov/a",
                worktree: "/x",
                validation: None,
            })
            .unwrap();
        (s, id)
    }

    #[test]
    fn wakes_lifecycle() {
        let (mut s, id) = store();
        s.report(id, "working", "go").unwrap();
        assert!(s.wakes(true).unwrap().is_empty());
        s.report(id, "done", "ok").unwrap();
        let w = s.wakes(false).unwrap();
        assert_eq!(
            (w.len(), w[0].reason.as_str(), w[0].task.as_str()),
            (1, "done", "a")
        );

        assert_eq!(s.unpushed_count().unwrap(), 1);
        assert_eq!(s.mark_pushed().unwrap(), 1);
        assert_eq!(s.unpushed_count().unwrap(), 0);
        assert_eq!(s.reset_unacked_pushes().unwrap(), 1);
        assert_eq!(s.unpushed_count().unwrap(), 1);
        assert_eq!(s.ack(&[w[0].seq, 99]).unwrap(), 1);
        assert_eq!(s.unpushed_count().unwrap(), 0);
        assert!(s.wakes(false).unwrap().is_empty());
        assert_eq!(s.wakes(true).unwrap().len(), 1);
    }

    #[test]
    fn wake_once_dedupes_until_task_moves() {
        let (mut s, id) = store();
        assert!(s.wake_once(id, "stale", "m").unwrap());
        assert!(!s.wake_once(id, "stale", "m").unwrap());
        // push updated_at past the wake
        s.db.execute("UPDATE tasks SET updated_at = updated_at + 10", [])
            .unwrap();
        assert!(s.wake_once(id, "stale", "m").unwrap());
        s.report(id, "working", "x").unwrap();
    }

    #[test]
    fn queue_admits_in_order_and_is_not_active() {
        let (mut s, _) = store();
        let new = |name| NewTask {
            name,
            shape: "ship",
            rule: "default",
            profile_json: "{}",
            branch: "b",
            worktree: "/x",
            validation: None,
        };
        // task "a" from store() is active: cap 1 queues, and later spawns queue behind it
        let (b, qb) = s.admit(&new("b"), "{}", 1).unwrap();
        let (c, qc) = s.admit(&new("c"), "{}", 1).unwrap();
        assert!(qb && qc);
        assert_eq!(s.active_count().unwrap(), 1);
        assert!(s.claim_queued(1).unwrap().is_empty());
        s.report(1, "done", "ok").unwrap();
        // a free slot claims only the oldest, even though c is also waiting
        assert_eq!(s.claim_queued(1).unwrap(), [b]);
        assert_eq!(s.claim_queued(2).unwrap(), [c]);
        assert_eq!(s.active_count().unwrap(), 2);
    }

    #[test]
    fn decisions_open_list_answer() {
        let (s, id) = store();
        let d = s.ask(Some(id), "ship it?").unwrap();
        let g = s.ask(None, "which db?").unwrap();
        let open = s.decisions(false).unwrap();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].task.as_deref(), Some("a"));
        assert_eq!(open[1].task, None);
        s.answer(d, "yes").unwrap();
        assert!(s.answer(d, "again").is_err());
        assert!(s.answer(99, "x").is_err());
        let open = s.decisions(false).unwrap();
        assert_eq!(open.iter().map(|d| d.id).collect::<Vec<_>>(), [g]);
        let all = s.decisions(true).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].answer.as_deref(), Some("yes"));
        assert!(all[0].answered_at.is_some());
    }

    #[test]
    fn wakes_open_decisions_once_per_task_and_reason() {
        let (mut s, id) = store();
        s.report(id, "needs-decision", "which db?").unwrap();
        s.report(id, "needs-decision", "which db, again?").unwrap();
        assert!(s.wake_once(id, "stale", "old").unwrap());
        let q: Vec<_> = (s.decisions(false).unwrap().into_iter())
            .map(|d| d.question)
            .collect();
        assert_eq!(q, ["which db?"]);
        // answered: the same reason may open a new one
        s.answer(1, "sqlite").unwrap();
        s.report(id, "needs-decision", "which db now?").unwrap();
        assert_eq!(s.decisions(false).unwrap().len(), 1);
        assert_eq!(s.decisions(true).unwrap().len(), 2);
    }

    #[test]
    fn task_moving_on_resolves_its_wake_decisions() {
        let (mut s, id) = store();
        let asked = s.ask(Some(id), "ship it?").unwrap();
        s.report(id, "working", "go").unwrap();
        assert!(s.wake_once(id, "herdr-blocked", "stuck").unwrap());
        s.report(id, "blocked", "no creds").unwrap();
        let q: Vec<_> = (s.decisions(false).unwrap().into_iter())
            .map(|d| d.question)
            .collect();
        assert_eq!(q, ["ship it?", "no creds"]);
        s.report(id, "done", "ok").unwrap();
        let open = s.decisions(false).unwrap();
        assert_eq!(open.iter().map(|d| d.id).collect::<Vec<_>>(), [asked]);
        let all = s.decisions(true).unwrap();
        assert_eq!(
            all[1].answer.as_deref(),
            Some("resolved: task reported blocked")
        );
        assert_eq!(
            all[2].answer.as_deref(),
            Some("resolved: task reported done")
        );
        // a later block on the same task is recorded again
        s.report(id, "working", "again").unwrap();
        s.db.execute("UPDATE tasks SET updated_at = updated_at + 10", [])
            .unwrap();
        assert!(s.wake_once(id, "herdr-blocked", "stuck again").unwrap());
        assert_eq!(s.decisions(false).unwrap().len(), 2);
    }

    #[test]
    fn meta_upserts() {
        let (s, _) = store();
        assert_eq!(s.meta("k").unwrap(), None);
        s.set_meta("k", "1").unwrap();
        s.set_meta("k", "2").unwrap();
        assert_eq!(s.meta("k").unwrap().as_deref(), Some("2"));
    }
}
