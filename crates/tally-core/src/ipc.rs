use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Request {
        Request {
            id,
            method: method.into(),
            params,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Response {
        Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: impl Into<String>) -> Response {
        Response {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
        }
    }
}

pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_RUNTIME_DIR") {
        return PathBuf::from(dir).join("ipc.sock");
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir).join("tally/ipc.sock");
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/tally-{uid}/ipc.sock"))
}

pub fn connect() -> Result<UnixStream> {
    let path = socket_path();
    UnixStream::connect(&path).with_context(|| format!("Tally is not running ({})", path.display()))
}

pub fn send_request(request: &Request, timeout: Duration) -> Result<Response> {
    let mut stream = connect()?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_line(&mut stream, request)?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        bail!("Tally closed the connection");
    }
    serde_json::from_str(&line).context("reading Tally's reply")
}

pub fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut text = serde_json::to_string(value)?;
    text.push('\n');
    stream.write_all(text.as_bytes())?;
    stream.flush()?;
    Ok(())
}

pub fn read_line(stream: &UnixStream) -> Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        bail!("connection closed");
    }
    Ok(serde_json::from_str(&line)?)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Target {
    pub window: Option<u64>,
}

impl Default for Target {
    fn default() -> Self {
        Target { window: None }
    }
}

pub fn action_params(action: &str, args: Value) -> Value {
    serde_json::json!({ "action": action, "args": args })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_round_trips() {
        let response = Response::ok(4, serde_json::json!({ "ok": true }));
        let text = serde_json::to_string(&response).unwrap();
        let back: Response = serde_json::from_str(&text).unwrap();
        assert!(back.ok);
        assert_eq!(back.id, 4);
    }
}
