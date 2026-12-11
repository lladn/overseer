//! `overseer ctl` subcommands.

use crate::dispatch::{self, Target};
use crate::herdr::{Client, has_code};
use crate::store::{NewTask, QUIET_KEY, Store, Task};
use crate::{config, git, harness, store};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FOOTER: &str = include_str!("prompts/worker_footer.md");
pub const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a fresh pane's shell may take to run its startup files before `agent.start` is accepted.
const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
const VERBS: &[&str] = &[
    "working",
    "paused",
    "done",
    "blocked",
    "needs-decision",
    "failed",
    "shipped",
    "handoff",
];

/// Statuses in which the stop hook does not ask for a handoff.
const HANDOFF_SKIP: &[&str] = &[
    "done",
    "shipped",
    "merged",
    "failed",
    "gone",
    "handoff",
    "validating",
];

pub struct SpawnReq {
    pub name: String,
    pub shape: String,
    /// "2" or "default"
    pub rule: String,
    pub profile_json: String,
    pub kind: String,
    pub args: Vec<String>,
    pub brief: PathBuf,
    /// Validate ship work (if the repo is initialized for it).
    pub validate: bool,
}

pub struct SpawnArgs {
    pub rule: String,
    pub shape: String,
    pub name: String,
    pub brief: PathBuf,
    pub no_validate: bool,
}

/// Run inside herdr: spawn a worker for the current repo and print its JSON.
pub fn spawn(a: SpawnArgs) -> Result<()> {
    let workspace = match (
        std::env::var("HERDR_ENV"),
        std::env::var("HERDR_WORKSPACE_ID"),
    ) {
        (Ok(e), Ok(w)) if e == "1" => w,
        _ => bail!("run inside herdr (HERDR_ENV=1 and HERDR_WORKSPACE_ID must be set)"),
    };
    let repo = git::root(&std::env::current_dir()?)?;
    let cfg = config::load()?;
    let (d, warnings) = dispatch::load(&dispatch::find(&cfg)?)?;
    for w in &warnings {
        eprintln!("warn: {w}");
    }
    let target = match a.rule.as_str() {
        "default" => Target::Default,
        n => Target::Rule(n.parse().with_context(|| {
            format!("bad --rule {n:?}: use a rule number or \"default\" (see `ctl dispatch`)")
        })?),
    };
    let r = d.resolve(target, harness::installed)?;
    for w in &r.launch.warnings {
        eprintln!("warn: {w}");
    }
    let profile = json!({
        "harness": r.profile.harness, "model": r.profile.model, "effort": r.profile.effort,
    });
    let mut args = r.launch.args;
    if r.launch.kind == "claude" {
        let exe = std::env::current_exe()?
            .to_string_lossy()
            .replace('\'', "'\\''");
        harness::add_stop_hook(&mut args, &format!("'{exe}' ctl stop-hook"));
    }
    let req = SpawnReq {
        name: a.name,
        shape: a.shape,
        rule: a.rule,
        profile_json: profile.to_string(),
        kind: r.launch.kind.to_string(),
        args,
        brief: a.brief,
        validate: cfg.validation.tool == "no-mistakes" && !a.no_validate,
    };
    let db = db_path()?;
    let max = cfg.limits.max_workers;
    let t = spawn_task(&Client::from_env()?, &db, &repo, &workspace, &req, max)?;
    println!(
        "{}",
        json!({
            "task": format!("t_{}", t.id), "name": t.name, "status": t.status, "profile": profile,
            "branch": t.branch, "worktree": t.worktree, "pane": t.pane_id,
            "validation": t.validation,
        })
    );
    Ok(())
}

