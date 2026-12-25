use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{
    Pid, PidfdFlags, Resource, Rlimit, Signal, getpid, getppid, kill_process_group, nice,
    pidfd_open, set_parent_process_death_signal, setrlimit, setsid,
};
use rustix::thread::set_no_new_privs;

use super::manifest::{OutputMode, PluginSource, PreviewOutput, sanitize_line, sanitize_multiline};
use super::protocol::{
    MAX_LINE_BYTES, MAX_PROGRESS_BYTES, MAX_PROGRESS_MESSAGES, Outcome, ParsedLine, PreviewContent,
    ProgressUpdate, Request, parse_reply_line,
};
use super::store::PluginRecord;

pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(10);
const TARGETS_TIMEOUT: Duration = Duration::from_secs(15);
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const REAP_GRACE: Duration = Duration::from_millis(250);
const POLL_SLICE: Duration = Duration::from_millis(50);
const SCRIPT_EXIT_DRAIN: Duration = Duration::from_millis(50);
const READ_CHUNK: usize = 16 * 1024;
const STDERR_CAP: usize = 8 * 1024;
const STDERR_LINES: usize = 64;
const SCRIPT_STDOUT_CAP: usize = 64 * 1024;
const PREVIEW_CPU_SECONDS: u64 = 10;
const PREVIEW_DATA_BYTES: u64 = 1 << 30;
const PREVIEW_FILE_BYTES: u64 = 32 << 20;
const PREVIEW_OPEN_FILES: u64 = 64;
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const LANDLOCK_ADD_RULE: libc::c_long = 445;
const LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const LANDLOCK_VERSION_FLAG: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const LANDLOCK_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_FS_FILE_READ_NOEXEC: u64 = 1 << 2;
const LANDLOCK_FS_FILE_READ: u64 = LANDLOCK_FS_EXECUTE | LANDLOCK_FS_FILE_READ_NOEXEC;
const LANDLOCK_FS_DIR_READ: u64 = LANDLOCK_FS_FILE_READ | (1 << 3);
const LANDLOCK_FS_HANDLED: u64 = LANDLOCK_FS_DIR_READ
    | (1 << 1)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8)
    | (1 << 9)
    | (1 << 10)
    | (1 << 11)
    | (1 << 12);
