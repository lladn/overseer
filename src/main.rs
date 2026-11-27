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
}

fn main() {
    let r = match Cli::parse().cmd {
        None => {
            eprintln!("overseer: nothing to run yet (phase P0)");
            Ok(())
        }
        Some(Cmd::Ctl {
            cmd: Ctl::Dispatch { path },
        }) => overseer::ctl::dispatch(path),
    };
    if let Err(e) = r {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
