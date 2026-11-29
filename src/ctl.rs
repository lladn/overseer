//! `overseer ctl` subcommands.

use crate::dispatch::{self, Target};
use crate::herdr::{Client, has_code};
use crate::store::{NewTask, Store, Task};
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
    let req = SpawnReq {
        name: a.name,
        shape: a.shape,
        rule: a.rule,
        profile_json: profile.to_string(),
        kind: r.launch.kind.to_string(),
        args: r.launch.args,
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
    git::worktree_add(repo, &t.name)?;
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
    store.report(id, "working", "spawned")
}

/// An agent to start in a fresh pane of the `agents` tab, then prompt.
pub struct Start<'a> {
    pub workspace: &'a str,
    pub cwd: &'a str,
    pub env: &'a Value,
    pub name: &'a str,
    pub kind: &'a str,
    pub args: &'a [String],
    pub text: &'a str,
}

/// Open the pane, record it on the task, start the agent, wait until ready, prompt it.
/// If the agent cannot be started the pane is closed again. A harness that never gets
/// ready marks the task blocked and keeps its pane.
pub fn start_agent(c: &Client, store: &mut Store, id: i64, s: &Start) -> Result<()> {
    let pane = open_pane(c, s.workspace, s.cwd, s.env)?;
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

/// Pane for a new agents-tab process: a new `agents` tab, or a split of its last pane.
pub fn open_pane(c: &Client, workspace: &str, cwd: &str, env: &Value) -> Result<String> {
    let tabs = c.call("tab.list", json!({"workspace_id": workspace}))?;
    let tab = (tabs["tabs"].as_array()).and_then(|t| t.iter().find(|t| t["label"] == "agents"));
    let Some(tab) = tab else {
        let r = c.call(
            "tab.create",
            json!({"workspace_id": workspace, "label": "agents", "cwd": cwd, "env": env, "focus": false}),
        )?;
        return pane_id(&r["root_pane"]);
    };
    let panes = c.call("pane.list", json!({"workspace_id": workspace}))?;
    let last = (panes["panes"].as_array())
        .and_then(|p| p.iter().rfind(|p| p["tab_id"] == tab["tab_id"]))
        .context("agents tab has no panes")?;
    let r = c.call(
        "pane.split",
        json!({"target_pane_id": last["pane_id"], "direction": "right", "cwd": cwd, "env": env, "focus": false}),
    )?;
    // a failed rebalance only leaves the panes uneven
    if let Err(e) = even_widths(c, &tab["tab_id"]) {
        eprintln!("warn: could not even out the agents tab: {e:#}");
    }
    pane_id(&r["pane"])
}

/// Each split of the last pane halves it; set every ratio on the right spine so the panes end up equal.
fn even_widths(c: &Client, tab_id: &Value) -> Result<()> {
    let layout = c.call("layout.export", json!({"tab_id": tab_id}))?;
    for (i, ratio) in spine_ratios(&layout["layout"]["root"])
        .into_iter()
        .enumerate()
    {
        let params = json!({"tab_id": tab_id, "path": vec![true; i], "ratio": ratio});
        c.call("layout.set_split_ratio", params)?;
    }
    Ok(())
}

/// For each right split down the spine, the share of its width its first child should get.
fn spine_ratios(root: &Value) -> Vec<f64> {
    fn leaves(n: &Value) -> f64 {
        if n["type"] == "split" {
            leaves(&n["first"]) + leaves(&n["second"])
        } else {
            1.0
        }
    }
    let (mut out, mut n) = (Vec::new(), root);
    while n["type"] == "split" && n["direction"] == "right" {
        out.push(leaves(&n["first"]) / leaves(n));
        n = &n["second"];
    }
    out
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

/// Print the tail of a worker's pane.
pub fn read(task: &str, lines: u32) -> Result<()> {
    let id = store::parse_task_id(task)?;
    let db = db_path()?;
    let store = Store::open(&db)?;
    let t = (store.tasks()?.into_iter())
        .find(|t| t.id == id)
        .with_context(|| format!("no such task {task}: run `ctl list` for the names"))?;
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
    fn spine_ratios_equalize_a_chain() {
        let pane = |id| json!({"type": "pane", "pane_id": id});
        let split = |a, b| json!({"type": "split", "direction": "right", "ratio": 0.5, "first": a, "second": b});
        let root = split(pane("1"), split(pane("2"), split(pane("3"), pane("4"))));
        assert_eq!(spine_ratios(&root), [0.25, 1.0 / 3.0, 0.5]);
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
