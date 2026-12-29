use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use libc::{c_long, c_void, pid_t, user_regs_struct};

const SYSCALL_STOP: i32 = libc::SIGTRAP | 0x80;
const PATH_LIMIT: usize = 4096;
const EXCHANGE: u64 = libc::RENAME_EXCHANGE as u64;

const FILE_CALLS: &[c_long] = &[
    libc::SYS_openat,
    libc::SYS_read,
    libc::SYS_pread64,
    libc::SYS_write,
    libc::SYS_pwrite64,
    libc::SYS_writev,
    libc::SYS_copy_file_range,
    libc::SYS_sendfile,
    libc::SYS_splice,
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    libc::SYS_syncfs,
    libc::SYS_sync_file_range,
    libc::SYS_rename,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_unlink,
    libc::SYS_unlinkat,
    libc::SYS_rmdir,
    libc::SYS_mkdir,
    libc::SYS_mkdirat,
    libc::SYS_link,
    libc::SYS_linkat,
    libc::SYS_symlink,
    libc::SYS_symlinkat,
    libc::SYS_readlink,
    libc::SYS_readlinkat,
    libc::SYS_getdents64,
    libc::SYS_newfstatat,
    libc::SYS_fstat,
    libc::SYS_statx,
    libc::SYS_lseek,
    libc::SYS_ftruncate,
    libc::SYS_fchmod,
    libc::SYS_utimensat,
    libc::SYS_flistxattr,
    libc::SYS_fgetxattr,
    libc::SYS_fsetxattr,
    libc::SYS_flock,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    Count,
    Finish,
    Kill(usize),
    Fail(usize, i32),
}

pub struct Outcome {
    pub calls: usize,
    pub finished: bool,
    pub hit: Option<c_long>,
}

pub fn wait_for_tracer() {
    unsafe {
        assert_eq!(libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0), 0);
        libc::raise(libc::SIGSTOP);
    }
}

pub fn finished() {
    unsafe {
        libc::raise(libc::SIGSTOP);
    }
}