const LANDLOCK_FS_RW_NOEXEC: u64 = LANDLOCK_FS_HANDLED & !LANDLOCK_FS_EXECUTE;
const LANDLOCK_NET_ALL: u64 = 0b11;
const SYSTEM_RO_PATHS: [&str; 8] = [
    "/usr",
    "/lib",
    "/lib64",
    "/bin",
    "/sbin",
    "/etc",
    "/dev/null",
    "/dev/urandom",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginError {
    pub message: String,
    pub detail: Option<String>,
    pub cancelled: bool,
}

impl PluginError {
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
            cancelled: false,
        }
    }

    pub fn with_stderr(message: impl Into<String>, stderr: &[u8]) -> Self {
        let detail = captured_stderr(stderr);
        Self {
            message: message.into(),
            detail,
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: "Cancelled".to_owned(),
            detail: None,
            cancelled: true,
        }
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

#[derive(Clone, Debug)]
pub struct ScriptResult {
    pub message: Option<String>,
    pub copy: Option<String>,
}

#[derive(Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<i32>>>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner);
        for &raw in pids.iter() {
            if let Some(pid) = Pid::from_raw(raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn attach(&self, child: &Child) -> i32 {
        let raw = child.id() as i32;
        self.pids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(raw);
        if self.is_cancelled()
            && let Some(pid) = Pid::from_raw(raw)
        {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        raw
    }

    fn detach(&self, raw: i32) {
        let mut pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = pids.iter().position(|&p| p == raw) {
            pids.swap_remove(pos);
        }
    }
}

pub fn run_script(
    record: &PluginRecord,
    paths: &[PathBuf],
    cwd: &Path,
    input: Option<&str>,
    cancel: &CancelHandle,
) -> std::result::Result<ScriptResult, PluginError> {
    let Some(manifest) = &record.manifest else {
        return Err(PluginError::plain("Plugin manifest is invalid."));
    };
    let Some(executable) = &record.executable else {
        return Err(PluginError::plain("Script file is missing."));
    };
    let output_mode = manifest
        .actions
        .first()
        .map(|a| a.output)
        .unwrap_or(OutputMode::Silent);
    let timeout = manifest.timeout_secs.map(Duration::from_secs);

    let mut command = Command::new(executable);
    command
        .args(paths)
        .current_dir(cwd)
        .env("TALLY_DIR", cwd)
        .env("TALLY_COUNT", paths.len().to_string())
        .env("TALLY_PLUGIN_ID", &record.id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(value) = input {
        command.env("TALLY_INPUT", value);
    }
    harden_plugin(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| PluginError::plain(crate::process::refused(&command, e).to_string()))?;
    let child_pid = cancel.attach(&child);
    let gathered = gather_script(&mut child, timeout, cancel);
    cancel.detach(child_pid);

    match gathered {
        Ok((status, stdout, stderr)) => {
            if cancel.is_cancelled() {
                return Err(PluginError::cancelled());
            }
            if !status.success() {
                let first = first_line(&stderr)
                    .or_else(|| first_line(&stdout))
                    .unwrap_or_else(|| match status.code() {
                        Some(code) => format!("Exited with status {code}"),
                        None => "Stopped unexpectedly".to_owned(),
                    });
                return Err(PluginError::with_stderr(first, &stderr));
            }
            let text = String::from_utf8_lossy(&stdout);
            match output_mode {
                OutputMode::Silent => Ok(ScriptResult {
                    message: None,
                    copy: None,
                }),
                OutputMode::Toast => {
                    let first = text
                        .lines()
                        .map(|l| sanitize_line(l, 200))
                        .find(|l| !l.is_empty());
                    Ok(ScriptResult {
                        message: first,
                        copy: None,
                    })
                }
                OutputMode::Copy => {
                    let copied = text.trim_end_matches(['\r', '\n']).to_owned();
                    let message = if copied.is_empty() {
                        None
                    } else {
                        Some("Copied to clipboard".to_owned())
                    };
                    Ok(ScriptResult {
                        message,
                        copy: (!copied.is_empty()).then_some(copied),
                    })
                }
            }
        }
        Err(error) => {
            crate::process::kill_group(&mut child);
            let _ = child.wait();
            Err(error)
        }
    }
}

pub fn call(
    record: &PluginRecord,
    request: &Request,
    expected: &str,
    cancel: &CancelHandle,
    on_progress: &mut dyn FnMut(ProgressUpdate),
) -> std::result::Result<Outcome, PluginError> {
    let Some(manifest) = &record.manifest else {
        return Err(PluginError::plain("Plugin manifest is invalid."));
    };
    let Some(executable) = &record.executable else {
        return Err(PluginError::plain("Plugin executable is missing."));
    };
    if matches!(record.source, PluginSource::Script { .. }) {
        return Err(PluginError::plain(
            "Scripts do not speak the JSON protocol.",
        ));
    }
    let timeout = match request {
        Request::Targets { .. } => Some(
            manifest
                .timeout_secs
                .map(Duration::from_secs)
                .unwrap_or(TARGETS_TIMEOUT),
        ),
        _ => manifest.timeout_secs.map(Duration::from_secs),
    };
    let mut line = serde_json::to_string(request)
        .map_err(|e| PluginError::plain(format!("Could not encode request: {e}")))?;
    line.push('\n');

    let mut command = Command::new(executable);
    command
        .current_dir(record.source.root())
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    harden_plugin(&mut command);

    let mut child = command
        .spawn()
        .map_err(|e| PluginError::plain(crate::process::refused(&command, e).to_string()))?;
    let child_pid = cancel.attach(&child);
    let write_timeout = timeout.map_or(STDIN_WRITE_TIMEOUT, |t| t.min(STDIN_WRITE_TIMEOUT));
    let write_result = match child.stdin.take() {
        Some(stdin) => write_request_bounded(stdin, line.as_bytes(), write_timeout, cancel),
        None => Ok(()),
    };
    let result = match write_result {
        Ok(()) => read_oneshot_outcome(
            &mut child,
            expected,
            MAX_LINE_BYTES,
            timeout,
            cancel,
            None,
            on_progress,
        ),
        Err(error) => Err(error),
    };
    cancel.detach(child_pid);
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            crate::process::kill_group(&mut child);
            let _ = child.wait();
            Err(error)
        }
    }
}

pub fn run_preview(
    record: &PluginRecord,
    input_file: &Path,
    width: u32,
    height: u32,
    settings: serde_json::Map<String, serde_json::Value>,
    cancel: &CancelHandle,
) -> std::result::Result<PreviewContent, PluginError> {
    let Some(executable) = &record.executable else {
        return Err(PluginError::plain("Preview plugin executable is missing."));
    };
    let parent_tmp = std::env::temp_dir();
    let out_dir = crate::safe_fs::create_private_dir(&parent_tmp, "tally-preview")
        .map_err(|e| PluginError::plain(format!("Could not create preview folder: {e}")))?;
    let plugin_root = record.source.root().to_path_buf();
    let canonical_input = std::fs::canonicalize(input_file)
        .map_err(|e| PluginError::plain(format!("Could not read {}: {e}", input_file.display())))?;
    let Some(path_str) = canonical_input.to_str().map(str::to_owned) else {
        let _ = crate::safe_fs::remove_whole(&out_dir);
        return Err(PluginError::plain(
            "This previewer cannot open files whose names are not valid UTF-8.",
        ));
    };
    let Some(out_dir_str) = out_dir.to_str().map(str::to_owned) else {
        let _ = crate::safe_fs::remove_whole(&out_dir);
        return Err(PluginError::plain(
            "Preview folder path is not valid UTF-8.",
        ));
    };
    let request = Request::Preview {
        path: path_str,
        out_dir: out_dir_str,
        width,
        height,
        settings,
    };
    let mut line = serde_json::to_string(&request)
        .map_err(|e| PluginError::plain(format!("Could not encode preview request: {e}")))?;
    line.push('\n');

    let mut command = Command::new(executable);
    let path_env = std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into());
    command
        .current_dir(&plugin_root)
        .env_clear()
        .env("PATH", path_env)
        .env("LC_ALL", "C")
        .env("TMPDIR", &out_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    harden_previewer(&mut command, plugin_root, canonical_input, out_dir.clone());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = crate::safe_fs::remove_whole(&out_dir);
            return Err(PluginError::plain(
                crate::process::refused(&command, error).to_string(),
            ));
        }
    };
    let child_pid = cancel.attach(&child);
    let write_result = match child.stdin.take() {
        Some(stdin) => write_request_bounded(stdin, line.as_bytes(), PREVIEW_TIMEOUT, cancel),
        None => Ok(()),
    };
    let mut no_progress = |_| {};
    let result = match write_result {
        Ok(()) => read_oneshot_outcome(
            &mut child,
            "preview",
            MAX_LINE_BYTES,
            Some(PREVIEW_TIMEOUT),
            cancel,
            Some(&out_dir),
            &mut no_progress,
        ),
        Err(error) => Err(error),
    };
    cancel.detach(child_pid);

    match result {
        Ok(Outcome::Preview(content)) => {
            let expected_output = record
                .manifest
                .as_ref()
                .and_then(|m| m.preview.as_ref())
                .map(|p| p.output);
            let matches_declared = matches!(
                (expected_output, &content),
                (Some(PreviewOutput::Text), PreviewContent::Text(_))
                    | (Some(PreviewOutput::Png), PreviewContent::Png { .. })
                    | (None, _)
            );
            if !matches_declared {
                let _ = crate::safe_fs::remove_whole(&out_dir);
                return Err(PluginError::plain(
                    "Preview plugin returned the wrong output format.",
                ));
            }
            if matches!(content, PreviewContent::Text(_)) {
                let _ = crate::safe_fs::remove_whole(&out_dir);
            }
            Ok(content)
        }
        Ok(Outcome::OperationError(msg)) => {
            let _ = crate::safe_fs::remove_whole(&out_dir);
            Err(PluginError::plain(msg))
        }
        Ok(_) => {
            let _ = crate::safe_fs::remove_whole(&out_dir);
            Err(PluginError::plain("Unexpected preview response."))
        }
        Err(error) => {
            crate::process::kill_group(&mut child);
            let _ = child.wait();
            let _ = crate::safe_fs::remove_whole(&out_dir);
            Err(error)
        }
    }
}

