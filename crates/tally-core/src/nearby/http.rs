use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const STREAM_BUF: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub content_length: Option<u64>,
    pub chunked: bool,
}

#[derive(Clone, Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub content_length: Option<u64>,
    pub chunked: bool,
}

pub fn read_request_head<R: Read>(reader: &mut BufReader<R>) -> io::Result<Option<RequestHead>> {
    let mut line = String::new();
    let n = read_line_capped(reader, &mut line, MAX_HEADER_BYTES)?;
    if n == 0 {
        return Ok(None);
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP target"))?;
    let (path, query) = split_target(target);
    let headers = read_headers(reader)?;
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok());
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    Ok(Some(RequestHead {
        method,
        path,
        query,
        headers,
        content_length,
        chunked,
    }))
}

pub fn read_response_head<R: Read>(reader: &mut BufReader<R>) -> io::Result<ResponseHead> {
    let mut line = String::new();
    let n = read_line_capped(reader, &mut line, MAX_HEADER_BYTES)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed before response",
        ));
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let _version = parts.next();
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status"))?;
    let headers = read_headers(reader)?;
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok());
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    Ok(ResponseHead {
        status,
        headers,
        content_length,
        chunked,
    })
}

pub fn read_body_bytes<R: Read>(
    reader: &mut BufReader<R>,
    content_length: Option<u64>,
    chunked: bool,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let limit = max_bytes.min(MAX_BODY_BYTES);
    if chunked {
        return read_chunked_bytes(reader, limit);
    }
    if let Some(len) = content_length {
        if len as usize > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP body exceeds size limit",
            ));
        }
        let mut out = vec![0u8; len as usize];
        reader.read_exact(&mut out)?;
        return Ok(out);
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if out.len().saturating_add(n) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP body exceeds size limit",
            ));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

pub struct BodyReader<'a, R: Read> {
    reader: &'a mut BufReader<R>,
    mode: BodyMode,
}

enum BodyMode {
    Fixed(u64),
    Chunked { remaining: usize, done: bool },
    UntilEof,
}

impl<'a, R: Read> BodyReader<'a, R> {
    pub fn new(reader: &'a mut BufReader<R>, content_length: Option<u64>, chunked: bool) -> Self {
        let mode = if chunked {
            BodyMode::Chunked {
                remaining: 0,
                done: false,
            }
        } else if let Some(len) = content_length {
            BodyMode::Fixed(len)
        } else {
            BodyMode::UntilEof
        };
        Self { reader, mode }
    }
}

impl<R: Read> Read for BodyReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.mode {
            BodyMode::Fixed(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let take = (*left as usize).min(buf.len());
                let n = self.reader.read(&mut buf[..take])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated HTTP body",
                    ));
                }
                *left -= n as u64;
                Ok(n)
            }
            BodyMode::Chunked { remaining, done } => {
                if *done {
                    return Ok(0);
                }
                if *remaining == 0 {
                    let mut size_line = String::new();
                    let read = read_line_capped(self.reader, &mut size_line, 1024)?;
                    if read == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated chunked HTTP body",
                        ));
                    }
                    let hex = size_line
                        .trim_end_matches(['\r', '\n'])
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let size = usize::from_str_radix(hex, 16).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size")
                    })?;
                    if size == 0 {
                        *done = true;
                        let mut trailer = String::new();
                        loop {
                            trailer.clear();
                            let n = read_line_capped(self.reader, &mut trailer, 4096)?;
                            if n == 0 || trailer == "\r\n" || trailer == "\n" {
                                break;
                            }
                        }
                        return Ok(0);
                    }
                    *remaining = size;
                }
                let take = (*remaining).min(buf.len());
                let n = self.reader.read(&mut buf[..take])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated chunk payload",
                    ));
                }
                *remaining -= n;
                if *remaining == 0 {
                    let mut crlf = [0u8; 2];
                    self.reader.read_exact(&mut crlf)?;
                }
                Ok(n)
            }
            BodyMode::UntilEof => self.reader.read(buf),
        }
    }
}

pub fn write_request_bytes<W: Write>(
    writer: &mut W,
    method: &str,
    target: &str,
    host: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> io::Result<()> {
    write!(
        writer,
        "{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    )?;
    if let Some(ct) = content_type {
        write!(writer, "Content-Type: {ct}\r\n")?;
    }
    writer.write_all(b"\r\n")?;
    if !body.is_empty() {
        writer.write_all(body)?;
    }
    writer.flush()
}

pub struct StreamRequest<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub host: &'a str,
    pub content_type: &'a str,
    pub content_length: u64,
}

pub fn write_request_stream<W: Write, R: Read>(
    writer: &mut W,
    req: &StreamRequest<'_>,
    reader: &mut R,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(u64),
) -> io::Result<()> {
    write!(
        writer,
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
        req.method, req.target, req.host, req.content_type, req.content_length,
    )?;
    let mut buf = vec![0u8; STREAM_BUF];
    let mut sent = 0u64;
    while sent < req.content_length {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let want = ((req.content_length - sent) as usize).min(buf.len());
        let n = match reader.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "source file shrank while sending",
                ));
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        sent = sent.saturating_add(n as u64);
        on_bytes(sent);
    }
    writer.flush()
}

pub fn write_json_response<W: Write>(writer: &mut W, status: u16, body: &[u8]) -> io::Result<()> {
    let reason = status_reason(status);
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if !body.is_empty() {
        writer.write_all(body)?;
    }
    writer.flush()
}

pub fn write_empty_response<W: Write>(writer: &mut W, status: u16) -> io::Result<()> {
    let reason = status_reason(status);
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    writer.flush()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

fn read_headers<R: Read>(reader: &mut BufReader<R>) -> io::Result<HashMap<String, String>> {
    let mut headers = HashMap::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = read_line_capped(reader, &mut line, MAX_HEADER_BYTES.saturating_sub(total))?;
        total = total.saturating_add(n);
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok(headers)
}

fn read_chunked_bytes<R: Read>(reader: &mut BufReader<R>, limit: usize) -> io::Result<Vec<u8>> {
    let mut body = BodyReader::new(reader, None, true);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = body.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunked HTTP body exceeds size limit",
            ));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

fn read_line_capped<R: Read>(
    reader: &mut BufReader<R>,
    out: &mut String,
    limit: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let pos = available.iter().position(|&b| b == b'\n');
        let take = match pos {
            Some(idx) => idx + 1,
            None => available.len(),
        };
        if total.saturating_add(take) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header too large",
            ));
        }
        out.push_str(&String::from_utf8_lossy(&available[..take]));
        reader.consume(take);
        total += take;
        if pos.is_some() {
            return Ok(total);
        }
    }
}

fn split_target(target: &str) -> (String, HashMap<String, String>) {
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let path = percent_encoding::percent_decode_str(raw_path)
        .decode_utf8_lossy()
        .into_owned();
    let mut query = HashMap::new();
    if !raw_query.is_empty() {
        for pair in raw_query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = decode_query(k);
            let value = decode_query(v);
            query.insert(key, value);
        }
    }
    (path, query)
}

fn decode_query(raw: &str) -> String {
    let replaced = raw.replace('+', " ");
    percent_encoding::percent_decode_str(&replaced)
        .decode_utf8_lossy()
        .into_owned()
}

pub fn encode_query_value(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub fn encode_path_segment(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}