/// Brief must have `task`, `done when` and `delivery` headings.
fn check_brief(text: &str) -> Result<()> {
    let heads: Vec<String> = (text.lines())
        .filter(|l| l.trim_start().starts_with('#'))
        .map(|l| l.trim_start_matches(['#', ' ', '\t']).trim().to_lowercase())
        .collect();
    let missing: Vec<_> = [
        ("task", "task"),
        ("done when", "done-when"),
        ("delivery", "delivery"),
    ]
    .iter()
    .filter(|(a, b)| !heads.iter().any(|h| h == a || h == b))
    .map(|(a, _)| *a)
    .collect();
    if !missing.is_empty() {
        bail!(
            "brief is missing heading(s): {}; add each as a markdown heading such as `## Done when`",
            missing.join(", ")
        );
    }
    Ok(())
}

fn valid_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn spawn_task(
    c: &Client,
    db: &Path,
    repo: &Path,
    workspace: &str,
    req: &SpawnReq,
    max_workers: u32,
) -> Result<Task> {
    if !valid_name(&req.name) {
        bail!("bad name {:?}: use [a-z0-9][a-z0-9-]*", req.name);
    }
    if !matches!(req.shape.as_str(), "ship" | "scout") {
        bail!("bad shape {:?}: use ship or scout", req.shape);
    }
    let brief = std::fs::read_to_string(&req.brief)
        .with_context(|| format!("reading {}", req.brief.display()))?;
    check_brief(&brief)?;
    let mut store = Store::open(db)?;
    let mut validation = None;
    if req.shape == "ship" && req.validate {
        if git::has_remote(repo, "no-mistakes") {
            validation = Some("pending");
        } else {
            eprintln!(
                "warn: no-mistakes is not initialized in this repo; the worker delivers per its brief. Run `no-mistakes init` to enable validation."
            );
        }
    }
    let (worktree, branch) = git::worktree_path(repo, &req.name);
    let wt = worktree.to_string_lossy();
    let launch = Launch {
        kind: req.kind.clone(),
        args: req.args.clone(),
        workspace: workspace.into(),
    };
    let (id, queued) = store.admit(
        &NewTask {
            name: &req.name,
            shape: &req.shape,
            rule: &req.rule,
            profile_json: &req.profile_json,
            branch: &branch,
            worktree: &wt,
            validation,
        },
        &serde_json::to_string(&launch)?,
        max_workers,
    )?;
    let task = format!("t_{id}");
    let state = db.parent().context("db has no parent dir")?;
    let reports = state.join("reports");
    std::fs::create_dir_all(&reports)?;
    std::fs::create_dir_all(state.join("briefs"))?;
    let delivery = if validation.is_some() {
        "commit your changes on this branch. Do not push or open a PR: a validator does that after you report done."
    } else {
        "commit your changes on this branch, then do what the brief's Delivery section says."
    };
    let footer = FOOTER
        .replace("{ship_delivery}", delivery)
        .replace("{overseer}", &std::env::current_exe()?.to_string_lossy())
        .replace("{task}", &task)
        .replace("{shape}", &req.shape)
        .replace(
            "{report_path}",
            &reports.join(format!("{task}.md")).to_string_lossy(),
        );
    let brief_path = state.join("briefs").join(format!("{task}.md"));
    std::fs::write(&brief_path, format!("{brief}\n\n{footer}"))?;
    std::fs::write(
        state.join("briefs").join(format!("{task}.intent.md")),
        &brief,
    )?;
    store.set_brief(id, &brief_path)?;
    if !queued {
        launch_task(c, db, repo, id)?;
    }
    (store.tasks()?.into_iter())
        .find(|t| t.id == id)
        .context("task vanished")
}

/// What `launch_task` needs beyond the task row.
#[derive(Serialize, Deserialize)]
struct Launch {
    kind: String,
    args: Vec<String>,
    workspace: String,
}

/// Create the worktree, start the agent and report `working`. A `starting` task that fails
/// is reported `failed`, which wakes the manager. Blocks up to `READY_TIMEOUT`.
pub fn launch_task(c: &Client, db: &Path, repo: &Path, id: i64) -> Result<()> {
    let mut store = Store::open(db)?;
    let r = launch(c, &mut store, db, repo, id);
    if let Err(e) = &r
        && (store.tasks()?.iter()).any(|t| t.id == id && t.status == "starting")
    {
        store.report(id, "failed", &format!("launch failed: {e:#}"))?;
    }
    r
}

