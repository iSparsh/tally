use std::ffi::OsString;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub const CPU_SECONDS: u64 = 10;
pub const DATA_BYTES: u64 = 1 << 30;
pub const FILE_BYTES: u64 = 256 << 20;
pub const OPEN_FILES: u64 = 64;
pub const NICE: i32 = 10;
pub const STDERR_BYTES: usize = 64 * 1024;
pub const PROBE_STDOUT_BYTES: usize = 4 << 20;
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);
const READER_GRACE: Duration = Duration::from_secs(2);
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const LOCALE: &str = "C";

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub cpu_seconds: Option<u64>,
    pub data_bytes: Option<u64>,
    pub file_bytes: Option<u64>,
    pub open_files: u64,
    pub nice: i32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            cpu_seconds: Some(CPU_SECONDS),
            data_bytes: Some(DATA_BYTES),
            file_bytes: Some(FILE_BYTES),
            open_files: OPEN_FILES,
            nice: NICE,
        }
    }
}

macro_rules! set_limit {
    ($resource:expr, $value:expr) => {{
        let value = $value as libc::rlim_t;
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        libc::setrlimit($resource, &limit);
    }};
}

pub fn harden(command: &mut Command, limits: &Limits) {
    let path = std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into());
    command
        .env_clear()
        .env("PATH", path)
        .env("LANG", LOCALE)
        .stdin(Stdio::null());
    let limits = *limits;
    let parent = unsafe { libc::getpid() };
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if let Some(v) = limits.cpu_seconds {
                set_limit!(libc::RLIMIT_CPU, v);
            }
            if let Some(v) = limits.data_bytes {
                set_limit!(libc::RLIMIT_DATA, v);
            }
            if let Some(v) = limits.file_bytes {
                set_limit!(libc::RLIMIT_FSIZE, v);
            }
            set_limit!(libc::RLIMIT_CORE, 0);
            set_limit!(libc::RLIMIT_NOFILE, limits.open_files);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
            libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            );
            libc::nice(limits.nice);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

pub fn kill_group(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
}

pub fn path_arg(path: &Path) -> OsString {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    path.into_os_string()
}

pub fn file_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("file:");
    arg.push(path_arg(path));
    arg
}

pub fn run_limited(command: &mut Command, timeout: Duration, max_stdout: usize) -> Result<Output> {
    run_with(command, &Limits::default(), timeout, max_stdout)
}

pub fn run_with(
    command: &mut Command,
    limits: &Limits,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output> {
    run_with_input(command, limits, timeout, max_stdout, Stdio::null())
}

pub fn run_with_input(
    command: &mut Command,
    limits: &Limits,
    timeout: Duration,
    max_stdout: usize,
    input: Stdio,
) -> Result<Output> {
    harden(command, limits);
    command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("the tool could not start")?;
    let overflow = Arc::new(AtomicBool::new(false));
    let out = spawn_reader(child.stdout.take(), max_stdout, Some(overflow.clone()));
    let err = spawn_reader(child.stderr.take(), STDERR_BYTES, None);
    let started = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if overflow.load(Ordering::Relaxed) {
                    kill_group(&mut child);
                    let _ = child.wait();
                    bail!("the tool produced too much output");
                }
                if started.elapsed() > timeout {
                    kill_group(&mut child);
                    let _ = child.wait();
                    bail!("the tool took too long");
                }
                std::thread::sleep(POLL);
            }
        }
    };
    let stdout = out.recv_timeout(READER_GRACE).unwrap_or_default();
    let stderr = err.recv_timeout(READER_GRACE).unwrap_or_default();
    if overflow.load(Ordering::Relaxed) {
        bail!("the tool produced too much output");
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn spawn_reader<R: Read + Send + 'static>(
    stream: Option<R>,
    cap: usize,
    overflow: Option<Arc<AtomicBool>>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut stream) = stream {
            let mut chunk = [0u8; 16 * 1024];
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
                if n > room
                    && let Some(flag) = &overflow
                {
                    flag.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        let _ = tx.send(kept);
    });
    rx
}

pub fn first_tool(names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| crate::xdg::which(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[test]
    fn captures_output_with_a_scrubbed_environment() {
        let output = run_limited(
            &mut shell("echo $LANG; echo ${HOME:-unset}"),
            Duration::from_secs(5),
            1024,
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "C\nunset\n");
    }

    #[test]
    fn slow_tools_are_killed_at_the_deadline() {
        let started = Instant::now();
        let result = run_limited(&mut shell("sleep 30"), Duration::from_millis(200), 1024);
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn runaway_output_stops_the_tool() {
        let result = run_limited(&mut shell("yes"), Duration::from_secs(10), 4096);
        assert!(result.unwrap_err().to_string().contains("too much output"));
    }

    #[test]
    fn grandchildren_die_with_the_group() {
        let result = run_limited(
            &mut shell("sleep 30 & wait"),
            Duration::from_millis(200),
            1024,
        );
        assert!(result.is_err());
    }

    #[test]
    fn written_files_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("big");
        let limits = Limits {
            file_bytes: Some(1024),
            ..Limits::default()
        };
        let mut command = shell("head -c 100000 /dev/zero > \"$0\"");
        command.arg(&target);
        let output = run_with(&mut command, &limits, Duration::from_secs(5), 1024).unwrap();
        assert!(!output.status.success());
        assert!(std::fs::metadata(&target).unwrap().len() <= 1024);
    }

    #[test]
    fn dashed_names_stay_arguments() {
        let arg = path_arg(Path::new("-rf"));
        assert!(Path::new(&arg).is_absolute());
    }
}
