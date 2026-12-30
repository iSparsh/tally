use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::{Deserialize, Serialize};

use crate::journal::{Running, Unfinished};
use crate::operations::{Conflict, ConflictChoice, OpContext, OpReport, Progress, control_changed};
use crate::task::Task;
use crate::worker;

pub const FLAG: &str = "--file-worker";
const PROGRESS_EVERY: Duration = Duration::from_millis(30);
const NEUTRAL_DIR: &str = "/";
const STOPPED: &str = "Stopped before it finished";

pub trait Desk: Sync {
    fn alone(&self, task: &Task);
    fn asked(&self, conflict: &Conflict);
    fn finished(&self, report: &OpReport);
    fn handed_over(&self);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Control {
    paused: bool,
    cancelled: bool,
    suspended: bool,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Serialize, Deserialize)]
enum Ask {
    Control(Control),
    Answer(ConflictChoice),
    Secret(String),
}

#[derive(Debug, Serialize, Deserialize)]
enum Tell {
    Progress(Progress),
    Conflict(Conflict),
    Done(Box<OpReport>),
}

fn send(stream: &UnixStream, message: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    let mut stream = stream;
    Ok(stream.write_all(&line)?)
}

fn locked<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Orders<'a> {
    stream: &'a UnixStream,
    ctx: &'a OpContext,
    sent: Mutex<Control>,
}

impl Orders<'_> {
    fn pass_on(&self) {
        let mut sent = locked(&self.sent);
        let control = Control {
            paused: self.ctx.paused(),
            cancelled: self.ctx.cancelled(),
            suspended: self.ctx.suspended(),
            replace_all: self.ctx.replace_all.load(Ordering::Acquire),
        };
        if *sent != control {
            *sent = control;
            let _ = send(self.stream, &Ask::Control(control));
        }
    }

    fn answer(&self, conflict: &Conflict) {
        let choice = self
            .ctx
            .conflict
            .as_ref()
            .map_or(ConflictChoice::KeepBoth, |ask| ask(conflict));
        self.pass_on();
        let _ = send(self.stream, &Ask::Answer(choice));
    }

    fn follow(&self) -> Option<OpReport> {
        for line in BufReader::new(self.stream).lines() {
            match serde_json::from_str(&line.ok()?).ok()? {
                Tell::Progress(progress) => {
                    if let Some(told) = &self.ctx.progress {
                        told(progress);
                    }
                }
                Tell::Conflict(conflict) => self.answer(&conflict),
                Tell::Done(report) => return Some(*report),
            }
        }
        None
    }
}

fn converse(stream: &UnixStream, ctx: &OpContext) -> Option<OpReport> {
    let orders = Orders {
        stream,
        ctx,
        sent: Mutex::default(),
    };
    let over = AtomicBool::new(false);
    let report = std::thread::scope(|scope| {
        scope.spawn(|| {
            ctx.follow_control(|| {
                orders.pass_on();
                !over.load(Ordering::Acquire)
            })
        });
        let report = orders.follow();
        over.store(true, Ordering::Release);
        control_changed();
        report
    });
    let _ = stream.shutdown(Shutdown::Both);
    report
}

pub fn run(task: &Task, ctx: &mut OpContext, started: impl FnOnce()) -> Option<OpReport> {
    if task.single_step() {
        return None;
    }
    let program = worker::program()?;
    let record = ctx.journal.as_ref()?.share().ok()?;
    let (stream, theirs) = UnixStream::pair().ok()?;
    let mut child = Command::new(program)
        .arg(FLAG)
        .current_dir(NEUTRAL_DIR)
        .process_group(0)
        .stdin(OwnedFd::from(theirs))
        .stdout(record)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    ctx.journal = None;
    started();
    if let Some(password) = task.password() {
        let _ = send(&stream, &Ask::Secret(password.into()));
    }
    let report = converse(&stream, ctx);
    let _ = child.wait();
    Some(report.unwrap_or_else(|| OpReport {
        operation: format!("{:?}", task.kind()),
        failed: vec![(
            task.items().first().cloned().unwrap_or_default(),
            STOPPED.into(),
        )],
        ..Default::default()
    }))
}

