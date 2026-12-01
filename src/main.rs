use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Talk to one manager agent that dispatches workers in herdr"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Control commands for the manager and scripts
    Ctl {
        #[command(subcommand)]
        cmd: Ctl,
    },
    /// The watcher process; `overseer` starts it in the background
    #[command(hide = true)]
    Watch,
}

#[derive(Subcommand)]
enum Ctl {
    /// Validate dispatch.json and show what each rule resolves to
    Dispatch {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Create a worktree and start a worker for a brief (run inside herdr)
    Spawn {
        /// Dispatch rule index or "default"
        #[arg(long)]
        rule: String,
        #[arg(long, default_value = "ship", value_parser = ["ship", "scout"])]
        shape: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        brief: PathBuf,
        /// Skip the validator even if the repo is set up for no-mistakes
        #[arg(long)]
        no_validate: bool,
    },
    /// Worker status report (task and state come from env)
    Report { verb: String, msg: String },
    /// Show all tasks reconciled against herdr
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Unacknowledged worker events
    Wakes {
        /// Include acknowledged ones
        #[arg(long)]
        all: bool,
    },
    /// Mark wakes handled
    Ack {
        #[arg(required = true)]
        seqs: Vec<String>,
    },
    /// Record a question put to the user
    Ask {
        /// Task id or name the question is about
        #[arg(long)]
        task: Option<String>,
        question: String,
    },
    /// Open decisions as JSON
    Decisions {
        /// Include answered ones
        #[arg(long)]
        all: bool,
    },
    /// Close a decision with the user's answer
    Answer { id: i64, answer: String },
    /// Quiet mode: only urgent wakes interrupt the manager
    Quiet {
        #[arg(value_parser = ["on", "off", "status"])]
        mode: String,
    },
    /// Tail of a worker's pane (id or name)
    Read {
        task: String,
        #[arg(long, default_value_t = 80)]
        lines: u32,
    },
    /// Send text plus Enter to a task's current pane (id or name)
    Send { task: String, text: String },
    /// Claude Stop hook for workers: asks for a handoff past the context limit
    #[command(hide = true)]
    StopHook,
    /// Make the calling Claude session the manager (run inside herdr)
    AttachManager,
}

fn main() {
    let r = match Cli::parse().cmd {
        None => overseer::start::start(),
        Some(Cmd::Watch) => overseer::start::watch(),
        Some(Cmd::Ctl { cmd }) => match cmd {
            Ctl::Dispatch { path } => overseer::ctl::dispatch(path),
            Ctl::Spawn {
                rule,
                shape,
                name,
                brief,
                no_validate,
            } => overseer::ctl::spawn(overseer::ctl::SpawnArgs {
                rule,
                shape,
                name,
                brief,
                no_validate,
            }),
            Ctl::Report { verb, msg } => overseer::ctl::report(&verb, &msg),
            Ctl::List { json } => overseer::ctl::list(json),
            Ctl::Wakes { all } => overseer::ctl::wakes(all),
            Ctl::Ack { seqs } => overseer::ctl::ack(&seqs),
            Ctl::Ask { task, question } => overseer::ctl::ask(task.as_deref(), &question),
            Ctl::Decisions { all } => overseer::ctl::decisions(all),
            Ctl::Answer { id, answer } => overseer::ctl::answer(id, &answer),
            Ctl::Quiet { mode } => overseer::ctl::quiet(&mode),
            Ctl::Read { task, lines } => overseer::ctl::read(&task, lines),
            Ctl::Send { task, text } => overseer::ctl::send(&task, &text),
            Ctl::StopHook => overseer::ctl::stop_hook(),
            Ctl::AttachManager => overseer::start::attach_manager(),
        },
    };
    if let Err(e) = r {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
