use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::entry::{Entry, EntryKind, system_time_from_unix};

pub fn list(uri: &str) -> Result<Vec<Entry>> {
    let mut output = run_gio(
        &[
            "list",
            "-a",
            "standard::name,standard::type,standard::size,standard::content-type,time::modified,standard::target-uri",
            "-u",
            uri,
        ],
        Duration::from_secs(30),
    )?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        if text.contains("not mounted")
            || text.contains("not found")
            || text.contains("location is not mounted")
        {
            let _ = mount(uri);
            output = run_gio(
                &[
                    "list",
                    "-a",
                    "standard::name,standard::type,standard::size,standard::content-type,time::modified,standard::target-uri",
                    "-u",
                    uri,
                ],
                Duration::from_secs(60),
            )?;
        }
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            bail!("{}", stderr.trim());
        }
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out = Vec::new();
    let base = uri.trim_end_matches('/');
    for line in text.lines() {
        let mut fields = line.split('\t');
        let Some(child_uri) = fields.next() else {
            continue;
        };
        if child_uri.is_empty() || child_uri == base {
            continue;
        }
        let size = fields
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let kind = fields.next().unwrap_or("");
        let attrs = fields.next().unwrap_or("");
        let name = child_uri
            .rsplit('/')
            .next()
            .unwrap_or(child_uri)
            .to_string();
        let name = percent_encoding::percent_decode_str(&name)
            .decode_utf8_lossy()
            .into_owned();
        let mut mime = None;
        let mut modified = None;
        let mut target = None;
        for pair in attrs.split(' ') {
            if let Some((key, value)) = pair.split_once('=') {
                match key {
                    "standard::content-type" => mime = Some(value.to_string()),
                    "time::modified" => {
                        modified = value.parse::<i64>().ok().and_then(system_time_from_unix)
                    }
                    "standard::target-uri" => target = Some(value.to_string()),
                    _ => {}
                }
            }
        }
        let is_dir = kind.contains("directory") || mime.as_deref() == Some("inode/directory");
        let mut entry = Entry::from_path(PathBuf::from(child_uri), false);
        entry.kind = if is_dir {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        entry.name = name;
        entry.raw_name = entry.name.clone().into();
        entry.size = size;
        entry.mime = mime;
        entry.modified = modified.or(entry.modified);
        entry.hidden = entry.name.starts_with('.');
        entry.path = PathBuf::from(child_uri);
        if let Some(target) = target.and_then(|t| crate::location::uri_to_path(&t)) {
            entry.real_path = Some(target);
        }
        out.push(entry);
    }
    Ok(out)
}

pub fn mount(uri: &str) -> Result<()> {
    let output = run_gio(&["mount", uri], Duration::from_secs(120))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    bail!("{}", text.trim())
}

pub fn unmount(uri: &str) -> Result<()> {
    let output = run_gio(&["mount", "-u", uri], Duration::from_secs(60))?;
    if output.status.success() {
        return Ok(());
    }
    bail!("{}", String::from_utf8_lossy(&output.stderr).trim())
}

pub fn mounts() -> Vec<(String, String)> {
    let output = match run_gio(&["mount", "-l", "-i"], Duration::from_secs(5)) {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out = Vec::new();
    let mut name = String::new();
    let mut uri: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("Mount(") {
            if let (Some(uri), false) = (uri.take(), name.is_empty()) {
                out.push((name.clone(), uri));
            }
            name.clear();
        } else if let Some(rest) = line.strip_prefix("Uri: ") {
            uri = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("name=") {
            name = rest.trim().to_string();
        }
    }
    if let (Some(uri), false) = (uri, name.is_empty()) {
        out.push((name, uri));
    }
    out.retain(|(_, uri)| !uri.starts_with("file:"));
    out
}

fn run_gio(args: &[&str], timeout: Duration) -> Result<std::process::Output> {
    let mut child = Command::new("gio")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("gio is not installed")?;
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output().context("reading gio output");
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            bail!("the location did not answer in time");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