fn address(line: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(line)
}

fn ours(stream: &UnixStream) -> bool {
    rustix::net::sockopt::socket_peercred(stream)
        .is_ok_and(|peer| peer.uid == rustix::process::geteuid())
}

pub fn attach(running: &Running, ctx: &OpContext, started: impl FnOnce()) -> Option<OpReport> {
    let stream = UnixStream::connect_addr(&address(&running.line).ok()?).ok()?;
    if !ours(&stream) {
        return None;
    }
    started();
    converse(&stream, ctx)
}

struct Line {
    stream: Mutex<UnixStream>,
    alone: AtomicBool,
    last: Mutex<Option<Instant>>,
    waiting: Mutex<Option<Progress>>,
    answers: Receiver<Option<ConflictChoice>>,
    question: Mutex<Option<Conflict>>,
}

impl Line {
    fn tell(&self, message: &Tell) -> Result<()> {
        send(&locked(&self.stream), message)
    }

    fn alone(&self) -> bool {
        self.alone.load(Ordering::Acquire)
    }

    fn progress(&self, progress: Progress) {
        if self.alone() {
            return;
        }
        let mut last = locked(&self.last);
        let mut waiting = locked(&self.waiting);
        let progress = match waiting.take() {
            Some(earlier) => progress.after(earlier),
            None => progress,
        };
        if last.is_some_and(|at| at.elapsed() < PROGRESS_EVERY) {
            *waiting = Some(progress);
            return;
        }
        *last = Some(Instant::now());
        drop(waiting);
        let _ = self.tell(&Tell::Progress(progress));
    }

    fn catch_up(&self) {
        if let Some(progress) = locked(&self.waiting).take() {
            let _ = self.tell(&Tell::Progress(progress));
        }
    }

    fn ask(
        &self,
        conflict: &Conflict,
        ended: impl Fn() -> bool,
        suspend: impl Fn(),
    ) -> ConflictChoice {
        self.catch_up();
        let _ = self.tell(&Tell::Conflict(conflict.clone()));
        while !ended() {
            if self.alone() {
                *locked(&self.question) = Some(conflict.clone());
                suspend();
                break;
            }
            if let Ok(Some(choice)) = self.answers.recv() {
                return choice;
            }
        }
        ConflictChoice::Skip
    }
}

struct Listener<'a> {
    line: &'a Line,
    ctx: &'a OpContext,
    task: &'a Task,
    answer: &'a Sender<Option<ConflictChoice>>,
    secret: &'a Sender<Option<String>>,
    desk: &'a dyn Desk,
    over: &'a AtomicBool,
}

