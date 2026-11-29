//! Blocking client for the herdr unix socket (newline-delimited JSON, one request per connection).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub const MIN_PROTOCOL: u32 = 22;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
pub struct Pong {
    pub version: String,
    pub protocol: u32,
}

#[derive(Debug, Deserialize)]
pub struct Agent {
    pub pane_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub agent: Option<String>,
    pub agent_status: String,
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Event {
    pub event: String,
    pub data: Value,
}

#[derive(Clone)]
pub struct Client {
    path: PathBuf,
}

pub struct Events {
    reader: BufReader<UnixStream>,
}

impl Client {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn from_env() -> Result<Self> {
        if let Some(p) = std::env::var_os("HERDR_SOCKET_PATH") {
            return Ok(Self::new(p));
        }
        let home = std::env::var_os("HOME").context("neither HERDR_SOCKET_PATH nor HOME is set")?;
        Ok(Self::new(
            PathBuf::from(home).join(".config/herdr/herdr.sock"),
        ))
    }

    /// Fresh connection with the request already written.
    /// The timeout is set before writing: macOS rejects it with EINVAL once the peer has replied and closed.
    fn open(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<BufReader<UnixStream>> {
        let mut stream = UnixStream::connect(&self.path).with_context(|| {
            format!(
                "cannot connect to {}: is herdr running?",
                self.path.display()
            )
        })?;
        stream.set_read_timeout(timeout)?;
        let req = json!({"id": "1", "method": method, "params": params});
        writeln!(stream, "{req}").with_context(|| format!("herdr {method}: write failed"))?;
        Ok(BufReader::new(stream))
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut reader = self.open(method, params, Some(CALL_TIMEOUT))?;
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .with_context(|| format!("herdr {method}: no reply"))?;
        parse_reply(method, &line)
    }

    pub fn ping(&self) -> Result<Pong> {
        let pong: Pong = serde_json::from_value(self.call("ping", json!({}))?)?;
        check_protocol(pong.protocol)?;
        Ok(pong)
    }

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let mut result = self.call("agent.list", json!({}))?;
        Ok(serde_json::from_value(result["agents"].take())?)
    }

    pub fn subscribe(&self, subscriptions: Vec<Value>) -> Result<Events> {
        let mut reader = self.open(
            "events.subscribe",
            json!({"subscriptions": subscriptions}),
            None,
        )?;
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .context("herdr events.subscribe: no ack")?;
        let result = parse_reply("events.subscribe", &line)?;
        if result["type"] != "subscription_started" {
            bail!("herdr events.subscribe: unexpected ack: {}", line.trim());
        }
        Ok(Events { reader })
    }
}

/// An error reply from herdr; `code` is its machine-readable error code.
#[derive(Debug)]
pub struct ApiError {
    pub method: String,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "herdr {}: {}: {}", self.method, self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

/// True if `e` is a herdr error reply with this code.
pub fn has_code(e: &anyhow::Error, code: &str) -> bool {
    e.downcast_ref::<ApiError>().is_some_and(|a| a.code == code)
}

fn parse_reply(method: &str, line: &str) -> Result<Value> {
    let mut v: Value = serde_json::from_str(line)
        .with_context(|| format!("herdr {method}: bad reply: {}", line.trim()))?;
    if let Some(e) = v.get("error") {
        return Err(ApiError {
            method: method.into(),
            code: e["code"].as_str().unwrap_or("?").into(),
            message: e["message"].as_str().unwrap_or("?").into(),
        }
        .into());
    }
    Ok(v["result"].take())
}

impl Events {
    /// A handle to `shutdown` so the thread blocked in `next` ends.
    pub fn closer(&self) -> Result<UnixStream> {
        Ok(self.reader.get_ref().try_clone()?)
    }
}

impl Iterator for Events {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).map_err(Into::into)),
            Err(e) => Some(Err(e.into())),
        }
    }
}

pub fn check_protocol(found: u32) -> Result<()> {
    if found < MIN_PROTOCOL {
        bail!("herdr protocol {found} is older than {MIN_PROTOCOL}; run `herdr update`");
    }
    if found > MIN_PROTOCOL {
        eprintln!("warning: herdr protocol {found} is newer than tested {MIN_PROTOCOL}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn protocol_check() {
        assert!(check_protocol(21).is_err());
        assert!(check_protocol(22).is_ok());
        assert!(check_protocol(23).is_ok());
    }

    /// Serve one canned line on a fresh socket; returns a client pointed at it.
    fn fake(name: &str, canned: &'static str) -> (Client, PathBuf, std::thread::JoinHandle<()>) {
        let path =
            std::env::temp_dir().join(format!("overseer-{}-{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut req)
                .unwrap();
            writeln!(s, "{canned}").unwrap();
        });
        (Client::new(&path), path, h)
    }

    #[test]
    fn ping_ok() {
        let (c, path, h) = fake(
            "ping_ok",
            r#"{"id":"1","result":{"type":"pong","version":"0.9.5","protocol":22}}"#,
        );
        let pong = c.ping().unwrap();
        assert_eq!((pong.version.as_str(), pong.protocol), ("0.9.5", 22));
        h.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn call_error() {
        let (c, path, h) = fake(
            "call_error",
            r#"{"id":"1","error":{"code":"invalid_request","message":"nope"}}"#,
        );
        let err = c.call("x", json!({})).unwrap_err();
        assert!(err.to_string().contains("invalid_request"), "{err}");
        assert!(has_code(&err, "invalid_request") && !has_code(&err, "other"));
        h.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
