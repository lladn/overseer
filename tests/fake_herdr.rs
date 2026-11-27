//! Tiny fake herdr socket server with canned replies; records every request.
#![allow(dead_code)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub struct Fake {
    pub sock: PathBuf,
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// agent_status that agent.get reports (default "idle").
    pub status: Arc<Mutex<String>>,
}

impl Fake {
    /// `has_tab`: tab.list includes an "agents" tab. `agent_panes`: pane ids agent.list reports.
    pub fn start(dir: &Path, has_tab: bool, agent_panes: &[&str]) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let sock = dir.join(format!("h{}.sock", N.fetch_add(1, Ordering::Relaxed)));
        let listener = UnixListener::bind(&sock).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let status = Arc::new(Mutex::new("idle".to_string()));
        let st = status.clone();
        let agents: Vec<Value> = (agent_panes.iter())
            .map(|p| json!({"pane_id": p, "workspace_id": "w1", "tab_id": "w1:t2", "agent_status": "idle"}))
            .collect();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let mut s = s.unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let tabs = if has_tab {
                    json!([{"tab_id": "w1:t2", "label": "agents"}])
                } else {
                    json!([])
                };
                let result = match req["method"].as_str().unwrap() {
                    "tab.list" => json!({"tabs": tabs}),
                    "tab.create" => {
                        json!({"tab": {"tab_id": "w1:t2"}, "root_pane": {"pane_id": "w1:p2"}})
                    }
                    "pane.list" => json!({"panes": [
                        {"pane_id": "w1:p1", "tab_id": "w1:t1"},
                        {"pane_id": "w1:p2", "tab_id": "w1:t2"},
                        {"pane_id": "w1:p3", "tab_id": "w1:t2"}]}),
                    "pane.split" => json!({"pane": {"pane_id": "w1:p9"}}),
                    "agent.start" | "agent.prompt" | "pane.close" | "agent.focus" => json!({}),
                    "agent.get" => {
                        let s = st.lock().unwrap().clone();
                        json!({"agent": {"agent_status": s, "interactive_ready": true}})
                    }
                    "agent.list" => json!({"agents": agents}),
                    m => {
                        log.lock().unwrap().push(req.clone());
                        let e = json!({"id": "1", "error": {"code": "unknown", "message": m}});
                        writeln!(s, "{e}").unwrap();
                        continue;
                    }
                };
                log.lock().unwrap().push(req);
                writeln!(s, "{}", json!({"id": "1", "result": result})).unwrap();
            }
        });
        Self {
            sock,
            requests,
            status,
        }
    }

    /// Recorded requests for one method.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        let r = self.requests.lock().unwrap();
        (r.iter())
            .filter(|r| r["method"] == method)
            .map(|r| r["params"].clone())
            .collect()
    }
}

#[test]
fn smoke() {
    let dir = std::env::temp_dir().join(format!("overseer-fake-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = Fake::start(&dir, false, &["w1:p2"]);
    let c = overseer::herdr::Client::new(&f.sock);
    assert_eq!(c.agents().unwrap()[0].pane_id, "w1:p2");
    assert!(c.call("nope", json!({})).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}
