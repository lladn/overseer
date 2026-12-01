//! Parse, validate and resolve firstmate-compatible dispatch.json.

use crate::config::Config;
use crate::harness::{self, Launch};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Profile {
    pub harness: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub auth: Option<String>,
    pub api_key_helper: Option<String>,
}

#[derive(Debug)]
pub struct Rule {
    pub when: String,
    pub uses: Vec<Profile>,
    pub why: Option<String>,
}

#[derive(Debug)]
pub struct Dispatch {
    pub preferred_provider: Option<String>,
    pub shared_quota: bool,
    pub rules: Vec<Rule>,
    pub default: Vec<Profile>,
    pub validator: Option<Vec<Profile>>,
}

#[derive(Debug, Clone, Copy)]
pub enum Target {
    Rule(usize),
    Default,
}

pub struct Resolved {
    pub profile: Profile,
    pub launch: Launch,
}

const TOP: &[&str] = &[
    "$schema",
    "preferred_provider",
    "shared_quota",
    "rules",
    "default",
    "validator",
];
const RULE: &[&str] = &["when", "use", "why", "approval", "min_confidence", "floor"];
const PROFILE: &[&str] = &[
    "harness",
    "model",
    "effort",
    "provider",
    "auth",
    "api_key_helper",
    "quota_scope",
    "floor",
];

fn object<'a>(v: &'a Value, loc: &str) -> Result<&'a Map<String, Value>> {
    v.as_object()
        .with_context(|| format!("{loc}: expected an object"))
}

fn string(m: &Map<String, Value>, key: &str, loc: &str) -> Result<Option<String>> {
    match m.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => bail!("{loc}.{key}: expected a string"),
    }
}

fn unknown(m: &Map<String, Value>, known: &[&str], loc: &str, w: &mut Vec<String>) {
    for k in m.keys().filter(|k| !known.contains(&k.as_str())) {
        w.push(format!("{loc}: unknown key {k:?}"));
    }
}

fn inert(m: &Map<String, Value>, keys: &[&str], loc: &str, w: &mut Vec<String>) {
    for k in keys.iter().filter(|k| m.contains_key(**k)) {
        w.push(format!("{loc}.{k}: not supported in v1, ignored"));
    }
}

fn profile(v: &Value, loc: &str, w: &mut Vec<String>) -> Result<Profile> {
    let m = object(v, loc)?;
    unknown(m, PROFILE, loc, w);
    inert(m, &["quota_scope", "floor"], loc, w);
    let Some(h) = string(m, "harness", loc)? else {
        bail!("{loc}: missing \"harness\"");
    };
    if !harness::known(&h) {
        bail!("{loc}: unknown harness {h:?}");
    }
    let auth = string(m, "auth", loc)?;
    if let Some(a) = auth
        .as_deref()
        .filter(|a| !matches!(*a, "subscription" | "api"))
    {
        bail!("{loc}.auth: expected \"subscription\" or \"api\", got {a:?}");
    }
    let api_key_helper = string(m, "api_key_helper", loc)?;
    if api_key_helper.is_some() && auth.as_deref() != Some("api") {
        bail!("{loc}.api_key_helper: only valid with auth \"api\"");
    }
    Ok(Profile {
        harness: h,
        model: string(m, "model", loc)?,
        effort: string(m, "effort", loc)?,
        provider: string(m, "provider", loc)?,
        auth,
        api_key_helper,
    })
}

/// One profile object or a non-empty array of them.
fn profiles(v: &Value, loc: &str, w: &mut Vec<String>) -> Result<Vec<Profile>> {
    let Value::Array(a) = v else {
        return Ok(vec![profile(v, loc, w)?]);
    };
    if a.is_empty() {
        bail!("{loc}: array must not be empty");
    }
    (a.iter().enumerate())
        .map(|(i, p)| profile(p, &format!("{loc}[{i}]"), w))
        .collect()
}

