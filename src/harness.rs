//! Harness adapter table: harness name to herdr `--kind` plus launch args for model and effort.

use crate::dispatch::Profile;
use anyhow::{Result, bail};
use serde_json::{Value, json};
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

/// Run `command` as a claude Stop hook through `--settings`. Merges into an existing
/// `--settings` JSON (auth), since claude takes one.
pub fn add_stop_hook(args: &mut Vec<String>, command: &str) {
    let hooks = json!({"Stop": [{"hooks": [{"type": "command", "command": command}]}]});
    match args.iter().position(|a| a == "--settings") {
        Some(i) if i + 1 < args.len() => {
            let mut v: Value = serde_json::from_str(&args[i + 1]).unwrap_or_default();
            v["hooks"] = hooks;
            args[i + 1] = v.to_string();
        }
        _ => args.extend(["--settings".into(), json!({"hooks": hooks}).to_string()]),
    }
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

    #[test]
    fn stop_hook_merges_into_the_auth_settings() {
        let mut args = vec![
            "--settings".to_string(),
            r#"{"forceLoginMethod":"claudeai"}"#.to_string(),
            "--model".to_string(),
            "m".to_string(),
        ];
        add_stop_hook(&mut args, "ov ctl stop-hook");
        assert_eq!(args.iter().filter(|a| *a == "--settings").count(), 1);
        let v: Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(v["forceLoginMethod"], "claudeai");
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "ov ctl stop-hook"
        );
        assert_eq!(args[2..], ["--model", "m"]);
    }

    #[test]
    fn stop_hook_adds_settings_when_there_are_none() {
        let mut args = vec!["--model".to_string(), "m".to_string()];
        add_stop_hook(&mut args, "ov ctl stop-hook");
        let v: Value = serde_json::from_str(&args[3]).unwrap();
        assert_eq!(
            (args[2].as_str(), v.as_object().unwrap().len()),
            ("--settings", 1)
        );
    }

    #[test]
    fn attribution_auth_and_stop_hook_coexist() {
        let mut l = launch(&Profile {
            harness: "claude".into(),
            model: None,
            effort: None,
            provider: None,
            auth: Some("subscription".into()),
            api_key_helper: None,
        })
        .unwrap();
        add_stop_hook(&mut l.args, "ov ctl stop-hook");
        assert_eq!(l.args.iter().filter(|a| *a == "--settings").count(), 1);
        let i = l.args.iter().position(|a| a == "--settings").unwrap();
        let v: Value = serde_json::from_str(&l.args[i + 1]).unwrap();
        assert_eq!(v["attribution"], json!({"commit": "", "pr": ""}));
        assert_eq!(v["includeCoAuthoredBy"], json!(false));
        assert_eq!(v["forceLoginMethod"], "claudeai");
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "ov ctl stop-hook"
        );
    }
}
