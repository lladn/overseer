//! `overseer ctl` subcommands.

use crate::dispatch::{self, Target};
use crate::{config, harness};
use anyhow::{Result, bail};
use std::path::PathBuf;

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
        .map(|(i, r)| (format!("rule {i}"), Target::Rule(i), r.why.as_deref()))
        .chain([("default".to_string(), Target::Default, None)]);
    let mut failed = 0;
    for (name, t, why) in rows {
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
    }
    if failed > 0 {
        bail!("{failed} target(s) did not resolve");
    }
    Ok(())
}