impl Listener<'_> {
    fn hear(&self, stream: UnixStream) {
        for text in BufReader::new(stream).lines() {
            match text.ok().and_then(|text| serde_json::from_str(&text).ok()) {
                Some(Ask::Control(control)) => {
                    self.ctx
                        .replace_all
                        .store(control.replace_all, Ordering::Release);
                    self.ctx.paused.store(control.paused, Ordering::Release);
                    self.ctx.cancel.store(control.cancelled, Ordering::Release);
                    if control.suspended {
                        self.ctx.suspended.store(true, Ordering::Release);
                    }
                    control_changed();
                    let _ = self.answer.send(None);
                }
                Some(Ask::Answer(choice)) => {
                    let _ = self.answer.send(Some(choice));
                }
                Some(Ask::Secret(secret)) => {
                    let _ = self.secret.send(Some(secret));
                }
                None => break,
            }
        }
        let _ = self.secret.send(None);
    }

    fn listen(&self, mut stream: UnixStream) {
        loop {
            self.hear(stream);
            if self.over.load(Ordering::Acquire) {
                return;
            }
            let door = self.open_door();
            if let Some(journal) = &self.ctx.journal {
                journal.detached();
            }
            self.ctx.replace_all.store(false, Ordering::Release);
            self.line.alone.store(true, Ordering::Release);
            if self.ctx.paused() {
                self.ctx.suspended.store(true, Ordering::Release);
                control_changed();
            }
            let _ = self.answer.send(None);
            if !self.ctx.halted() {
                self.desk.alone(self.task);
            }
            let Some(next) = door.and_then(|door| self.await_window(&door)) else {
                return;
            };
            stream = next;
        }
    }

    fn open_door(&self) -> Option<UnixListener> {
        let journal = self.ctx.journal.as_ref()?;
        if !self.task.keeps_running() {
            return None;
        }
        UnixListener::bind_addr(&address(&journal.line()).ok()?).ok()
    }

    fn await_window(&self, door: &UnixListener) -> Option<UnixStream> {
        loop {
            if self.over.load(Ordering::Acquire) {
                return None;
            }
            let (stream, _) = door.accept().ok()?;
            if self.over.load(Ordering::Acquire) {
                return None;
            }
            if !ours(&stream) {
                continue;
            }
            *locked(&self.line.stream) = stream.try_clone().ok()?;
            if let Some(journal) = &self.ctx.journal {
                journal.attached();
            }
            self.line.alone.store(false, Ordering::Release);
            self.desk.handed_over();
            return Some(stream);
        }
    }
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn pause_when_told(suspended: Arc<AtomicBool>, wake: Sender<Option<ConflictChoice>>) -> Result<()> {
    let signals = unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        signals
    };
    std::thread::Builder::new().spawn(move || {
        let mut signal = 0;
        while unsafe { libc::sigwait(&signals, &mut signal) } == 0 {
            suspended.store(true, Ordering::Release);
            control_changed();
            let _ = wake.send(None);
        }
    })?;
    Ok(())
}

fn quiet() -> io::Result<File> {
    File::options().read(true).write(true).open("/dev/null")
}

fn inherited_input() -> io::Result<OwnedFd> {
    let given = io::stdin().as_fd().try_clone_to_owned()?;
    rustix::stdio::dup2_stdin(quiet()?)?;
    Ok(given)
}

fn inherited_output() -> io::Result<OwnedFd> {
    let given = io::stdout().as_fd().try_clone_to_owned()?;
    rustix::stdio::dup2_stdout(quiet()?)?;
    Ok(given)
}

pub fn serve(desk: &dyn Desk) -> i32 {
    i32::from(work(desk).is_err())
}