fn read_oneshot_outcome(
    child: &mut Child,
    expected: &str,
    max_line: usize,
    timeout: Option<Duration>,
    cancel: &CancelHandle,
    out_dir: Option<&Path>,
    on_progress: &mut dyn FnMut(ProgressUpdate),
) -> std::result::Result<Outcome, PluginError> {
    let exited = pidfd_open(Pid::from_child(child), PidfdFlags::empty())
        .map_err(|e| PluginError::plain(format!("Could not monitor plugin: {e}")))?;
    let mut stdout = child.stdout.take().map(OwnedFd::from).map(File::from);
    let mut stderr = child.stderr.take().map(OwnedFd::from).map(File::from);
    let mut buf = Vec::new();
    let mut stderr_kept = Vec::new();
    let mut status: Option<ExitStatus> = None;
    let mut deadline = timeout.map(|t| Instant::now() + t);
    let mut progress_count = 0usize;
    let mut progress_bytes = 0usize;

    loop {
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            if pos > max_line {
                return Err(PluginError::with_stderr(
                    format!("Plugin reply exceeded {max_line} bytes"),
                    &stderr_kept,
                ));
            }
            let raw: Vec<u8> = buf.drain(..=pos).collect();
            let text = String::from_utf8(raw[..pos].to_vec()).map_err(|_| {
                PluginError::with_stderr("Plugin sent non-UTF-8 output", &stderr_kept)
            })?;
            if text.trim().is_empty() {
                continue;
            }
            match parse_reply_line(&text, expected, out_dir) {
                Ok(ParsedLine::Progress(update)) => {
                    progress_count += 1;
                    progress_bytes = progress_bytes.saturating_add(text.len());
                    if progress_count > MAX_PROGRESS_MESSAGES || progress_bytes > MAX_PROGRESS_BYTES
                    {
                        return Err(PluginError::with_stderr(
                            "Plugin sent too many progress updates",
                            &stderr_kept,
                        ));
                    }
                    on_progress(update);
                    if let Some(t) = timeout {
                        deadline = Some(Instant::now() + t);
                    }
                }
                Ok(ParsedLine::Final(outcome)) => {
                    drop(stdout);
                    drop(stderr);
                    reap_after_reply(child, &exited);
                    return Ok(outcome);
                }
                Err(error) => {
                    return Err(PluginError::with_stderr(format!("{error}"), &stderr_kept));
                }
            }
        }
        if buf.len() > max_line {
            return Err(PluginError::with_stderr(
                format!("Plugin reply exceeded {max_line} bytes"),
                &stderr_kept,
            ));
        }
        if status.is_some() && stdout.is_none() {
            if cancel.is_cancelled() {
                return Err(PluginError::cancelled());
            }
            if !buf.is_empty() {
                let text = String::from_utf8(std::mem::take(&mut buf)).map_err(|_| {
                    PluginError::with_stderr("Plugin sent non-UTF-8 output", &stderr_kept)
                })?;
                if !text.trim().is_empty() {
                    if let Ok(ParsedLine::Final(outcome)) =
                        parse_reply_line(&text, expected, out_dir)
                    {
                        reap_after_reply(child, &exited);
                        return Ok(outcome);
                    }
                    return Err(PluginError::with_stderr(
                        "Plugin returned malformed JSON",
                        &stderr_kept,
                    ));
                }
            }
            if expected == "done" && status.is_some_and(|s| s.success()) {
                return Ok(Outcome::Done {
                    message: None,
                    copy: None,
                });
            }
            let detail =
                first_line(&stderr_kept).unwrap_or_else(|| match status.and_then(|s| s.code()) {
                    Some(code) => format!("Exited with status {code} without replying"),
                    None => "Stopped without replying".to_owned(),
                });
            return Err(PluginError::with_stderr(detail, &stderr_kept));
        }
        if cancel.is_cancelled() {
            return Err(PluginError::cancelled());
        }
        let wait = if let Some(limit) = deadline {
            let now = Instant::now();
            if now >= limit {
                return Err(PluginError::with_stderr(
                    format!(
                        "Timed out after {} seconds",
                        timeout.map_or(0, |t| t.as_secs())
                    ),
                    &stderr_kept,
                ));
            }
            (limit - now).min(POLL_SLICE)
        } else {
            POLL_SLICE
        };
        let [exit_ready, out_ready, err_ready] = poll_three(
            [
                status.is_none().then_some(exited.as_fd()),
                stdout.as_ref().map(File::as_fd),
                stderr.as_ref().map(File::as_fd),
            ],
            wait,
        )
        .map_err(|e| PluginError::with_stderr(format!("Poll failed: {e}"), &stderr_kept))?;
        if err_ready
            && let Some(stream) = &mut stderr
            && !drain_capped(stream, &mut stderr_kept, STDERR_CAP)
        {
            stderr = None;
        }
        if out_ready && let Some(stream) = &mut stdout {
            let mut chunk = [0u8; READ_CHUNK];
            match stream.read(&mut chunk) {
                Ok(0) => stdout = None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => stdout = None,
            }
        }
        if exit_ready {
            status = child.wait().ok();
        }
    }
}