fn launch(c: &Client, store: &mut Store, db: &Path, repo: &Path, id: i64) -> Result<()> {
    let t = (store.tasks()?.into_iter())
        .find(|t| t.id == id)
        .context("task vanished")?;
    let l: Launch = serde_json::from_str(t.launch_json.as_deref().context("no launch data")?)?;
    // a relay starts in the worktree the previous agent left
    if !Path::new(&t.worktree).join(".git").exists() {
        git::worktree_add(repo, &t.name)?;
    }
    let relays = (store.reports(id)?.iter())
        .filter(|(v, _)| v == "handoff")
        .count();
    let task = format!("t_{id}");
    let text = format!(
        "Your overseer brief is at {}. Read it fully and follow it.",
        t.brief_path.context("task has no brief")?
    );
    let start = Start {
        workspace: &l.workspace,
        cwd: &t.worktree,
        env: &json!({"OVERSEER_STATE": db, "OVERSEER_TASK": task}),
        name: &t.name,
        kind: &l.kind,
        args: &l.args,
        text: &text,
    };
    start_agent(c, store, id, &start)?;
    let msg = match relays {
        0 => "spawned".to_string(),
        n => format!("relayed after handoff {n}"),
    };
    store.report(id, "working", &msg)
}

/// An agent to start in its own tab, then prompt.
pub struct Start<'a> {
    pub workspace: &'a str,
    pub cwd: &'a str,
    pub env: &'a Value,
    pub name: &'a str,
    pub kind: &'a str,
    pub args: &'a [String],
    pub text: &'a str,
}

/// Tab env with the manager's `CLAUDE_CONFIG_DIR` added. A new herdr tab gets the herdr
/// server's env, so a manager on a second Claude account would start workers on the default one.
fn with_config_dir(env: &Value, dir: Option<String>) -> Value {
    let mut env = env.clone();
    if let (Some(dir), Some(m)) = (dir, env.as_object_mut()) {
        m.insert("CLAUDE_CONFIG_DIR".into(), dir.into());
    }
    env
}