fn work(desk: &dyn Desk) -> Result<()> {
    let (answer, answers) = unbounded();
    let suspended = Arc::<AtomicBool>::default();
    pause_when_told(suspended.clone(), answer.clone())?;
    let stream = UnixStream::from(inherited_input()?);
    let record = File::from(inherited_output()?);
    let record = Unfinished::adopt(record)?;
    let needs_secret = record.locked;
    let (mut task, journal) = record.resume()?;
    let door = journal.line();
    let line = Arc::new(Line {
        stream: Mutex::new(stream.try_clone()?),
        alone: AtomicBool::new(false),
        last: Mutex::default(),
        waiting: Mutex::default(),
        answers,
        question: Mutex::default(),
    });
    let cancel = Arc::<AtomicBool>::default();
    let mut ctx = OpContext {
        cancel: cancel.clone(),
        suspended: suspended.clone(),
        journal: Some(journal),
        progress: Some(Arc::new({
            let line = line.clone();
            move |progress| line.progress(progress)
        })),
        conflict: Some(Arc::new({
            let line = line.clone();
            move |conflict: &Conflict| {
                line.ask(
                    conflict,
                    || cancel.load(Ordering::Acquire) || suspended.load(Ordering::Acquire),
                    || suspended.store(true, Ordering::Release),
                )
            }
        })),
        ..Default::default()
    };
    let over = AtomicBool::new(false);
    let (secret, secrets) = unbounded();
    let described = task.clone();
    let listener = Listener {
        line: &line,
        ctx: &ctx,
        task: &described,
        answer: &answer,
        secret: &secret,
        desk,
        over: &over,
    };
    let mut unlocked = true;
    let report = std::thread::scope(|scope| {
        scope.spawn(|| listener.listen(stream));
        if needs_secret {
            let secret = secrets.recv().ok().flatten();
            unlocked = secret.is_some();
            task.unlock(secret);
        }
        let report = if unlocked {
            catch_unwind(AssertUnwindSafe(|| task.perform(&ctx)))
        } else {
            Ok(OpReport {
                suspended: true,
                ..Default::default()
            })
        };
        over.store(true, Ordering::Release);
        let _ = locked(&line.stream).shutdown(Shutdown::Read);
        if let Ok(door) = address(&door) {
            let _ = UnixStream::connect_addr(&door);
        }
        report
    })
    .map_err(|_| anyhow::anyhow!(STOPPED))?;
    let kept_paused = !unlocked || ctx.paused() && line.alone();
    let journal = ctx.journal.take().context("the record is gone")?;
    if report.suspended && kept_paused {
        journal.leave();
    } else {
        journal.conclude(&task, &report, line.alone());
    }
    if !line.alone() {
        line.catch_up();
        if line.tell(&Tell::Done(Box::new(report.clone()))).is_ok() {
            return Ok(());
        }
    }
    let question = locked(&line.question).take();
    match question {
        Some(conflict) => desk.asked(&conflict),
        None if !report.suspended => desk.finished(&report),
        None => desk.handed_over(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;

    #[derive(Debug, PartialEq)]
    enum Seen {
        Alone,
        Joined,
    }

    struct Room(Sender<Seen>);

    impl Desk for Room {
        fn alone(&self, _: &Task) {
            self.0.send(Seen::Alone).unwrap();
        }

        fn asked(&self, _: &Conflict) {}

        fn finished(&self, _: &OpReport) {}

        fn handed_over(&self) {
            self.0.send(Seen::Joined).unwrap();
        }
    }

    #[test]
    fn a_new_window_joins_an_archive_that_lost_its_first() {
        let records = tempfile::tempdir().unwrap();
        let task = Task::Compress {
            sources: vec!["/a".into()],
            dest: "/a.zip".into(),
            format: crate::archive::ArchiveFormat::Zip,
            compression: crate::archive::Compression::Fast,
            password: None,
        };
        let journal = Journal::begin_in(records.path(), &task).unwrap();
        let running = Running {
            task: task.clone(),
            line: journal.line(),
        };
        let (window, theirs) = UnixStream::pair().unwrap();
        let (answer, answers) = unbounded();
        let (secret, _secrets) = unbounded();
        let (room, seen) = unbounded();
        let line = Line {
            stream: Mutex::new(theirs.try_clone().unwrap()),
            alone: AtomicBool::new(false),
            last: Mutex::default(),
            waiting: Mutex::default(),
            answers,
            question: Mutex::default(),
        };
        let ctx = OpContext {
            journal: Some(journal),
            ..Default::default()
        };
        let listener = Listener {
            line: &line,
            ctx: &ctx,
            task: &task,
            answer: &answer,
            secret: &secret,
            desk: &Room(room),
            over: &AtomicBool::new(false),
        };
        std::thread::scope(|scope| {
            scope.spawn(|| listener.listen(theirs));
            drop(window);
            assert_eq!(seen.recv().unwrap(), Seen::Alone);
            assert!(line.alone());
            let joined = scope.spawn(|| {
                let bytes = Arc::new(Mutex::new(0));
                let heard = bytes.clone();
                let ctx = OpContext {
                    progress: Some(Arc::new(move |progress: Progress| {
                        *locked(&heard) = progress.done_bytes;
                    })),
                    ..Default::default()
                };
                let report = attach(&running, &ctx, || ()).unwrap();
                (report.operation, *locked(&bytes))
            });
            assert_eq!(seen.recv().unwrap(), Seen::Joined);
            assert!(!line.alone());
            line.progress(Progress {
                done_bytes: 7,
                ..Default::default()
            });
            listener.over.store(true, Ordering::Release);
            let report = OpReport {
                operation: "packed".into(),
                ..Default::default()
            };
            line.tell(&Tell::Done(Box::new(report))).unwrap();
            assert_eq!(joined.join().unwrap(), ("packed".into(), 7));
        });
    }
}
