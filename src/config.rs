//! `~/.config/overseer/config.toml`. Missing file means defaults.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub herdr: Herdr,
    pub manager: Manager,
    pub dispatch: DispatchCfg,
    pub limits: Limits,
    pub ui: Ui,
    pub cleanup: Cleanup,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Herdr {
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manager {
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub system_prompt: Option<String>,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            harness: "claude".into(),
            model: "claude-sonnet-5-5".into(),
            effort: "high".into(),
            system_prompt: None,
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
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_workers: 4,
            task_timeout_s: 1800,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    pub theme: String,
    pub keys: String,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            keys: "vim".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cleanup {
    pub close_done_panes: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            close_done_panes: true,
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
    toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))
}
