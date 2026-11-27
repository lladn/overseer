use clap::Parser;

#[derive(Parser)]
#[command(
    version,
    about = "Talk to one manager agent that dispatches workers in herdr"
)]
struct Cli {}

fn main() {
    Cli::parse();
    eprintln!("overseer: nothing to run yet (phase P0)");
}