fn ptrace(request: libc::c_uint, pid: pid_t, address: usize, data: usize) -> io::Result<()> {
    let done = unsafe { libc::ptrace(request, pid, address as *mut c_void, data as *mut c_void) };
    if done == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Traced {
    child: Child,
    pid: pid_t,
}

impl Traced {
    fn start(mut command: Command) -> io::Result<Self> {
        let child = command.spawn()?;
        let pid = child.id() as pid_t;
        let traced = Self { child, pid };
        assert_eq!(
            traced.stopped(),
            Some(libc::SIGSTOP),
            "the child never started"
        );
        let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_EXITKILL;
        ptrace(libc::PTRACE_SETOPTIONS, pid, 0, options as usize)?;
        Ok(traced)
    }

    fn stopped(&self) -> Option<i32> {
        let mut status = 0;
        let waited = unsafe { libc::waitpid(self.pid, &mut status, libc::__WALL) };
        (waited == self.pid && libc::WIFSTOPPED(status)).then(|| libc::WSTOPSIG(status))
    }

    fn next(&self) -> Option<i32> {
        ptrace(libc::PTRACE_SYSCALL, self.pid, 0, 0).ok()?;
        self.stopped()
    }

    fn registers(&self) -> io::Result<user_regs_struct> {
        let mut registers = std::mem::MaybeUninit::<user_regs_struct>::uninit();
        ptrace(
            libc::PTRACE_GETREGS,
            self.pid,
            0,
            registers.as_mut_ptr() as usize,
        )?;
        Ok(unsafe { registers.assume_init() })
    }

    fn set_registers(&self, registers: &user_regs_struct) -> io::Result<()> {
        ptrace(
            libc::PTRACE_SETREGS,
            self.pid,
            0,
            std::ptr::from_ref(registers) as usize,
        )
    }

    fn text(&self, address: u64) -> PathBuf {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::FileExt;
        let memory = fs::File::open(format!("/proc/{}/mem", self.pid)).unwrap();
        let mut bytes = Vec::new();
        let mut byte = [0];
        while bytes.len() < PATH_LIMIT {
            memory
                .read_exact_at(&mut byte, address + bytes.len() as u64)
                .unwrap();
            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }

    fn path(&self, folder: u64, address: u64) -> PathBuf {
        let path = self.text(address);
        if path.is_absolute() {
            return path;
        }
        let base = if folder as i32 == libc::AT_FDCWD {
            format!("/proc/{}/cwd", self.pid)
        } else {
            format!("/proc/{}/fd/{}", self.pid, folder as i32)
        };
        fs::read_link(base).unwrap().join(path)
    }

    fn open_file(&self, descriptor: u64) -> Option<fs::Metadata> {
        fs::metadata(format!("/proc/{}/fd/{}", self.pid, descriptor as i32)).ok()
    }
}

pub fn run(command: Command, interruption: Interruption) -> io::Result<Outcome> {
    run_watched(command, interruption, None)
}

pub fn run_watched(
    command: Command,
    interruption: Interruption,
    mut disk: Option<&mut Disk>,
) -> io::Result<Outcome> {
    let mut traced = Traced::start(command)?;
    let mut calls = 0;
    let mut hit = None;
    loop {
        let stop = if interruption == Interruption::Finish || hit.is_some() {
            ptrace(libc::PTRACE_CONT, traced.pid, 0, 0)?;
            traced.stopped()
        } else {
            traced.next()
        };
        match stop {
            Some(SYSCALL_STOP) => (),
            Some(libc::SIGSTOP) => {
                ptrace(libc::PTRACE_DETACH, traced.pid, 0, 0)?;
                let status = traced.child.wait()?;
                assert!(
                    status.success(),
                    "the child failed after its work: {status}"
                );
                return Ok(Outcome {
                    calls,
                    finished: true,
                    hit,
                });
            }
            other => panic!("the operation stopped with {other:?} after {hit:?}"),
        }
        let mut entry = traced.registers()?;
        let call = entry.orig_rax as c_long;
        let counted = FILE_CALLS.contains(&call);
        let mut failing = None;
        if counted {
            match interruption {
                Interruption::Kill(at) if at == calls => {
                    traced.child.kill()?;
                    while traced.stopped().is_some() {
                        let _ = ptrace(libc::PTRACE_CONT, traced.pid, 0, 0);
                    }
                    return Ok(Outcome {
                        calls,
                        finished: false,
                        hit: Some(call),
                    });
                }
                Interruption::Fail(at, error) if at == calls => {
                    hit = Some(call);
                    failing = Some(error);
                    entry.orig_rax = u64::MAX;
                    traced.set_registers(&entry)?;
                }
                _ => (),
            }
            calls += 1;
        }
        let change = disk
            .as_ref()
            .filter(|_| failing.is_none())
            .and_then(|disk| disk.before(&traced, call, &entry));
        assert_eq!(
            traced.next(),
            Some(SYSCALL_STOP),
            "no answer to call {call}"
        );
        if let Some(error) = failing {
            let mut exit = traced.registers()?;
            exit.rax = i64::from(-error) as u64;
            traced.set_registers(&exit)?;
        } else if let (Some(disk), Some(change)) = (disk.as_mut(), change)
            && traced.registers()?.rax as i64 >= 0
        {
            disk.after(change);
        }
    }
}

pub struct Disk {
    originals: PathBuf,
    results: PathBuf,
    unwritten: HashSet<(u64, u64)>,
}

enum Change {
    Wrote((u64, u64)),
    Flushed((u64, u64)),
    FlushedAll(u64),
    Folders(Vec<PathBuf>),
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

impl Disk {
    pub fn new(originals: PathBuf, results: PathBuf) -> Self {
        Self {
            originals,
            results,
            unwritten: HashSet::new(),
        }
    }

    fn before(&self, traced: &Traced, call: c_long, regs: &user_regs_struct) -> Option<Change> {
        let parents = |paths: &[&Path]| {
            Change::Folders(
                paths
                    .iter()
                    .filter_map(|path| path.parent().map(Path::to_owned))
                    .collect(),
            )
        };
        let removal = |path: &Path| {
            if path.starts_with(&self.originals) {
                self.check_settled(path);
            }
        };
        let file = |descriptor: u64| traced.open_file(descriptor).map(|meta| identity(&meta));
        match call {
            libc::SYS_write
            | libc::SYS_pwrite64
            | libc::SYS_writev
            | libc::SYS_ftruncate
            | libc::SYS_fchmod
            | libc::SYS_fsetxattr => file(regs.rdi).map(Change::Wrote),
            libc::SYS_copy_file_range => file(regs.rdx).map(Change::Wrote),
            libc::SYS_sendfile => file(regs.rdi).map(Change::Wrote),
            libc::SYS_splice => file(regs.rdx).map(Change::Wrote),
            libc::SYS_fsync | libc::SYS_fdatasync => file(regs.rdi).map(Change::Flushed),
            libc::SYS_syncfs => file(regs.rdi).map(|(device, _)| Change::FlushedAll(device)),
            libc::SYS_unlink | libc::SYS_rmdir => {
                let path = traced.text(regs.rdi);
                removal(&path);
                None
            }
            libc::SYS_unlinkat => {
                let path = traced.path(regs.rdi, regs.rsi);
                removal(&path);
                None
            }
            libc::SYS_mkdir => Some(parents(&[&traced.text(regs.rdi)])),
            libc::SYS_mkdirat => Some(parents(&[&traced.path(regs.rdi, regs.rsi)])),
            libc::SYS_rename => Some(parents(&[&traced.text(regs.rdi), &traced.text(regs.rsi)])),
            libc::SYS_renameat | libc::SYS_renameat2 => {
                let from = traced.path(regs.rdi, regs.rsi);
                let to = traced.path(regs.rdx, regs.r10);
                if call == libc::SYS_renameat2 && regs.r8 == EXCHANGE {
                    self.check_written(&from);
                }
                Some(parents(&[&from, &to]))
            }
            libc::SYS_openat if regs.rdx & libc::O_CREAT as u64 != 0 => {
                Some(parents(&[&traced.path(regs.rdi, regs.rsi)]))
            }
            _ => None,
        }
    }

    fn after(&mut self, change: Change) {
        match change {
            Change::Wrote(file) => {
                self.unwritten.insert(file);
            }
            Change::Flushed(file) => {
                self.unwritten.remove(&file);
            }
            Change::FlushedAll(device) => self.unwritten.retain(|(on, _)| *on != device),
            Change::Folders(folders) => {
                for folder in folders {
                    if let Ok(meta) = folder.metadata() {
                        self.unwritten.insert(identity(&meta));
                    }
                }
            }
        }
    }

    fn check_written(&self, path: &Path) {
        let meta = path.symlink_metadata().unwrap();
        assert!(
            !self.unwritten.contains(&identity(&meta)),
            "{} would replace a file before it is on the disk",
            path.display()
        );
    }

    fn check_settled(&self, removing: &Path) {
        for entry in walkdir::WalkDir::new(&self.results)
            .into_iter()
            .filter_entry(|entry| !entry.file_name().to_string_lossy().ends_with(".part"))
        {
            let entry = entry.unwrap();
            assert!(
                !self
                    .unwritten
                    .contains(&identity(&entry.metadata().unwrap())),
                "{} was removed before {} was on the disk",
                removing.display(),
                entry.path().display()
            );
        }
    }
}