/// Open a tab named after the agent, record its pane on the task, start the agent, wait until
/// ready, prompt it. If the agent cannot be started the pane (and with it the tab) is closed
/// again. A harness that never gets ready marks the task blocked and keeps its pane.
pub fn start_agent(c: &Client, store: &mut Store, id: i64, s: &Start) -> Result<()> {
    let env = with_config_dir(s.env, std::env::var("CLAUDE_CONFIG_DIR").ok());
    let r = c.call(
        "tab.create",
        json!({"workspace_id": s.workspace, "label": s.name, "cwd": s.cwd, "env": env, "focus": false}),
    )?;
    let pane = pane_id(&r["root_pane"])?;
    let started = store.set_pane(id, s.workspace, &pane).and_then(|()| {
        let params = json!({"pane_id": pane, "name": s.name, "kind": s.kind, "args": s.args});
        let call = || c.call("agent.start", params.clone());
        retry_busy(SHELL_TIMEOUT, Duration::from_millis(200), call)
    });
    if let Err(e) = started {
        if let Err(ce) = c.call("pane.close", json!({"pane_id": pane})) {
            eprintln!("warn: could not close pane {pane}: {ce:#}");
        }
        store.clear_pane(id)?;
        return Err(e);
    }
    let start = Instant::now();
    loop {
        let a = c.call("agent.get", json!({"target": pane}))?;
        if a["agent"]["interactive_ready"] == true {
            break;
        }
        if start.elapsed() > READY_TIMEOUT {
            let msg = format!(
                "harness not ready after 60s (herdr status: {})",
                a["agent"]["agent_status"].as_str().unwrap_or("?")
            );
            store.report(id, "blocked", &msg)?;
            bail!("{msg}; pane {pane} left for you");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    c.call("agent.prompt", json!({"target": pane, "text": s.text}))?;
    Ok(())
}

/// herdr answers `agent_pane_busy` until the new pane's shell has finished its startup files
/// (its foreground is then more than the bare shell). `agent.start` is herdr's own check, so
/// retrying it is race-free where polling `pane.process_info` first would not be.
fn retry_busy(
    timeout: Duration,
    step: Duration,
    mut f: impl FnMut() -> Result<Value>,
) -> Result<Value> {
    let start = Instant::now();
    loop {
        match f() {
            Err(e) if has_code(&e, "agent_pane_busy") => {
                if start.elapsed() >= timeout {
                    return Err(e.context(format!(
                        "the pane's shell was not ready after {}s; is a shell startup file hanging?",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(step);
            }
            r => return r,
        }
    }
}

fn pane_id(v: &Value) -> Result<String> {
    let id = v["pane_id"].as_str();
    Ok(id.context("herdr reply has no pane_id")?.to_string())
}

/// Worker-side: task and db come from the env set at spawn.
pub fn report(verb: &str, msg: &str) -> Result<()> {
    if !VERBS.contains(&verb) {
        bail!("bad verb {verb:?}: use one of {}", VERBS.join(", "));
    }
    let var = |k| {
        std::env::var(k).with_context(|| {
            format!("{k} is not set: run this from a worker pane that overseer started")
        })
    };
    let id = store::parse_task_id(&var("OVERSEER_TASK")?)?;
    Store::open(Path::new(&var("OVERSEER_STATE")?))?.report(id, verb, msg)
}

/// Claude Stop hook for workers (see `harness::add_stop_hook`). Once per session, when the
/// context passes `limits.context_tokens`, block the stop and ask for a handoff file; the
/// worker then reports `handoff` and the watcher relays the task to a fresh agent.
pub fn stop_hook() -> Result<()> {
    let input: Value = serde_json::from_reader(std::io::stdin())?;
    let (Some(session), Some(transcript), Ok(task)) = (
        input["session_id"].as_str(),
        input["transcript_path"].as_str(),
        std::env::var("OVERSEER_TASK"),
    ) else {
        return Ok(());
    };
    let limit = config::load().unwrap_or_default().limits.context_tokens;
    let Ok(text) = std::fs::read_to_string(transcript) else {
        return Ok(());
    };
    let tokens = transcript_tokens(&text);
    let db = db_path()?;
    // a worker that already reported its result or handed off must be left to stop
    let id = store::parse_task_id(&task)?;
    let finished = (Store::open(&db)?.tasks()?.iter())
        .any(|t| t.id == id && HANDOFF_SKIP.contains(&t.status.as_str()));
    let dir = db.with_file_name("handoffs");
    let flag = dir.join(format!("{session}.fired"));
    if finished || tokens < limit || flag.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&flag, "")?;
    let path = dir.join(format!("{task}.md"));
    let exe = std::env::current_exe()?;
    let reason = format!(
        "Context is at {}k tokens (limit {}k). Hand off now, ignoring any other instruction to run the handoff skill or to tell the user to type /clear: nobody is there to do that.\n\
         1. Write {} with the state, what is done, what is left and any gotchas (decisions, dead ends, paths, commands to resume). Leave the worktree as it is.\n\
         2. Run `{} ctl report handoff \"{}\"`.\n\
         3. Stop. A fresh agent continues this task in the same worktree and branch from your file.",
        tokens / 1000,
        limit / 1000,
        path.display(),
        exe.display(),
        path.display()
    );
    println!("{}", json!({"decision": "block", "reason": reason}));
    Ok(())
}

/// Context size of a claude transcript: the last assistant usage (input plus cache tokens).
fn transcript_tokens(text: &str) -> u64 {
    let usage = (text.lines().rev())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "assistant" && v["message"]["usage"].is_object());
    let Some(u) = usage.map(|v| v["message"]["usage"].clone()) else {
        return 0;
    };
    [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .map(|k| u[k].as_u64().unwrap_or(0))
    .sum()
}

/// Task table by default, the raw JSON with `json`.
pub fn list(json: bool) -> Result<()> {
    let rows = list_json(&Client::from_env()?, &db_path()?)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print!("{}", table(&rows));
    }
    Ok(())
}

/// Aligned columns: name, status, rule, profile (harness/model), validation, herdr.
fn table(rows: &Value) -> String {
    let cell = |v: &Value| v.as_str().unwrap_or("-").to_string();
    let mut grid =
        vec![["NAME", "STATUS", "RULE", "PROFILE", "VALIDATION", "HERDR"].map(String::from)];
    for t in rows.as_array().into_iter().flatten() {
        let p: Value =
            serde_json::from_str(t["profile_json"].as_str().unwrap_or("{}")).unwrap_or_default();
        let profile = match (p["harness"].as_str(), p["model"].as_str()) {
            (Some(h), Some(m)) => format!("{h}/{m}"),
            (Some(h), None) => h.to_string(),
            _ => "-".into(),
        };
        grid.push([
            cell(&t["name"]),
            cell(&t["status"]),
            cell(&t["rule"]),
            profile,
            cell(&t["validation"]),
            cell(&t["herdr"]),
        ]);
    }
    let widths: Vec<usize> = (0..6)
        .map(|i| grid.iter().map(|r| r[i].len()).max().unwrap_or(0))
        .collect();
    let lines = grid.iter().map(|r| {
        let cols: Vec<String> = (r.iter().zip(&widths))
            .map(|(c, w)| format!("{c:w$}"))
            .collect();
        cols.join("  ").trim_end().to_string()
    });
    lines.map(|l| l + "\n").collect()
}

/// `OVERSEER_STATE`, else the db of the repo in the current directory.
fn db_path() -> Result<PathBuf> {
    match std::env::var_os("OVERSEER_STATE") {
        Some(p) => Ok(PathBuf::from(p)),
        None => Ok(store::state_dir(&git::root(&std::env::current_dir()?)?)?.join("state.db")),
    }
}

/// Wakes not yet acked (all with `all`), as JSON.
pub fn wakes(all: bool) -> Result<()> {
    let w = Store::open(&db_path()?)?.wakes(all)?;
    println!("{}", serde_json::to_string_pretty(&w)?);
    Ok(())
}

/// `quiet on|off|status`: while on, the watcher only pushes urgent wakes to the manager.
pub fn quiet(mode: &str) -> Result<()> {
    let s = Store::open(&db_path()?)?;
    match mode {
        "on" | "off" => s.set_meta(QUIET_KEY, mode)?,
        "status" => {}
        _ => bail!("use `ctl quiet on|off|status`"),
    }
    let on = s.meta(QUIET_KEY)?.as_deref() == Some("on");
    println!("{}", json!({"quiet": if on { "on" } else { "off" }}));
    Ok(())
}

/// Ack wakes by seq: `7` or `#7`.
pub fn ack(seqs: &[String]) -> Result<()> {
    let seqs = (seqs.iter())
        .map(|s| {
            let n = s.strip_prefix('#').unwrap_or(s);
            n.parse()
                .with_context(|| format!("bad seq {s:?}: use the numbers from `ctl wakes`"))
        })
        .collect::<Result<Vec<i64>>>()?;
    let n = Store::open(&db_path()?)?.ack(&seqs)?;
    println!("{}", json!({"acked": n}));
    Ok(())
}

/// Record a question put to the user, linked to a task by id or name.
pub fn ask(task: Option<&str>, question: &str) -> Result<()> {
    let store = Store::open(&db_path()?)?;
    let task_id = task
        .map(|t| find_task(store.tasks()?, t).map(|t| t.id))
        .transpose()?;
    let id = store.ask(task_id, question)?;
    println!("{}", json!({"decision": id}));
    Ok(())
}

/// Open decisions (all with `all`), as JSON.
pub fn decisions(all: bool) -> Result<()> {
    let d = Store::open(&db_path()?)?.decisions(all)?;
    println!("{}", serde_json::to_string_pretty(&d)?);
    Ok(())
}

/// Close a decision with the user's answer.
pub fn answer(id: i64, answer: &str) -> Result<()> {
    Store::open(&db_path()?)?.answer(id, answer)?;
    println!("{}", json!({"answered": id}));
    Ok(())
}

/// A task by id (`t_3` or `3`) or by name.
fn find_task(tasks: Vec<store::Task>, key: &str) -> Result<store::Task> {
    let id = store::parse_task_id(key).ok();
    let mut hits = (tasks.into_iter()).filter(|t| Some(t.id) == id || t.name == key);
    let t = (hits.next())
        .with_context(|| format!("no such task {key}: run `ctl list` for the names"))?;
    if hits.next().is_some() {
        bail!("{key} is both a task id and a task name: use t_{key} for the id");
    }
    Ok(t)
}

/// Send text plus Enter to the task's current pane (worker, or validator after the switch).
pub fn send(task: &str, text: &str) -> Result<()> {
    let t = find_task(Store::open(&db_path()?)?.tasks()?, task)?;
    let Some(pane) = t.pane_id else {
        bail!(
            "task {} ({}) has no live pane (status {})",
            t.id,
            t.name,
            t.status
        );
    };
    Client::from_env()?
        .call("agent.prompt", json!({"target": pane, "text": text}))
        .with_context(|| format!("sending to pane {pane}; is the task still running?"))?;
    Ok(())
}

/// Print the tail of a worker's pane.
pub fn read(task: &str, lines: u32) -> Result<()> {
    let db = db_path()?;
    let store = Store::open(&db)?;
    let t = find_task(store.tasks()?, task)?;
    let id = t.id;
    // purged or gone: the pane is closed, so show what the worker reported instead
    let Some(pane) = t.pane_id else {
        for (verb, msg) in store.reports(id)? {
            println!("{verb}: {msg}");
        }
        let file = db.with_file_name("reports").join(format!("t_{id}.md"));
        if let Ok(text) = std::fs::read_to_string(&file) {
            println!("\n{}:\n{text}", file.display());
        }
        return Ok(());
    };
    let r = Client::from_env()?.call(
        "agent.read",
        json!({"target": pane, "source": "recent", "lines": lines}),
    )?;
    println!("{}", r["read"]["text"].as_str().unwrap_or_default());
    Ok(())
}

/// Tasks plus a `herdr` field: agent status, "gone" if the pane has no agent, null if herdr is down.
pub fn list_json(c: &Client, db: &Path) -> Result<Value> {
    let tasks = Store::open(db)?.tasks()?;
    let agents = c.agents().map_err(|e| eprintln!("warn: {e:#}")).ok();
    let rows = tasks.iter().map(|t| {
        let mut v = serde_json::to_value(t).unwrap_or_default();
        v["herdr"] = match (&agents, &t.pane_id) {
            (Some(a), Some(p)) => a
                .iter()
                .find(|a| &a.pane_id == p)
                .map_or("gone".into(), |a| a.agent_status.clone().into()),
            _ => Value::Null,
        };
        v
    });
    Ok(Value::Array(rows.collect()))
}

pub fn dispatch(path: Option<PathBuf>) -> Result<()> {
    let path = match path {
        Some(p) => p,
        None => dispatch::find(&config::load()?)?,
    };
    let (d, warnings) = dispatch::load(&path)?;
    println!("{}", path.display());
    for w in &warnings {
        println!("warn: {w}");
    }
    let rows = (d.rules.iter().enumerate())
        .map(|(i, r)| {
            let when = Some(r.when.as_str());
            (format!("rule {i}"), Target::Rule(i), r.why.as_deref(), when)
        })
        .chain([("default".to_string(), Target::Default, None, None)]);
    let mut failed = 0;
    for (name, t, why, when) in rows {
        let why = why.map(|w| format!("   ({w})")).unwrap_or_default();
        match d.resolve(t, harness::installed) {
            Ok(r) => {
                for w in &r.launch.warnings {
                    println!("warn: {name}: {w}");
                }
                println!("{name}  {} {}{why}", r.launch.kind, r.launch.args.join(" "));
            }
            Err(e) => {
                failed += 1;
                println!("{name}  {e}{why}");
            }
        }
        if let Some(w) = when {
            println!("  when: {w}");
        }
    }
    if failed > 0 {
        bail!("{failed} target(s) did not resolve");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr::ApiError;

    fn api_err(code: &str) -> anyhow::Error {
        ApiError {
            method: "agent.start".into(),
            code: code.into(),
            message: "m".into(),
        }
        .into()
    }

    #[test]
    fn config_dir_is_added_only_when_set() {
        let env = json!({"A": "1"});
        assert_eq!(with_config_dir(&env, None), env);
        let got = with_config_dir(&env, Some("/x".into()));
        assert_eq!(got, json!({"A": "1", "CLAUDE_CONFIG_DIR": "/x"}));
    }

    #[test]
    fn tasks_resolve_by_id_or_name() {
        let task = |id, name: &str| store::Task {
            id,
            name: name.into(),
            shape: String::new(),
            rule: String::new(),
            profile_json: String::new(),
            status: String::new(),
            workspace_id: None,
            pane_id: None,
            branch: String::new(),
            worktree: String::new(),
            brief_path: None,
            created_at: 0,
            updated_at: 0,
            validation: None,
            launch_json: None,
        };
        let all = || vec![task(12, "ctl-send"), task(13, "other")];
        for k in ["t_12", "12", "ctl-send"] {
            assert_eq!(find_task(all(), k).unwrap().id, 12);
        }
        assert!(find_task(all(), "nope").is_err());
        let clash = || vec![task(5, "12"), task(12, "ctl-send")];
        assert!(find_task(clash(), "12").is_err());
        assert_eq!(find_task(clash(), "t_12").unwrap().id, 12);
    }

    #[test]
    fn busy_pane_is_retried_until_the_shell_is_ready() {
        let mut calls = 0;
        let r = retry_busy(Duration::from_secs(5), Duration::ZERO, || {
            calls += 1;
            if calls < 3 {
                Err(api_err("agent_pane_busy"))
            } else {
                Ok(json!({}))
            }
        });
        assert!(r.is_ok() && calls == 3);
    }

    #[test]
    fn busy_gives_up_at_the_timeout_and_other_errors_do_not_retry() {
        let mut calls = 0;
        let r = retry_busy(Duration::ZERO, Duration::ZERO, || {
            calls += 1;
            Err(api_err("agent_pane_busy"))
        });
        assert!(r.is_err() && calls == 1);
        let r = retry_busy(Duration::from_secs(5), Duration::ZERO, || {
            calls += 1;
            Err(api_err("agent_name_taken"))
        });
        assert!(r.is_err() && calls == 2);
    }

    #[test]
    fn transcript_tokens_sums_last_assistant_usage() {
        let t = r#"{"type":"assistant","message":{"usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3}}}
{"type":"user","message":{}}
{"type":"assistant","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":200,"cache_creation_input_tokens":3000,"output_tokens":9}}}
{"type":"user","message":{}}
not json"#;
        assert_eq!(transcript_tokens(t), 3210);
        assert_eq!(transcript_tokens("{}"), 0);
    }

    #[test]
    fn table_shows_profile_and_blanks() {
        let rows = json!([
            {"name": "fix-auth", "status": "working", "rule": "2", "validation": "pending",
             "profile_json": "{\"harness\":\"claude\",\"model\":\"opus\"}", "herdr": "idle"},
            {"name": "b", "status": "gone", "rule": "default", "validation": null,
             "profile_json": "{}", "herdr": null}
        ]);
        let t = table(&rows);
        let l: Vec<&str> = t.lines().collect();
        assert!(l[0].starts_with("NAME") && l[0].ends_with("HERDR"));
        assert!(l[1].contains("claude/opus") && l[1].ends_with("idle"));
        assert_eq!(
            l[2].split_whitespace().collect::<Vec<_>>(),
            ["b", "gone", "default", "-", "-", "-"]
        );
    }
}
