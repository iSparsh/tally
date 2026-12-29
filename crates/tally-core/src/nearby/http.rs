use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRAILER_LINES: usize = 64;
const STREAM_BUF: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub content_length: Option<u64>,
    pub chunked: bool,
    pub keep_alive: bool,
}

#[derive(Clone, Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub content_length: Option<u64>,
    pub chunked: bool,
    pub keep_alive: bool,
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
    let version = parts.next().unwrap_or("");
    let (path, query) = split_target(target);
    let headers = read_headers(reader)?;
    let (content_length, chunked) = parse_framing_headers(&headers)?;
    let keep_alive = connection_keep_alive(version, &headers);
    Ok(Some(RequestHead {
        method,
        path,
        query,
        headers,
        content_length,
        chunked,
        keep_alive,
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
    let version = parts.next().unwrap_or("");
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status"))?;
    let headers = read_headers(reader)?;
    let (content_length, chunked) = parse_framing_headers(&headers)?;
    let keep_alive = connection_keep_alive(version, &headers);
    Ok(ResponseHead {
        status,
        headers,
        content_length,
        chunked,
        keep_alive,
    })
}

fn connection_keep_alive(version: &str, headers: &HashMap<String, String>) -> bool {
    if let Some(value) = headers.get("connection") {
        let mut saw_keep_alive = false;
        for token in value.split(',') {
            let token = token.trim();
            if token.eq_ignore_ascii_case("close") {
                return false;
            }
            if token.eq_ignore_ascii_case("keep-alive") {
                saw_keep_alive = true;
            }
        }
        if saw_keep_alive {
            return true;
        }
    }
    version.eq_ignore_ascii_case("HTTP/1.1")
}

fn connection_header(keep_alive: bool) -> &'static str {
    if keep_alive { "keep-alive" } else { "close" }
}

fn parse_framing_headers(headers: &HashMap<String, String>) -> io::Result<(Option<u64>, bool)> {
    let content_length = match headers.get("content-length") {
        Some(v) => Some(v.parse::<u64>().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
        })?),
        None => None,
    };
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if chunked && content_length.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "conflicting Transfer-Encoding and Content-Length headers",
        ));
    }
    Ok((content_length, chunked))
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
                        let mut count = 0usize;
                        loop {
                            trailer.clear();
                            let n = read_line_capped(self.reader, &mut trailer, 4096)?;
                            if n == 0 || trailer == "\r\n" || trailer == "\n" {
                                break;
                            }
                            count += 1;
                            if count > MAX_TRAILER_LINES {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "too many chunked trailer lines",
                                ));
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
                    if crlf != *b"\r\n" {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "missing CRLF after chunk",
                        ));
                    }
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
    write_request_bytes_with_connection(writer, method, target, host, content_type, body, false)
}

pub fn write_request_bytes_with_connection<W: Write>(
    writer: &mut W,
    method: &str,
    target: &str,
    host: &str,
    content_type: Option<&str>,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    write!(
        writer,
        "{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: {}\r\nContent-Length: {}\r\n",
        connection_header(keep_alive),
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
    on_bytes: impl FnMut(u64),
) -> io::Result<()> {
    write_request_stream_with_connection(writer, req, reader, cancel, false, on_bytes)
}

pub fn write_request_stream_with_connection<W: Write, R: Read>(
    writer: &mut W,
    req: &StreamRequest<'_>,
    reader: &mut R,
    cancel: &AtomicBool,
    keep_alive: bool,
    mut on_bytes: impl FnMut(u64),
) -> io::Result<()> {
    write!(
        writer,
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
        req.method,
        req.target,
        req.host,
        connection_header(keep_alive),
        req.content_type,
        req.content_length,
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
    write_json_response_with_connection(writer, status, body, false)
}

pub fn write_json_response_with_connection<W: Write>(
    writer: &mut W,
    status: u16,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let reason = status_reason(status);
    let mut reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        body.len(),
        connection_header(keep_alive)
    )
    .into_bytes();
    reply.extend_from_slice(body);
    writer.write_all(&reply)?;
    writer.flush()
}

pub fn write_empty_response<W: Write>(writer: &mut W, status: u16) -> io::Result<()> {
    write_empty_response_with_connection(writer, status, false)
}

pub fn write_empty_response_with_connection<W: Write>(
    writer: &mut W,
    status: u16,
    keep_alive: bool,
) -> io::Result<()> {
    let reason = status_reason(status);
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: {}\r\n\r\n",
        connection_header(keep_alive)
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
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_string();
            if key == "content-length" && headers.contains_key(&key) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate Content-Length header",
                ));
            }
            headers.insert(key, val);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_conflicting_headers_duplicate_content_length_bad_crlf_and_trailer_flood() {
        let dup = b"POST /x HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 8\r\n\r\n";
        let mut r = BufReader::new(&dup[..]);
        assert!(read_request_head(&mut r).is_err());

        let both = b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n";
        let mut r2 = BufReader::new(&both[..]);
        assert!(read_request_head(&mut r2).is_err());

        let bad_crlf = b"4\r\nTESTxx0\r\n\r\n";
        let mut r3 = BufReader::new(&bad_crlf[..]);
        assert!(read_body_bytes(&mut r3, None, true, 1024).is_err());

        let mut flood = b"0\r\n".to_vec();
        for _ in 0..80 {
            flood.extend_from_slice(b"X-T: 1\r\n");
        }
        flood.extend_from_slice(b"\r\n");
        let mut r4 = BufReader::new(&flood[..]);
        assert!(read_body_bytes(&mut r4, None, true, 1024).is_err());
    }

    #[test]
    fn parses_keep_alive_semantics_for_http_1_0_and_1_1() {
        let h11_default = b"POST /x HTTP/1.1\r\nHost: a\r\nContent-Length: 0\r\n\r\n";
        let req = read_request_head(&mut BufReader::new(&h11_default[..]))
            .unwrap()
            .unwrap();
        assert!(req.keep_alive);

        let h11_close =
            b"HTTP/1.1 200 OK\r\nConnection: keep-alive, close\r\nContent-Length: 0\r\n\r\n";
        let resp = read_response_head(&mut BufReader::new(&h11_close[..])).unwrap();
        assert!(!resp.keep_alive);

        let h10_default = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
        let resp10 = read_response_head(&mut BufReader::new(&h10_default[..])).unwrap();
        assert!(!resp10.keep_alive);

        let h10_ka = b"HTTP/1.0 200 OK\r\nConnection: Keep-Alive\r\nContent-Length: 0\r\n\r\n";
        let resp10_ka = read_response_head(&mut BufReader::new(&h10_ka[..])).unwrap();
        assert!(resp10_ka.keep_alive);
    }
}
