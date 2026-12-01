use overseer::dispatch::{Target, parse};

const FIXTURE: &str = include_str!("fixtures/crew-dispatch.json");

fn all(_: &str) -> bool {
    true
}

/// Launch args minus the always-on attribution-off `--settings` pair.
fn bare(args: &[String]) -> Vec<String> {
    let mut v = args.to_vec();
    if let Some(i) = v.iter().position(|a| a == "--settings") {
        let j: serde_json::Value = serde_json::from_str(&v[i + 1]).unwrap();
        assert_eq!(
            j["attribution"],
            serde_json::json!({"commit": "", "pr": ""})
        );
        v.drain(i..i + 2);
    }
    v
}

#[test]
fn fixture_resolves() {
    let (d, w) = parse(FIXTURE).unwrap();
    assert!(w.is_empty(), "{w:?}");
    let want = [
        ("claude-haiku-5-5", "medium"),
        ("claude-sonnet-5-5", "high"),
        ("claude-sonnet-5-5", "medium"),
    ];
    for (i, (m, e)) in want.iter().enumerate() {
        let r = d.resolve(Target::Rule(i), all).unwrap();
        assert_eq!(r.launch.kind, "claude");
        assert_eq!(bare(&r.launch.args), ["--model", m, "--effort", e]);
    }
    let r = d.resolve(Target::Default, all).unwrap();
    assert_eq!(r.profile.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(
        bare(&r.launch.args),
        ["--model", "claude-sonnet-5-5", "--effort", "medium"]
    );
    assert!(d.resolve(Target::Rule(3), all).is_err());
}

const ARR: &str = r#"{"shared_quota":true,"default":[{"harness":"codex","model":"m"},{"harness":"grok","model":"g"}]}"#;

#[test]
fn array_skips_uninstalled() {
    let d = parse(ARR).unwrap().0;
    let r = d.resolve(Target::Default, |h| h == "grok").unwrap();
    assert_eq!(r.launch.kind, "grok");
}

#[test]
fn none_installed_errors() {
    let d = parse(ARR).unwrap().0;
    let e = d.resolve(Target::Default, |_| false).err().unwrap();
    assert_eq!(
        e.to_string(),
        "no installed harness for default: tried codex, grok"
    );
}

#[test]
fn preferred_provider_narrows() {
    let j = r#"{"shared_quota":true,"preferred_provider":"acme-ai","default":[
        {"harness":"codex","provider":"other"},{"harness":"grok","provider":"acme-ai"}]}"#;
    let r = parse(j).unwrap().0.resolve(Target::Default, all).unwrap();
    assert_eq!(r.launch.kind, "grok");
    assert!(parse(&j.replace("\"acme-ai\",", "\"Bad_Name\",")).is_err());
}

#[test]
fn effort_mapping() {
    let one = |h, e| {
        let j = format!(
            r#"{{"shared_quota":true,"default":{{"harness":"{h}","model":"m","effort":"{e}"}}}}"#
        );
        let d = parse(&j).unwrap().0;
        d.resolve(Target::Default, all).unwrap().launch
    };
    let l = one("claude", "ultra");
    assert_eq!(bare(&l.args), ["--model", "m"]);
    assert_eq!(l.warnings.len(), 1);
    assert_eq!(one("grok", "xhigh").args, ["--model", "m"]);
    assert_eq!(
        one("grok", "high").args,
        ["--model", "m", "--reasoning-effort", "high"]
    );
    assert_eq!(one("pi", "max").args, ["--model", "m", "--thinking", "max"]);
    assert_eq!(
        one("codex", "xhigh").args,
        ["--model", "m", "-c", "model_reasoning_effort=\"xhigh\""]
    );
}

#[test]
fn errors_are_located() {
    let c = r#"{"harness":"claude"}"#;
    let j = format!(
        r#"{{"rules":[{{"when":"a","use":{c}}},{{"when":"b","use":{c}}},{{"when":"c","use":[{{"harness":"foo"}}]}}],"default":{c}}}"#
    );
    let e = parse(&j).err().unwrap().to_string();
    assert_eq!(e, "rules[2].use[0]: unknown harness \"foo\"");
    let e = parse(r#"{"rules":[]}"#).err().unwrap().to_string();
    assert!(e.contains("default"));
    assert!(parse(r#"{"default":[]}"#).is_err());
    assert!(parse(r#"{"default":{}}"#).is_err());
    assert!(parse(&format!(r#"{{"default":{c},"rules":[{{"use":{c}}}]}}"#)).is_err());
    assert!(parse(&format!(r#"{{"default":{c},"shared_quota":"yes"}}"#)).is_err());
    assert!(parse("nope").is_err());
}

#[test]
fn warnings() {
    let j = r#"{"shared_quota":true,"extra":1,"default":{"harness":"claude","quota_scope":"x"},
        "rules":[{"when":"a","use":{"harness":"claude"},"approval":"captain"}]}"#;
    let w = parse(j).unwrap().1.join("\n");
    assert!(w.contains("unknown key \"extra\""));
    assert!(w.contains("rules[0].approval"));
    assert!(w.contains("default.quota_scope"));
    let w = parse(r#"{"default":{"harness":"claude"}}"#).unwrap().1;
    assert_eq!(w, ["quota ranking not supported, using declared order"]);
}

#[test]
fn schema_is_json() {
    let s = include_str!("../dispatch.schema.json");
    serde_json::from_str::<serde_json::Value>(s).unwrap();
}

#[test]
fn auth_modes() {
    let one = |h, extra: &str| {
        let j = format!(r#"{{"shared_quota":true,"default":{{"harness":"{h}"{extra}}}}}"#);
        parse(&j)
    };
    let l = |extra| {
        let d = one("claude", extra).unwrap().0;
        d.resolve(Target::Default, all).unwrap().launch
    };
    assert!(bare(&l("").args).is_empty());
    let sub = l(r#","auth":"subscription""#).args;
    assert_eq!(sub[0], "--settings");
    let v: serde_json::Value = serde_json::from_str(&sub[1]).unwrap();
    assert_eq!(v["forceLoginMethod"], "claudeai");
    assert!(bare(&l(r#","auth":"api""#).args).is_empty());
    let cmd = r#"security find-generic-password -a $USER -s "k" -w"#;
    let extra = serde_json::json!({"auth": "api", "api_key_helper": cmd}).to_string();
    let extra = format!(",{}", &extra[1..extra.len() - 1]);
    let args = l(&extra).args;
    assert_eq!(args[0], "--settings");
    let v: serde_json::Value = serde_json::from_str(&args[1]).unwrap();
    assert_eq!(v["apiKeyHelper"], cmd);
    assert!(!args[1].contains('\n'));

    assert!(one("claude", r#","auth":"bogus""#).is_err());
    assert!(one("claude", r#","api_key_helper":"x""#).is_err());
    assert!(one("claude", r#","auth":"subscription","api_key_helper":"x""#).is_err());
    let d = one("codex", r#","auth":"api""#).unwrap().0;
    let w = d.resolve(Target::Default, all).unwrap().launch;
    assert!(w.args.is_empty());
    assert_eq!(w.warnings, ["auth ignored for codex"]);
}

#[test]
fn example_parses() {
    let (d, w) = parse(include_str!("../examples/dispatch.json")).unwrap();
    assert_eq!(w, ["quota ranking not supported, using declared order"]);
    assert_eq!(d.default[0].auth.as_deref(), Some("api"));
}
