use overseer::herdr::Client;
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let c = Client::from_env()?;
    let pong = c.ping()?;
    println!("herdr {} protocol {}", pong.version, pong.protocol);
    let agents = c.agents()?;
    println!("{:<10} {:<10} {:<10} CWD", "PANE", "AGENT", "STATUS");
    for a in &agents {
        println!(
            "{:<10} {:<10} {:<10} {}",
            a.pane_id,
            a.agent.as_deref().unwrap_or("-"),
            a.agent_status,
            a.cwd.as_deref().unwrap_or("-")
        );
    }
    let mut subs: Vec<_> = [
        "pane.created",
        "pane.closed",
        "pane.exited",
        "pane.agent_detected",
    ]
    .iter()
    .map(|t| json!({"type": t}))
    .collect();
    subs.extend(
        agents
            .iter()
            .map(|a| json!({"type": "pane.agent_status_changed", "pane_id": a.pane_id})),
    );
    println!(
        "streaming events for {} agent panes (Ctrl-C to stop)",
        agents.len()
    );
    for ev in c.subscribe(subs)? {
        let ev = ev?;
        println!("{} {}", ev.event, ev.data);
    }
    Ok(())
}
