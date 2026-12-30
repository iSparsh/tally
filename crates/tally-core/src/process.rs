use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{
    Pid, PidfdFlags, Resource, Rlimit, Signal, getpid, getppid, kill_process_group, nice,
    pidfd_open, set_parent_process_death_signal, setrlimit, setsid,
};
use rustix::thread::set_no_new_privs;

pub const CPU_SECONDS: u64 = 10;
pub const DATA_BYTES: u64 = 1 << 30;
pub const FILE_BYTES: u64 = 256 << 20;
pub const OPEN_FILES: u64 = 64;
pub const NICE: i32 = 10;
pub const STDERR_BYTES: usize = 64 * 1024;
pub const PROBE_STDOUT_BYTES: usize = 4 << 20;
const READER_GRACE: Duration = Duration::from_secs(2);
const READ_CHUNK: usize = 16 * 1024;
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const LOCALE: &str = "C";
const NEUTRAL_DIR: &str = "/";
const LAUNCHER: &str = "tally-launch";
const LARGE_BLOCK: libc::c_int = 128 * 1024;
const MAX_RAYON_THREADS: usize = 6;

static POOL_CAPPED: std::sync::Once = std::sync::Once::new();

#[cfg_attr(not(test), expect(unsafe_code))]
pub fn return_large_blocks() {
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE_BLOCK) };
}

pub fn cap_parallelism() {
    POOL_CAPPED.call_once(|| {
        if std::env::var_os("RAYON_NUM_THREADS").is_some() {
            return;
        }
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, MAX_RAYON_THREADS);
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("tally-pool-{i}"))
            .build_global();
    });
}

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

fn restrict(limits: &Limits, parent: Pid) -> std::io::Result<()> {
    let cap = |resource, value: Option<u64>| {
        if let Some(value) = value {
            let limit = Rlimit {
                current: Some(value),
                maximum: Some(value),
            };
            let _ = setrlimit(resource, limit);
        }
    };
    let _ = setsid();
    cap(Resource::Cpu, limits.cpu_seconds);
    cap(Resource::Data, limits.data_bytes);
    cap(Resource::Fsize, limits.file_bytes);
    cap(Resource::Core, Some(0));
    cap(Resource::Nofile, Some(limits.open_files));
    set_parent_process_death_signal(Some(Signal::KILL))?;
    set_no_new_privs(true)?;
    let _ = nice(limits.nice);
    if getppid() != Some(parent) {
        return Err(rustix::io::Errno::SRCH.into());
    }
    Ok(())
}

#[cfg_attr(not(test), expect(unsafe_code))]
pub fn harden(command: &mut Command, limits: &Limits) {
    let path = std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into());
    command
        .current_dir(NEUTRAL_DIR)
        .env_clear()
        .env("PATH", path)
        .env("LANG", LOCALE)
        .stdin(Stdio::null());
    let limits = *limits;
    let parent = getpid();
    unsafe { command.pre_exec(move || restrict(&limits, parent)) };
}

fn signal_group(child: &Child, signal: Signal) {
    let _ = kill_process_group(Pid::from_child(child), signal);
}

pub fn kill_group(child: &mut Child) {
    signal_group(child, Signal::KILL);
    let _ = child.kill();
}

pub fn hold_group(child: &Child, held: bool) {
    signal_group(child, if held { Signal::STOP } else { Signal::CONT });
}

pub struct Watched {
    child: Child,
    exited: OwnedFd,
    output: Option<File>,
}

impl Watched {
    pub fn new(mut child: Child) -> Result<Self> {
        let exited = match pidfd_open(Pid::from_child(&child), PidfdFlags::empty()) {
            Ok(exited) => exited,
            Err(error) => {
                kill_group(&mut child);
                let _ = child.wait();
                return Err(error.into());
            }
        };
        let output = child.stdout.take().map(OwnedFd::from).map(File::from);
        Ok(Self {
            child,
            exited,
            output,
        })
    }

    pub fn hold(&self, held: bool) {
        hold_group(&self.child, held);
    }