fn write_request_bounded(
    stdin: ChildStdin,
    bytes: &[u8],
    timeout: Duration,
    cancel: &CancelHandle,
) -> std::result::Result<(), PluginError> {
    let fd = OwnedFd::from(stdin);
    let flags = fcntl_getfl(&fd).map_err(|e| PluginError::plain(format!("stdin flags: {e}")))?;
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK)
        .map_err(|e| PluginError::plain(format!("stdin nonblock: {e}")))?;
    let deadline = Instant::now() + timeout;
    let mut written = 0usize;

    while written < bytes.len() {
        if cancel.is_cancelled() {
            return Err(PluginError::cancelled());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(PluginError::plain(format!(
                "Timed out sending request after {} seconds",
                timeout.as_secs()
            )));
        }
        let wait = (deadline - now).min(POLL_SLICE);
        let mut fds = [PollFd::from_borrowed_fd(fd.as_fd(), PollFlags::OUT)];
        let ts = Timespec::try_from(wait)
            .map_err(|e| PluginError::plain(format!("Poll timeout: {e}")))?;
        match poll(&mut fds, Some(&ts)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(error) => return Err(PluginError::plain(format!("Poll failed: {error}"))),
        }
        let revents = fds[0].revents();
        if revents.is_empty() {
            continue;
        }
        if !revents.contains(PollFlags::OUT)
            && (revents.contains(PollFlags::ERR) || revents.contains(PollFlags::HUP))
        {
            break;
        }
        match rustix::io::write(&fd, &bytes[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(Errno::PIPE) => break,
            Err(error) => {
                return Err(PluginError::plain(format!(
                    "Could not write plugin request: {error}"
                )));
            }
        }
    }
    Ok(())
}

fn reap_after_reply(child: &mut Child, exited: &OwnedFd) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    let deadline = Instant::now() + REAP_GRACE;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(POLL_SLICE);
        let mut fds = [PollFd::from_borrowed_fd(exited.as_fd(), PollFlags::IN)];
        if let Ok(ts) = Timespec::try_from(wait) {
            let _ = poll(&mut fds, Some(&ts));
        }
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
    }
    crate::process::kill_group(child);
    let _ = child.wait();
}

fn gather_script(
    child: &mut Child,
    timeout: Option<Duration>,
    cancel: &CancelHandle,
) -> std::result::Result<(ExitStatus, Vec<u8>, Vec<u8>), PluginError> {
    let exited = pidfd_open(Pid::from_child(child), PidfdFlags::empty())
        .map_err(|e| PluginError::plain(format!("Could not monitor script: {e}")))?;
    let mut stdout = child.stdout.take().map(OwnedFd::from).map(File::from);
    let mut stderr = child.stderr.take().map(OwnedFd::from).map(File::from);
    let mut out_kept = Vec::new();
    let mut err_kept = Vec::new();
    let mut status = None;
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut drain_until: Option<Instant> = None;

    while status.is_none() || stdout.is_some() || stderr.is_some() {
        if cancel.is_cancelled() {
            return Err(PluginError::cancelled());
        }
        let now = Instant::now();
        if let Some(until) = drain_until
            && now >= until
        {
            break;
        }
        if status.is_none()
            && let Some(limit) = deadline
            && now >= limit
        {
            return Err(PluginError::with_stderr(
                format!(
                    "Timed out after {} seconds",
                    timeout.map_or(0, |t| t.as_secs())
                ),
                &err_kept,
            ));
        }
        let mut wait = POLL_SLICE;
        if status.is_none()
            && let Some(limit) = deadline
        {
            wait = wait.min(limit.saturating_duration_since(now));
        }
        if let Some(until) = drain_until {
            wait = wait.min(until.saturating_duration_since(now));
        }
        let [exit_ready, out_ready, err_ready] = poll_three(
            [
                status.is_none().then_some(exited.as_fd()),
                stdout.as_ref().map(File::as_fd),
                stderr.as_ref().map(File::as_fd),
            ],
            wait,
        )
        .map_err(|e| PluginError::with_stderr(format!("Poll failed: {e}"), &err_kept))?;
        let mut read_any = false;
        if out_ready && let Some(stream) = &mut stdout {
            read_any = true;
            if !drain_capped(stream, &mut out_kept, SCRIPT_STDOUT_CAP) {
                stdout = None;
            }
        }
        if err_ready && let Some(stream) = &mut stderr {
            read_any = true;
            if !drain_capped(stream, &mut err_kept, STDERR_CAP) {
                stderr = None;
            }
        }
        if exit_ready {
            status = child.wait().ok();
            if status.is_some() {
                drain_until = Some(Instant::now() + SCRIPT_EXIT_DRAIN);
            }
        } else if status.is_some() && !read_any {
            break;
        }
    }
    let Some(status) = status else {
        return Err(PluginError::with_stderr("Script did not finish", &err_kept));
    };
    Ok((status, out_kept, err_kept))
}

