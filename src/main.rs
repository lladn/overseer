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
    },
    /// Worker status report (task and state come from env)
    Report { verb: String, msg: String },
    /// Show all tasks reconciled against herdr
    List,
}

fn main() {
    let r = match Cli::parse().cmd {
        None => {
            eprintln!("overseer: nothing to run yet (phase P0)");
            Ok(())
        }
        Some(Cmd::Ctl { cmd }) => match cmd {
            Ctl::Dispatch { path } => overseer::ctl::dispatch(path),
            Ctl::Spawn {
                rule,
                shape,
                name,
                brief,
            } => overseer::ctl::spawn(overseer::ctl::SpawnArgs {
                rule,
                shape,
                name,
                brief,
            }),
            Ctl::Report { verb, msg } => overseer::ctl::report(&verb, &msg),
            Ctl::List => overseer::ctl::list(),
        },
    };
    if let Err(e) = r {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