    pub fn step(&mut self, wait: Duration, chunk: &mut Vec<u8>) -> Result<Option<ExitStatus>> {
        chunk.clear();
        let [exited, printed, _] = ready(
            [
                Some(self.exited.as_fd()),
                self.output.as_ref().map(File::as_fd),
                None,
            ],
            wait,
        )?;
        if printed && let Some(output) = &mut self.output {
            chunk.resize(READ_CHUNK, 0);
            match output.read(chunk) {
                Ok(0) => {
                    chunk.clear();
                    self.output = None;
                }
                Ok(read) => chunk.truncate(read),
                Err(_) => chunk.clear(),
            }
        }
        if exited {
            return Ok(Some(self.child.wait()?));
        }
        Ok(None)
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            kill_group(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

pub(crate) fn refused(command: &Command, error: std::io::Error) -> anyhow::Error {
    let program = Path::new(command.get_program());
    let placed = command.get_current_dir().is_none_or(Path::is_dir);
    match Errno::from_io_error(&error) {
        Some(Errno::NOENT) if placed && program.is_absolute() && program.exists() => {
            anyhow!("The program that runs it isn’t installed")
        }
        Some(Errno::NOENT) if placed => anyhow!("{} isn’t installed", program.display()),
        Some(Errno::NOEXEC) => anyhow!("It isn’t a program this computer can run"),
        _ => error.into(),
    }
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
    let child = command.spawn().map_err(|error| refused(command, error))?;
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
    let gathered = gather(&mut child, timeout, max_stdout);
    if gathered.is_err() {
        kill_group(&mut child);
        let _ = child.wait();
    }
    gathered
}

struct Pipe {
    stream: Option<File>,
    kept: Vec<u8>,
    cap: usize,
    overflowed: bool,
}

impl Pipe {
    fn new(stream: Option<OwnedFd>, cap: usize) -> Self {
        Self {
            stream: stream.map(File::from),
            kept: Vec::new(),
            cap,
            overflowed: false,
        }
    }

    fn read(&mut self) {
        let Some(stream) = &mut self.stream else {
            return;
        };
        let mut chunk = [0u8; READ_CHUNK];
        match stream.read(&mut chunk) {
            Ok(0) => self.stream = None,
            Ok(n) => {
                let room = self.cap.saturating_sub(self.kept.len());
                self.kept.extend_from_slice(&chunk[..n.min(room)]);
                self.overflowed |= n > room;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => self.stream = None,
        }
    }
}

fn gather(child: &mut Child, timeout: Duration, max_stdout: usize) -> Result<Output> {
    let exited = pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;
    let mut out = Pipe::new(child.stdout.take().map(OwnedFd::from), max_stdout);
    let mut err = Pipe::new(child.stderr.take().map(OwnedFd::from), STDERR_BYTES);
    let mut deadline = Instant::now() + timeout;
    let mut status = None;
    while status.is_none() || out.stream.is_some() || err.stream.is_some() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            if status.is_some() {
                break;
            }
            bail!("the tool took too long");
        }
        let [exit_ready, out_ready, err_ready] = ready(
            [
                status.is_none().then_some(exited.as_fd()),
                out.stream.as_ref().map(File::as_fd),
                err.stream.as_ref().map(File::as_fd),
            ],
            left,
        )?;
        if out_ready {
            out.read();
            if out.overflowed {
                bail!("the tool produced too much output");
            }
        }
        if err_ready {
            err.read();
        }
        if exit_ready {
            status = Some(child.wait()?);
            deadline = Instant::now() + READER_GRACE;
        }
    }
    Ok(Output {
        status: status.context("the tool did not finish")?,
        stdout: out.kept,
        stderr: err.kept,
    })
}

fn ready(sources: [Option<BorrowedFd<'_>>; 3], wait: Duration) -> Result<[bool; 3]> {
    let mut polled: Vec<PollFd> = sources
        .iter()
        .flatten()
        .map(|source| PollFd::from_borrowed_fd(*source, PollFlags::IN))
        .collect();
    let wait = Timespec::try_from(wait)?;
    match poll(&mut polled, Some(&wait)) {
        Ok(_) | Err(Errno::INTR) => {}
        Err(error) => return Err(error.into()),
    }
    let mut results = polled.iter().map(|source| !source.revents().is_empty());
    Ok(sources.map(|source| source.is_some() && results.next().unwrap_or(false)))
}

pub fn first_tool(names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| crate::xdg::which(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOREVER: Duration = Duration::from_secs(600);

    fn pipe(dir: &Path) -> PathBuf {
        let path = dir.join("said");
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        path
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[test]
    fn captures_output_with_a_scrubbed_environment() {
        let output =
            run_limited(&mut shell("echo $LANG; echo ${HOME:-unset}"), FOREVER, 1024).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "C\nunset\n");
    }

    #[test]
    fn slow_tools_are_killed_at_the_deadline() {
        let mut endless = shell("exec sleep infinity");
        assert!(run_limited(&mut endless, Duration::from_millis(50), 1024).is_err());
    }

    #[test]
    fn runaway_output_stops_the_tool() {
        let result = run_limited(&mut shell("yes"), FOREVER, 4096);
        assert!(result.unwrap_err().to_string().contains("too much output"));
    }

    #[test]
    fn grandchildren_die_with_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let held = pipe(dir.path());
        let mut command = shell("exec 3> \"$0\"; sleep infinity & yes");
        command.arg(&held);
        let reader = std::thread::spawn(move || std::fs::read(held).unwrap());
        assert!(run_limited(&mut command, FOREVER, 1024).is_err());
        assert!(reader.join().unwrap().is_empty());
    }

    #[test]
    fn helpers_do_not_inherit_the_working_directory() {
        let output = run_limited(&mut shell("pwd -P"), FOREVER, 1024).unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "/\n");
    }

    #[test]
    fn launched_programs_run_in_their_own_folder_and_are_tidied_away() {
        let dir = tempfile::tempdir().unwrap();
        let said = pipe(dir.path());
        let mut command = shell("echo $$ $(pwd -P) > said");
        command.current_dir(dir.path());
        spawn_detached(&mut command).unwrap();
        let text = std::fs::read_to_string(said).unwrap();
        let (pid, folder) = text.trim().split_once(' ').unwrap();
        assert_eq!(Path::new(folder), dir.path().canonicalize().unwrap());
        while Path::new("/proc").join(pid).exists() {
            std::thread::yield_now();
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
        let output = run_with(&mut command, &limits, FOREVER, 1024).unwrap();
        assert!(!output.status.success());
        assert!(std::fs::metadata(&target).unwrap().len() <= 1024);
    }

    #[test]
    fn a_program_that_cannot_start_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let cause = |program: &Path| {
            let error = spawn_detached(&mut Command::new(program)).unwrap_err();
            error.root_cause().to_string()
        };
        let script = dir.path().join("script");
        for (text, reason) in [
            (
                "#!/no/such/shell\n",
                "The program that runs it isn’t installed",
            ),
            ("words\n", "It isn’t a program this computer can run"),
        ] {
            crate::scripts::write_exec(&script, text);
            assert_eq!(cause(&script), reason);
        }
        let missing = Path::new("no-such-program");
        assert_eq!(cause(missing), "no-such-program isn’t installed");
    }

    #[test]
    fn dashed_names_stay_arguments() {
        let arg = path_arg(Path::new("-rf"));
        assert!(Path::new(&arg).is_absolute());
    }
}
