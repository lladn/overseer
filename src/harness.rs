//! Harness adapter table: harness name to herdr `--kind` plus launch args for model and effort.

use crate::dispatch::Profile;
use anyhow::{Result, bail};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

pub struct Launch {
    pub kind: &'static str,
    pub args: Vec<String>,
    pub warnings: Vec<String>,
}

const FULL: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const GROK: &[&str] = &["low", "medium", "high"];

pub fn known(harness: &str) -> bool {
    matches!(harness, "claude" | "codex" | "pi" | "grok")
}

pub fn launch(p: &Profile) -> Result<Launch> {
    let (kind, efforts): (&'static str, &[&str]) = match p.harness.as_str() {
        "claude" => ("claude", FULL),
        "codex" => ("codex", FULL),
        "pi" => ("pi", FULL),
        "grok" => ("grok", GROK),
        h => bail!("unknown harness {h:?}"),
    };
    let mut args = Vec::new();
    let mut warnings = Vec::new();
    if let Some(m) = &p.model {
        args.extend(["--model".to_string(), m.clone()]);
    }
    if let Some(e) = &p.effort {
        if !efforts.contains(&e.as_str()) {
            warnings.push(format!("{kind}: effort {e:?} not supported, dropped"));
        } else if kind == "codex" {
            args.extend(["-c".to_string(), format!("model_reasoning_effort=\"{e}\"")]);
        } else {
            let flag = match kind {
                "pi" => "--thinking",
                "grok" => "--reasoning-effort",
                _ => "--effort",
            };
            args.extend([flag.to_string(), e.clone()]);
        }
    }
    // one --settings object so a later hook merge stays a single flag
    let mut settings = if kind == "claude" {
        json!({"attribution": {"commit": "", "pr": ""}, "includeCoAuthoredBy": false})
    } else {
        json!({})
    };
    if let Some(a) = &p.auth {
        match (kind, a.as_str(), &p.api_key_helper) {
            ("claude", "subscription", _) => {
                // an env key beats forceLoginMethod and would bill the API
                for v in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
                    if std::env::var_os(v).is_some() {
                        warnings.push(format!(
                            "claude: {v} is set and overrides subscription auth"
                        ));
                    }
                }
                settings["forceLoginMethod"] = json!("claudeai");
            }
            ("claude", _, Some(h)) => settings["apiKeyHelper"] = json!(h),
            ("claude", ..) => {}
            _ => warnings.push(format!("auth ignored for {kind}")),
        }
    }
    if kind == "claude" {
        args.extend(["--settings".to_string(), settings.to_string()]);
    }
    Ok(Launch {
        kind,
        args,
        warnings,
    })
}

pub fn installed(harness: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| {
        std::fs::metadata(d.join(harness))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_settings(auth: Option<&str>) -> serde_json::Value {
        let l = launch(&Profile {
            harness: "claude".into(),
            model: None,
            effort: None,
            provider: None,
            auth: auth.map(String::from),
            api_key_helper: None,
        })
        .unwrap();
        let i = l.args.iter().position(|a| a == "--settings").unwrap();
        assert_eq!(l.args.iter().filter(|a| *a == "--settings").count(), 1);
        serde_json::from_str(&l.args[i + 1]).unwrap()
    }

    #[test]
    fn attribution_off_without_auth() {
        let s = claude_settings(None);
        assert_eq!(s["attribution"], json!({"commit": "", "pr": ""}));
        assert_eq!(s["includeCoAuthoredBy"], json!(false));
        assert!(s.get("forceLoginMethod").is_none());
    }

    #[test]
    fn attribution_off_with_auth() {
        let s = claude_settings(Some("subscription"));
        assert_eq!(s["attribution"], json!({"commit": "", "pr": ""}));
        assert_eq!(s["forceLoginMethod"], json!("claudeai"));
    }
}
