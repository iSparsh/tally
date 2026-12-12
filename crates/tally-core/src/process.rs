use std::ffi::OsString;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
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
const READER_POLL_MS: libc::c_int = 20;
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const LOCALE: &str = "C";
const NEUTRAL_DIR: &str = "/";
const LAUNCHER: &str = "tally-launch";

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
        .current_dir(NEUTRAL_DIR)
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

pub fn spawn_detached(command: &mut Command) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (sender, receiver) = std::sync::mpsc::channel::<Child>();
    std::thread::Builder::new()
        .name(LAUNCHER.into())
        .spawn(move || {
            if let Ok(mut child) = receiver.recv() {
                let _ = child.wait();
            }
        })
        .context("the program could not be tracked")?;
    let child = command.spawn().context("the program could not start")?;
    if let Err(error) = sender.send(child) {
        let mut child = error.0;
        let _ = child.wait();
    }
    Ok(())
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
    let stop = Arc::new(AtomicBool::new(false));
    let _stopped = StopFlag(stop.clone());
    let out = spawn_reader(
        child.stdout.take(),
        max_stdout,
        Some(overflow.clone()),
        stop.clone(),
    );
    let err = spawn_reader(child.stderr.take(), STDERR_BYTES, None, stop.clone());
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
    let deadline = Instant::now() + READER_GRACE;
    let stdout = drain(&out, deadline).unwrap_or_default();
    let stderr = drain(&err, deadline).unwrap_or_default();
    if overflow.load(Ordering::Relaxed) {
        bail!("the tool produced too much output");
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

struct StopFlag(Arc<AtomicBool>);

impl Drop for StopFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn drain(receiver: &Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(bytes) => Some(bytes),
        Err(RecvTimeoutError::Disconnected) => Some(Vec::new()),
        Err(RecvTimeoutError::Timeout) => None,
    }
}

fn spawn_reader<R: Read + AsRawFd + Send + 'static>(
    stream: Option<R>,
    cap: usize,
    overflow: Option<Arc<AtomicBool>>,
    stop: Arc<AtomicBool>,
) -> Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut stream) = stream {
            let fd = stream.as_raw_fd();
            let mut chunk = [0u8; 16 * 1024];
            while !stop.load(Ordering::Relaxed) {
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut poll, 1, READER_POLL_MS) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if ready == 0 {
                    continue;
                }
                let n = match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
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
    use std::os::unix::fs::PermissionsExt;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    fn stat(pid: u32) -> Option<(char, u32, String)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let open = text.find('(')?;
        let close = text.rfind(')')?;
        let comm = text[open + 1..close].to_owned();
        let mut fields = text[close + 1..].split_whitespace();
        let state = fields.next()?.chars().next()?;
        let ppid = fields.next()?.parse().ok()?;
        Some((state, ppid, comm))
    }

    fn zombies(marker: &str) -> usize {
        let Ok(read) = std::fs::read_dir("/proc") else {
            return 0;
        };
        read.flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(stat)
            .filter(|(state, ppid, comm)| {
                *state == 'Z' && *ppid == std::process::id() && comm.starts_with(marker)
            })
            .count()
    }

    fn running(marker: &str) -> usize {
        let Ok(read) = std::fs::read_dir("/proc") else {
            return 0;
        };
        read.flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(stat)
            .filter(|(state, _, comm)| *state != 'Z' && comm.starts_with(marker))
            .count()
    }

    fn fixture(dir: &Path, name: &str, program: &str) -> PathBuf {
        let path = dir.join(name);
        std::os::unix::fs::symlink(program, &path).unwrap();
        path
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
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut command = shell("sleep 30 & echo $! > \"$0\"; wait");
        command.arg(&pid_file);
        let result = run_limited(&mut command, Duration::from_millis(500), 1024);
        assert!(result.is_err());
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match stat(pid) {
                None => break,
                Some(('Z', _, _)) => break,
                Some(_) => assert!(Instant::now() < deadline, "grandchild survived"),
            }
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn helpers_do_not_inherit_the_working_directory() {
        let output = run_limited(&mut shell("pwd -P"), Duration::from_secs(5), 1024).unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "/\n");
    }

    #[test]
    fn launched_programs_are_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let program = fixture(dir.path(), "tally-reap", "/bin/true");
        for _ in 0..8 {
            spawn_detached(&mut Command::new(&program)).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while zombies("tally-reap") > 0 {
            assert!(
                Instant::now() < deadline,
                "launched programs were not reaped"
            );
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn launched_programs_keep_running() {
        let dir = tempfile::tempdir().unwrap();
        let program = fixture(dir.path(), "tally-live", "/bin/sleep");
        let mut command = Command::new(&program);
        command.arg("1");
        spawn_detached(&mut command).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(running("tally-live") >= 1);
    }

    #[test]
    fn launched_programs_keep_their_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("cwd");
        let script = dir.path().join("probe");
        std::fs::write(&script, "#!/bin/sh\npwd -P > \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = Command::new(&script);
        command.arg(&output).current_dir(dir.path());
        spawn_detached(&mut command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(&output) {
                assert_eq!(Path::new(text.trim()), dir.path().canonicalize().unwrap());
                break;
            }
            assert!(Instant::now() < deadline, "launched program did not start");
            std::thread::sleep(POLL);
        }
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
