use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MESSAGE_LIMIT: u64 = 64 << 20;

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
    if let Some(dir) = crate::xdg::runtime_dir() {
        return dir.join("tally/ipc.sock");
    }
    let uid = rustix::process::getuid().as_raw();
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
    let mut bytes = Vec::new();
    read_message(&mut BufReader::new(stream), &mut bytes)?;
    if bytes.trim_ascii().is_empty() {
        bail!("Tally closed the connection");
    }
    serde_json::from_slice(&bytes).context("reading Tally's reply")
}

pub fn write_line(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut text = serde_json::to_string(value)?;
    text.push('\n');
    stream.write_all(text.as_bytes())?;
    stream.flush()?;
    Ok(())
}

pub fn read_message(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> std::io::Result<()> {
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return Ok(());
        }
        let end = chunk.iter().position(|byte| *byte == b'\n');
        let take = end.map_or(chunk.len(), |at| at + 1);
        if bytes.len() + take > MESSAGE_LIMIT as usize {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "message is too large",
            ));
        }
        bytes.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if end.is_some() {
            return Ok(());
        }
    }
}

pub fn read_line(stream: &UnixStream) -> Result<Request> {
    let mut bytes = Vec::new();
    read_message(&mut BufReader::new(stream.try_clone()?), &mut bytes)?;
    let line =
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("request is not valid text"))?;
    if line.trim().is_empty() {
        bail!("connection closed");
    }
    Ok(serde_json::from_str(&line)?)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Target {
    pub window: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_split_by_a_read_timeout_arrives_whole() {
        let (mut left, right) = UnixStream::pair().unwrap();
        right
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let mut reader = BufReader::new(right);
        let mut bytes = Vec::new();
        left.write_all(b"first ").unwrap();
        assert!(read_message(&mut reader, &mut bytes).is_err());
        left.write_all(b"second\n").unwrap();
        read_message(&mut reader, &mut bytes).unwrap();
        assert_eq!(bytes, b"first second\n");
    }

    #[test]
    fn oversized_and_malformed_requests_are_refused() {
        let (mut left, right) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let chunk = vec![b'a'; 4096];
            let total = (MESSAGE_LIMIT as usize) + 8192;
            let mut written = 0;
            while written < total {
                let take = chunk.len().min(total - written);
                if left.write_all(&chunk[..take]).is_err() {
                    break;
                }
                written += take;
            }
            let _ = left.shutdown(std::net::Shutdown::Both);
        });
        let error = read_line(&right).unwrap_err();
        drop(right);
        writer.join().unwrap();
        assert!(error.to_string().contains("too large"), "{error}");

        let (mut left, right) = UnixStream::pair().unwrap();
        left.write_all(b"not json\n").unwrap();
        left.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(read_line(&right).is_err());

        let (mut left, right) = UnixStream::pair().unwrap();
        left.write_all(b"\xff\n").unwrap();
        left.shutdown(std::net::Shutdown::Write).unwrap();
        let error = read_line(&right).unwrap_err();
        assert!(error.to_string().contains("not valid text"), "{error}");
    }
}