fn valid_provider(s: &str) -> bool {
    !s.is_empty()
        && s.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

pub fn parse(json: &str) -> Result<(Dispatch, Vec<String>)> {
    let root: Value = serde_json::from_str(json).context("invalid JSON")?;
    let top = object(&root, "dispatch")?;
    let mut w = Vec::new();
    unknown(top, TOP, "dispatch", &mut w);

    let preferred_provider = string(top, "preferred_provider", "dispatch")?;
    if let Some(p) = preferred_provider.as_deref().filter(|p| !valid_provider(p)) {
        bail!("preferred_provider: invalid value {p:?}");
    }
    let shared_quota = match top.get("shared_quota") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => bail!("shared_quota: expected a boolean"),
    };
    if !shared_quota {
        w.push("quota ranking not supported, using declared order".into());
    }

    let mut rules = Vec::new();
    match top.get("rules") {
        None => {}
        Some(Value::Array(a)) => {
            for (i, r) in a.iter().enumerate() {
                let loc = format!("rules[{i}]");
                let m = object(r, &loc)?;
                unknown(m, RULE, &loc, &mut w);
                inert(m, &["approval", "min_confidence", "floor"], &loc, &mut w);
                let Some(when) = string(m, "when", &loc)? else {
                    bail!("{loc}: missing \"when\"");
                };
                let Some(u) = m.get("use") else {
                    bail!("{loc}: missing \"use\"");
                };
                rules.push(Rule {
                    when,
                    uses: profiles(u, &format!("{loc}.use"), &mut w)?,
                    why: string(m, "why", &loc)?,
                });
            }
        }
        Some(_) => bail!("rules: expected an array"),
    }
    let Some(d) = top.get("default") else {
        bail!("missing \"default\"");
    };
    let default = profiles(d, "default", &mut w)?;
    let validator = (top.get("validator"))
        .map(|v| profiles(v, "validator", &mut w))
        .transpose()?;
    let d = Dispatch {
        preferred_provider,
        shared_quota,
        rules,
        default,
        validator,
    };
    Ok((d, w))
}

pub fn load(path: &Path) -> Result<(Dispatch, Vec<String>)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| path.display().to_string())
}

/// Project file wins entirely over the global one, no merge.
pub fn find(cfg: &Config) -> Result<PathBuf> {
    if let Some(p) = &cfg.dispatch.path {
        return Ok(p.clone());
    }
    let mut tried = vec![PathBuf::from("dispatch.json")];
    if let Some(h) = std::env::var_os("HOME") {
        tried.push(PathBuf::from(h).join(".config/overseer/dispatch.json"));
    }
    if let Some(p) = tried.iter().find(|p| p.is_file()) {
        return Ok(p.clone());
    }
    let list: Vec<_> = tried.iter().map(|p| p.display().to_string()).collect();
    bail!(
        "no dispatch.json found, tried {}; create one or set dispatch.path in config.toml",
        list.join(", ")
    )
}

impl Dispatch {
    pub fn resolve(&self, t: Target, installed: impl Fn(&str) -> bool) -> Result<Resolved> {
        let (name, all) = match t {
            Target::Default => ("default".to_string(), &self.default),
            Target::Rule(i) => {
                let r = self.rules.get(i).with_context(|| format!("no rule {i}"))?;
                (format!("rule {i}"), &r.uses)
            }
        };
        let mut cands: Vec<&Profile> = all.iter().collect();
        if let Some(pp) = &self.preferred_provider
            && cands.iter().any(|p| p.provider.as_ref() == Some(pp))
        {
            cands.retain(|p| p.provider.as_ref() == Some(pp));
        }
        let Some(p) = cands.iter().find(|p| installed(&p.harness)) else {
            let tried: Vec<_> = cands.iter().map(|p| p.harness.as_str()).collect();
            bail!(
                "no installed harness for {name}: tried {}",
                tried.join(", ")
            );
        };
        Ok(Resolved {
            launch: harness::launch(p)?,
            profile: (*p).clone(),
        })
    }
}
