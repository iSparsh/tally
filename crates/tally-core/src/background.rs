use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::{Deserialize, Serialize};

use crate::journal::{Kind, Plan, Unfinished};
use crate::operations::{
    self, Conflict, ConflictChoice, OpContext, OpReport, Progress, control_changed,
};
use crate::worker;

pub const FLAG: &str = "--file-worker";
const PROGRESS_EVERY: Duration = Duration::from_millis(30);
const NEUTRAL_DIR: &str = "/";
const STOPPED: &str = "Stopped before it finished";

pub trait Desk: Sync {
    fn alone(&self, plan: &Plan);
    fn asked(&self, conflict: &Conflict);
    fn finished(&self, report: &OpReport);
    fn handed_over(&self);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Control {
    paused: bool,
    cancelled: bool,
    suspended: bool,
}

#[derive(Debug, Serialize, Deserialize)]
enum Ask {
    Control(Control),
    Answer(ConflictChoice),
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

fn perform(plan: &Plan, ctx: &OpContext) -> OpReport {
    let folder = plan.destination.as_deref().unwrap_or(NEUTRAL_DIR.as_ref());
    match plan.kind {
        Kind::Move => operations::move_paths(&plan.items, folder, ctx),
        _ => operations::copy(&plan.items, folder, ctx),
    }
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

pub fn run(plan: &Plan, ctx: &mut OpContext, started: impl FnOnce()) -> Option<OpReport> {
    let program = worker::program().filter(|_| plan.pausable())?;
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
    let orders = Orders {
        stream: &stream,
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
    let _ = child.wait();
    Some(report.unwrap_or_else(|| OpReport {
        operation: format!("{:?}", plan.kind),
        failed: vec![(
            plan.items.first().cloned().unwrap_or_default(),
            STOPPED.into(),
        )],
        ..Default::default()
    }))
}

struct Line {
    stream: UnixStream,
    alone: AtomicBool,
    last: Mutex<Option<Instant>>,
    waiting: Mutex<Option<Progress>>,
    answers: Receiver<Option<ConflictChoice>>,
    question: Mutex<Option<Conflict>>,
}

impl Line {
    fn alone(&self) -> bool {
        self.alone.load(Ordering::Acquire)
    }

    fn progress(&self, progress: Progress) {
        if self.alone() {
            return;
        }
        let mut last = locked(&self.last);
        if last.is_some_and(|at| at.elapsed() < PROGRESS_EVERY) {
            *locked(&self.waiting) = Some(progress);
            return;
        }
        *last = Some(Instant::now());
        *locked(&self.waiting) = None;
        let _ = send(&self.stream, &Tell::Progress(progress));
    }

    fn catch_up(&self) {
        if let Some(progress) = locked(&self.waiting).take() {
            let _ = send(&self.stream, &Tell::Progress(progress));
        }
    }

    fn ask(
        &self,
        conflict: &Conflict,
        ended: impl Fn() -> bool,
        suspend: impl Fn(),
    ) -> ConflictChoice {
        self.catch_up();
        let _ = send(&self.stream, &Tell::Conflict(conflict.clone()));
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

fn listen(
    line: &Line,
    ctx: &OpContext,
    plan: &Plan,
    answer: &Sender<Option<ConflictChoice>>,
    desk: &dyn Desk,
    over: &AtomicBool,
) {
    for text in BufReader::new(&line.stream).lines() {
        match text.ok().and_then(|text| serde_json::from_str(&text).ok()) {
            Some(Ask::Control(control)) => {
                ctx.paused.store(control.paused, Ordering::Release);
                ctx.cancel.store(control.cancelled, Ordering::Release);
                if control.suspended {
                    ctx.suspended.store(true, Ordering::Release);
                }
                control_changed();
                let _ = answer.send(None);
            }
            Some(Ask::Answer(choice)) => {
                let _ = answer.send(Some(choice));
            }
            None => break,
        }
    }
    if over.load(Ordering::Acquire) {
        return;
    }
    if let Some(journal) = &ctx.journal {
        journal.detached();
    }
    line.alone.store(true, Ordering::Release);
    if ctx.paused() {
        ctx.suspended.store(true, Ordering::Release);
        control_changed();
    }
    let _ = answer.send(None);
    if !ctx.suspended() && !ctx.cancelled() {
        desk.alone(plan);
    }
}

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

fn inherited(number: i32) -> io::Result<OwnedFd> {
    let quiet = File::options().read(true).write(true).open("/dev/null")?;
    let given = unsafe { BorrowedFd::borrow_raw(number) }.try_clone_to_owned()?;
    if unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&quiet), number) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(given)
}

pub fn serve(desk: &dyn Desk) -> i32 {
    i32::from(work(desk).is_err())
}

fn work(desk: &dyn Desk) -> Result<()> {
    let (answer, answers) = unbounded();
    let suspended = Arc::<AtomicBool>::default();
    pause_when_told(suspended.clone(), answer.clone())?;
    let stream = UnixStream::from(inherited(libc::STDIN_FILENO)?);
    let record = File::from(inherited(libc::STDOUT_FILENO)?);
    let (plan, journal) = Unfinished::adopt(record)?.resume()?;
    let line = Arc::new(Line {
        stream: stream.try_clone()?,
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
    let mut report = std::thread::scope(|scope| {
        scope.spawn(|| listen(&line, &ctx, &plan, &answer, desk, &over));
        let report = catch_unwind(AssertUnwindSafe(|| perform(&plan, &ctx)));
        over.store(true, Ordering::Release);
        let _ = stream.shutdown(Shutdown::Read);
        report
    })
    .map_err(|_| anyhow::anyhow!(STOPPED))?;
    report.again = plan.left_over(&report).map(Box::new);
    let kept_paused = ctx.paused() && line.alone();
    let journal = ctx.journal.take().context("the record is gone")?;
    if report.suspended && kept_paused {
        journal.leave();
    } else {
        journal.conclude(&plan, &report, line.alone());
    }
    if !line.alone() {
        line.catch_up();
        if send(&stream, &Tell::Done(Box::new(report.clone()))).is_ok() {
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
