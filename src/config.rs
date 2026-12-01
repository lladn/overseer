//! `~/.config/overseer/config.toml`. Missing file means defaults.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub manager: Manager,
    pub dispatch: DispatchCfg,
    pub limits: Limits,
    pub cleanup: Cleanup,
    pub validation: Validation,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manager {
    pub harness: String,
    pub model: String,
    pub effort: String,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            harness: "claude".into(),
            model: "claude-opus-5-5".into(),
            effort: "medium".into(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DispatchCfg {
    pub path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_workers: u32,
    pub task_timeout_s: u64,
    /// Context tokens at which a claude worker hands off to a fresh agent.
    pub context_tokens: u64,
    /// Relays per task before it goes to needs-decision.
    pub max_relays: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_workers: 4,
            task_timeout_s: 1800,
            context_tokens: 100_000,
            max_relays: 3,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cleanup {
    pub close_done_panes: bool,
    /// Seconds between merge checks of shipped tasks.
    pub merge_poll_s: u64,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            close_done_panes: true,
            merge_poll_s: 300,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Validation {
    /// "no-mistakes" or "none"
    pub tool: String,
}

impl Default for Validation {
    fn default() -> Self {
        Self {
            tool: "no-mistakes".into(),
        }
    }
}

pub fn path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".config/overseer/config.toml"))
}

pub fn load() -> Result<Config> {
    let Some(p) = path().filter(|p| p.exists()) else {
        return Ok(Config::default());
    };
    let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
    if !matches!(cfg.validation.tool.as_str(), "no-mistakes" | "none") {
        bail!(
            "{}: validation.tool {:?}: use \"no-mistakes\" or \"none\"",
            p.display(),
            cfg.validation.tool
        );
    }
    Ok(cfg)
}