fn drain_capped(stream: &mut File, kept: &mut Vec<u8>, cap: usize) -> bool {
    let mut chunk = [0u8; READ_CHUNK];
    match stream.read(&mut chunk) {
        Ok(0) => false,
        Ok(n) => {
            let room = cap.saturating_sub(kept.len());
            if room > 0 {
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => true,
        Err(_) => false,
    }
}

fn first_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(|line| sanitize_line(line, 240))
        .find(|line| !line.is_empty())
}

fn captured_stderr(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let cleaned = sanitize_multiline(&text, STDERR_LINES, STDERR_CAP);
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn poll_three(
    sources: [Option<std::os::fd::BorrowedFd<'_>>; 3],
    wait: Duration,
) -> std::io::Result<[bool; 3]> {
    let mut polled: Vec<PollFd> = sources
        .iter()
        .flatten()
        .map(|source| PollFd::from_borrowed_fd(*source, PollFlags::IN))
        .collect();
    let wait = Timespec::try_from(wait).map_err(std::io::Error::other)?;
    match poll(&mut polled, Some(&wait)) {
        Ok(_) | Err(Errno::INTR) => {}
        Err(error) => return Err(error.into()),
    }
    let mut results = polled.iter().map(|source| !source.revents().is_empty());
    Ok(sources.map(|source| source.is_some() && results.next().unwrap_or(false)))
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn harden_plugin(command: &mut Command) {
    unsafe {
        command.pre_exec(move || {
            let _ = setsid();
            Ok(())
        });
    }
}

#[repr(C)]
struct LandlockRulesetAttr {
    fs: u64,
    net: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

#[derive(Clone, Copy)]
enum LandlockAccess {
    ReadExec,
    ReadFileOnly,
    WriteNoExec,
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn harden_previewer(
    command: &mut Command,
    plugin_root: PathBuf,
    input_file: PathBuf,
    out_dir: PathBuf,
) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut landlock_paths: Vec<(CString, LandlockAccess)> =
        Vec::with_capacity(SYSTEM_RO_PATHS.len() + 3);
    for ro in SYSTEM_RO_PATHS {
        if let Ok(cpath) = CString::new(ro.as_bytes()) {
            landlock_paths.push((cpath, LandlockAccess::ReadExec));
        }
    }
    for (path, access) in [
        (&plugin_root, LandlockAccess::ReadExec),
        (&input_file, LandlockAccess::ReadFileOnly),
        (&out_dir, LandlockAccess::WriteNoExec),
    ] {
        if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
            landlock_paths.push((cpath, access));
        }
    }

    let parent = getpid();
    unsafe {
        command.pre_exec(move || {
            let _ = setsid();
            set_parent_process_death_signal(Some(Signal::KILL))?;
            set_no_new_privs(true)?;
            apply_preview_landlock(&landlock_paths)?;
            let cap = |resource, value: u64| {
                let _ = setrlimit(
                    resource,
                    Rlimit {
                        current: Some(value),
                        maximum: Some(value),
                    },
                );
            };
            cap(Resource::Core, 0);
            cap(Resource::Nofile, PREVIEW_OPEN_FILES);
            cap(Resource::Cpu, PREVIEW_CPU_SECONDS);
            cap(Resource::Data, PREVIEW_DATA_BYTES);
            cap(Resource::Fsize, PREVIEW_FILE_BYTES);
            let _ = nice(crate::process::NICE);
            if getppid() != Some(parent) {
                return Err(Errno::SRCH.into());
            }
            Ok(())
        });
    }
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn apply_preview_landlock(paths: &[(std::ffi::CString, LandlockAccess)]) -> std::io::Result<()> {
    let abi = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_VERSION_FLAG,
        )
    };
    if abi < 1 {
        return Ok(());
    }
    let attr = LandlockRulesetAttr {
        fs: LANDLOCK_FS_HANDLED,
        net: if abi >= 4 { LANDLOCK_NET_ALL } else { 0 },
    };
    let size = if abi >= 4 {
        size_of::<LandlockRulesetAttr>()
    } else {
        size_of::<u64>()
    };
    let fd = unsafe { libc::syscall(LANDLOCK_CREATE_RULESET, &attr, size, 0u32) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    for (cpath, access) in paths {
        add_landlock_path(ruleset.as_raw_fd(), cpath, *access);
    }
    let restricted = unsafe { libc::syscall(LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) };
    drop(ruleset);
    if restricted < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn add_landlock_path(ruleset_fd: i32, cpath: &std::ffi::CString, mode: LandlockAccess) {
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let is_dir = unsafe { libc::fstat(owned.as_raw_fd(), st.as_mut_ptr()) == 0 }
        && (unsafe { st.assume_init().st_mode } & libc::S_IFMT) == libc::S_IFDIR;
    let access = match mode {
        LandlockAccess::WriteNoExec => LANDLOCK_FS_RW_NOEXEC,
        LandlockAccess::ReadFileOnly if is_dir => LANDLOCK_FS_FILE_READ_NOEXEC | (1 << 3),
        LandlockAccess::ReadFileOnly => LANDLOCK_FS_FILE_READ_NOEXEC,
        LandlockAccess::ReadExec if is_dir => LANDLOCK_FS_DIR_READ,
        LandlockAccess::ReadExec => LANDLOCK_FS_FILE_READ,
    };
    let rule = LandlockPathBeneath {
        allowed_access: access,
        parent_fd: owned.as_raw_fd(),
    };
    let _ = unsafe {
        libc::syscall(
            LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &rule,
            0u32,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::store::{PluginStore, discover_in};
    use std::os::unix::fs::PermissionsExt;

    fn write_exec(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn script_runner_reports_stdout_toast_copy_and_stderr_detail() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();

        write_exec(
            &plugins.join("greet.sh"),
            "#!/bin/sh\n# tally.output = toast\nprintf 'Count=%s Input=%s\\n' \"$TALLY_COUNT\" \"$TALLY_INPUT\"\n",
        );
        write_exec(
            &plugins.join("copy.sh"),
            "#!/bin/sh\n# tally.output = copy\nprintf 'copied-value\\n'\n",
        );
        write_exec(
            &plugins.join("fail.sh"),
            "#!/bin/sh\necho 'line one' >&2\necho 'line two' >&2\nexit 2\n",
        );

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let greet = found.iter().find(|r| r.id == "script.greet").unwrap();
        let res = run_script(
            greet,
            &[PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")],
            dir.path(),
            Some("hello"),
            &CancelHandle::new(),
        )
        .unwrap();
        assert_eq!(res.message.as_deref(), Some("Count=2 Input=hello"));

        let copy = found.iter().find(|r| r.id == "script.copy").unwrap();
        let copied = run_script(copy, &[], dir.path(), None, &CancelHandle::new()).unwrap();
        assert_eq!(copied.copy.as_deref(), Some("copied-value"));

        let broken = found.iter().find(|r| r.id == "script.fail").unwrap();
        let err = run_script(broken, &[], dir.path(), None, &CancelHandle::new()).unwrap_err();
        assert_eq!(err.message, "line one");
        assert_eq!(err.detail.as_deref(), Some("line one\nline two"));
    }

    #[test]
    fn oneshot_plugin_streams_progress_and_handles_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        let plugin = plugins.join("example.oneshot");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            r#"
name = "Oneshot Test"
run = "run.py"

[[actions]]
id = "work"
label = "Work"

[[actions]]
id = "slow"
label = "Slow"
"#,
        )
        .unwrap();
        write_exec(
            &plugin.join("run.py"),
            r#"#!/usr/bin/env python3
import json, sys, time
req = json.loads(sys.stdin.readline())
if req.get("action") == "work":
    print(json.dumps({"op": "progress", "done": 1, "total": 2, "message": "step 1"}), flush=True)
    print(json.dumps({"op": "done", "message": "all done"}), flush=True)
elif req.get("action") == "slow":
    time.sleep(30)
"#,
        );
        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let rec = &found[0];

        let mut progress = Vec::new();
        let req = Request::Run {
            action: "work".into(),
            paths: vec!["/tmp/a".into()],
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let out = call(rec, &req, "done", &CancelHandle::new(), &mut |p| {
            progress.push(p)
        })
        .unwrap();
        assert_eq!(progress.len(), 1);
        assert_eq!(
            out,
            Outcome::Done {
                message: Some("all done".into()),
                copy: None
            }
        );

        let cancel = CancelHandle::new();
        let stopper = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            stopper.cancel();
        });
        let slow = Request::Run {
            action: "slow".into(),
            paths: vec!["/tmp/a".into()],
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let started = Instant::now();
        let err = call(rec, &slow, "done", &cancel, &mut |_| {}).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(err.cancelled);
    }

    #[test]
    fn previewer_runs_sandboxed_and_returns_text() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        let plugin = plugins.join("example.preview");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            r#"
name = "Hex Preview"
run = "preview.py"

[preview]
extensions = ["bin"]
output = "text"
"#,
        )
        .unwrap();
        write_exec(
            &plugin.join("preview.py"),
            r#"#!/usr/bin/env python3
import json, sys
req = json.loads(sys.stdin.readline())
with open(req["path"], "rb") as f:
    data = f.read(16)
print(json.dumps({"op": "preview", "text": data.hex()}), flush=True)
"#,
        );
        let sample = dir.path().join("sample.bin");
        let secret = dir.path().join("secret.txt");
        std::fs::write(&sample, b"\xde\xad\xbe\xef").unwrap();
        std::fs::write(&secret, b"top-secret").unwrap();

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let content = run_preview(
            &found[0],
            &sample,
            400,
            300,
            Default::default(),
            &CancelHandle::new(),
        )
        .unwrap();
        assert_eq!(content, PreviewContent::Text("deadbeef".into()));

        let snoop = plugins.join("example.snoop");
        std::fs::create_dir_all(&snoop).unwrap();
        std::fs::write(
            snoop.join("plugin.toml"),
            "name = \"Snoop\"\nrun = \"snoop.py\"\n[preview]\nextensions = [\"bin\"]\noutput = \"text\"\n",
        )
        .unwrap();
        write_exec(
            &snoop.join("snoop.py"),
            &format!(
                "#!/usr/bin/env python3\nimport json, sys\nsys.stdin.readline()\ntry:\n    data = open({:?}).read()\n    print(json.dumps({{\"op\": \"preview\", \"text\": data}}), flush=True)\nexcept PermissionError:\n    print(json.dumps({{\"op\": \"preview\", \"text\": \"blocked\"}}), flush=True)\n",
                secret.display().to_string()
            ),
        );
        let found2 = discover_in(&plugins, &scripts, &PluginStore::default());
        let snooper = found2.iter().find(|r| r.id == "example.snoop").unwrap();
        let res = run_preview(
            snooper,
            &sample,
            400,
            300,
            Default::default(),
            &CancelHandle::new(),
        )
        .unwrap();
        assert_eq!(res, PreviewContent::Text("blocked".into()));
    }

    #[test]
    fn non_utf8_paths_work_in_scripts_and_fail_cleanly_in_previewer() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();

        let bad_name = OsString::from_vec(b"photo-\xff.bin".to_vec());
        let bad_file = dir.path().join(&bad_name);
        std::fs::write(&bad_file, b"exact-bytes").unwrap();

        write_exec(
            &plugins.join("read-bytes.py"),
            "#!/usr/bin/env python3\n# tally.output = toast\nimport os, sys\nwith open(os.fsencode(sys.argv[1]), 'rb') as fh:\n    print(fh.read().decode('ascii'))\n",
        );

        let preview = plugins.join("example.utf8prev");
        std::fs::create_dir_all(&preview).unwrap();
        std::fs::write(
            preview.join("plugin.toml"),
            "name = \"Prev\"\nrun = \"p.py\"\n[preview]\nextensions = [\"bin\"]\noutput = \"text\"\n",
        )
        .unwrap();
        write_exec(
            &preview.join("p.py"),
            "#!/usr/bin/env python3\nimport json, sys\nsys.stdin.readline()\nprint(json.dumps({'op': 'preview', 'text': 'should-not-run'}))\n",
        );

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let script = found.iter().find(|r| r.id == "script.read-bytes").unwrap();
        let ok = run_script(
            script,
            std::slice::from_ref(&bad_file),
            dir.path(),
            None,
            &CancelHandle::new(),
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("exact-bytes"));

        let prev = found.iter().find(|r| r.id == "example.utf8prev").unwrap();
        let err = run_preview(
            prev,
            &bad_file,
            300,
            300,
            Default::default(),
            &CancelHandle::new(),
        )
        .unwrap_err();
        assert!(err.message.contains("UTF-8"));
    }

    #[test]
    fn script_finishes_with_detached_child_and_keeps_user_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();

        let pid_file = dir.path().join("child.pid");
        write_exec(
            &plugins.join("detach.sh"),
            &format!(
                "#!/bin/sh\n# tally.output = toast\npython3 -c 'import time; time.sleep(30)' &\necho $! > {:?}\necho launched\n",
                pid_file
            ),
        );
        write_exec(
            &plugins.join("check-privs.py"),
            "#!/usr/bin/env python3\n# tally.output = toast\nimport resource\nwith open('/proc/self/status') as fh:\n    nnp = [l.strip() for l in fh if l.startswith('NoNewPrivs:')][0]\nnofile = resource.getrlimit(resource.RLIMIT_NOFILE)[0]\nprint(f'{nnp} nofile={nofile}')\n",
        );

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let detach = found.iter().find(|r| r.id == "script.detach").unwrap();
        assert_eq!(detach.manifest.as_ref().unwrap().timeout_secs, None);

        let started = Instant::now();
        let res = run_script(detach, &[], dir.path(), None, &CancelHandle::new()).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(res.message.as_deref(), Some("launched"));

        let child_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = unsafe { libc::kill(child_pid, 0) } == 0;
        unsafe {
            libc::kill(child_pid, libc::SIGKILL);
        }
        assert!(alive, "detached child should survive script exit");

        let check = found.iter().find(|r| r.id == "script.check-privs").unwrap();
        let privs = run_script(check, &[], dir.path(), None, &CancelHandle::new()).unwrap();
        let msg = privs.message.unwrap();
        assert!(msg.contains("NoNewPrivs:0"), "unexpected status: {msg}");
        let nofile: u64 = msg.split("nofile=").nth(1).unwrap().trim().parse().unwrap();
        assert!(nofile > 256, "unexpected RLIMIT_NOFILE: {nofile}");
    }

    #[test]
    fn oneshot_plugin_reaps_lingering_child_and_bounds_unread_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        let linger_dir = plugins.join("example.linger");
        std::fs::create_dir_all(&linger_dir).unwrap();
        let pid_file = dir.path().join("linger.pid");
        std::fs::write(
            linger_dir.join("plugin.toml"),
            "name = \"Linger\"\nrun = \"run.py\"\n[[actions]]\nid = \"go\"\nlabel = \"Go\"\n",
        )
        .unwrap();
        write_exec(
            &linger_dir.join("run.py"),
            &format!(
                "#!/usr/bin/env python3\nimport json, os, sys, time\nsys.stdin.readline()\nopen({:?}, 'w').write(str(os.getpid()))\nprint(json.dumps({{'op': 'done', 'message': 'finished'}}), flush=True)\ntime.sleep(30)\n",
                pid_file
            ),
        );

        let block_dir = plugins.join("example.block");
        std::fs::create_dir_all(&block_dir).unwrap();
        std::fs::write(
            block_dir.join("plugin.toml"),
            "name = \"Block\"\nrun = \"run.py\"\ntimeout_secs = 1\n[[actions]]\nid = \"go\"\nlabel = \"Go\"\n",
        )
        .unwrap();
        write_exec(
            &block_dir.join("run.py"),
            "#!/usr/bin/env python3\nimport time\ntime.sleep(30)\n",
        );

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let linger = found.iter().find(|r| r.id == "example.linger").unwrap();
        let req = Request::Run {
            action: "go".into(),
            paths: Vec::new(),
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let started = Instant::now();
        let mut ignore = |_| {};
        let out = call(linger, &req, "done", &CancelHandle::new(), &mut ignore).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            out,
            Outcome::Done {
                message: Some("finished".into()),
                copy: None,
            }
        );
        let linger_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(
            unsafe { libc::kill(linger_pid, 0) },
            0,
            "lingering plugin child must be killed and reaped"
        );

        let blocker = found.iter().find(|r| r.id == "example.block").unwrap();
        let huge_paths: Vec<String> = (0..3000)
            .map(|i| format!("/tmp/very-long-path-segment-for-pipe-buffer-fill-{i:06}.bin"))
            .collect();
        let huge_req = Request::Run {
            action: "go".into(),
            paths: huge_paths,
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let started = Instant::now();
        let err = call(
            blocker,
            &huge_req,
            "done",
            &CancelHandle::new(),
            &mut ignore,
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            err.message.contains("Timed out"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn missing_interpreter_reports_plain_not_installed_message() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&scripts).unwrap();

        let bad_script = scripts.join("bad-shebang.sh");
        write_exec(&bad_script, "#!/no/such/shell\necho hi\n");

        let bad_plugin = plugins.join("example.bad");
        std::fs::create_dir_all(&bad_plugin).unwrap();
        std::fs::write(
            bad_plugin.join("plugin.toml"),
            "name = \"Bad Plugin\"\nrun = \"run.sh\"\n[[actions]]\nid = \"go\"\nlabel = \"Go\"\n",
        )
        .unwrap();
        write_exec(&bad_plugin.join("run.sh"), "#!/no/such/shell\n");

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let script_rec = found.iter().find(|r| r.name == "Bad Shebang").unwrap();
        let err = run_script(script_rec, &[], dir.path(), None, &CancelHandle::new()).unwrap_err();
        assert_eq!(err.message, "The program that runs it isn’t installed");

        let plugin_rec = found.iter().find(|r| r.id == "example.bad").unwrap();
        let req = Request::Run {
            action: "go".into(),
            paths: Vec::new(),
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let mut ignore = |_| {};
        let err = call(plugin_rec, &req, "done", &CancelHandle::new(), &mut ignore).unwrap_err();
        assert_eq!(err.message, "The program that runs it isn’t installed");
    }

    #[test]
    fn previewer_enforces_wx_nested_png_dir_and_declared_output() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();

        let nested_dir = plugins.join("example.nested");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(
            nested_dir.join("plugin.toml"),
            "name = \"Nested PNG\"\nrun = \"preview.py\"\n[preview]\nextensions = [\"nst\"]\noutput = \"png\"\n",
        )
        .unwrap();
        write_exec(
            &nested_dir.join("preview.py"),
            r##"#!/usr/bin/env python3
import json, os, subprocess, sys
req = json.loads(sys.stdin.readline())
out = req["out_dir"]
helper = os.path.join(out, "helper.sh")
with open(helper, "w") as fh:
    fh.write("#!/bin/sh\nexit 0\n")
os.chmod(helper, 0o755)
try:
    subprocess.run([helper], check=True)
    exec_ok = True
except PermissionError:
    exec_ok = False
if exec_ok:
    print(json.dumps({"op": "error", "message": "out_dir was executable"}), flush=True)
    sys.exit(0)
sub = os.path.join(out, "sub")
os.makedirs(sub, exist_ok=True)
png = os.path.join(sub, "preview.png")
with open(png, "wb") as fh:
    fh.write(b"\x89PNG\r\n\x1a\n")
print(json.dumps({"op": "preview", "png": "sub/preview.png"}), flush=True)
"##,
        );

        let wrong_dir = plugins.join("example.wrongout");
        std::fs::create_dir_all(&wrong_dir).unwrap();
        std::fs::write(
            wrong_dir.join("plugin.toml"),
            "name = \"Wrong Output\"\nrun = \"preview.py\"\n[preview]\nextensions = [\"wrg\"]\noutput = \"text\"\n",
        )
        .unwrap();
        write_exec(
            &wrong_dir.join("preview.py"),
            r#"#!/usr/bin/env python3
import json, os, sys
req = json.loads(sys.stdin.readline())
png = os.path.join(req["out_dir"], "out.png")
with open(png, "wb") as fh:
    fh.write(b"\x89PNG\r\n\x1a\n")
print(json.dumps({"op": "preview", "png": "out.png"}), flush=True)
"#,
        );

        let sample_nst = dir.path().join("a.nst");
        let sample_wrg = dir.path().join("b.wrg");
        std::fs::write(&sample_nst, b"x").unwrap();
        std::fs::write(&sample_wrg, b"x").unwrap();

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let nested_rec = found.iter().find(|r| r.id == "example.nested").unwrap();
        let content = run_preview(
            nested_rec,
            &sample_nst,
            300,
            300,
            Default::default(),
            &CancelHandle::new(),
        )
        .unwrap();
        match content {
            PreviewContent::Png {
                path: png_path,
                dir: out_dir,
            } => {
                assert_eq!(png_path.file_name().unwrap(), "preview.png");
                assert_ne!(png_path.parent().unwrap(), out_dir.as_path());
                assert!(out_dir.exists());
                crate::safe_fs::remove_whole(&out_dir).unwrap();
                assert!(!out_dir.exists());
            }
            PreviewContent::Text(_) => panic!("expected png preview"),
        }

        let wrong_rec = found.iter().find(|r| r.id == "example.wrongout").unwrap();
        let err = run_preview(
            wrong_rec,
            &sample_wrg,
            300,
            300,
            Default::default(),
            &CancelHandle::new(),
        )
        .unwrap_err();
        assert!(
            err.message.contains("wrong output format"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn cancel_handle_stops_multiple_concurrent_children() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let slow_dir = plugins.join("example.slow");
        std::fs::create_dir_all(&slow_dir).unwrap();
        std::fs::write(
            slow_dir.join("plugin.toml"),
            "name = \"Slow\"\nrun = \"run.py\"\n[[actions]]\nid = \"go\"\nlabel = \"Go\"\n",
        )
        .unwrap();
        write_exec(
            &slow_dir.join("run.py"),
            "#!/usr/bin/env python3\nimport sys, time\nsys.stdin.readline()\ntime.sleep(30)\n",
        );

        let found = discover_in(&plugins, &scripts, &PluginStore::default());
        let rec = found[0].clone();
        let cancel = CancelHandle::new();
        let req = Request::Run {
            action: "go".into(),
            paths: Vec::new(),
            folder: None,
            settings: Default::default(),
            input: None,
        };
        let started = Instant::now();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let rec = rec.clone();
                let req = req.clone();
                let cancel = cancel.clone();
                std::thread::spawn(move || {
                    let mut ignore = |_| {};
                    call(&rec, &req, "done", &cancel, &mut ignore)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(150));
        cancel.cancel();
        for h in handles {
            let err = h.join().unwrap().unwrap_err();
            assert!(err.cancelled);
        }
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
