use overseer::dispatch::{Target, parse};

const FIXTURE: &str = include_str!("fixtures/crew-dispatch.json");

fn all(_: &str) -> bool {
    true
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
        assert_eq!(r.launch.args, ["--model", m, "--effort", e]);
    }
    let r = d.resolve(Target::Default, all).unwrap();
    assert_eq!(r.profile.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(
        r.launch.args,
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
    assert_eq!(l.args, ["--model", "m"]);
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
