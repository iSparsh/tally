use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tally_core::{
    operations::{self, HistoryAction, OpContext},
    trash,
};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, expect_eq};
use tempfile::TempDir;

const TEST: &str = "copy-history";
const WORKER: &str = "--trial-worker";
const MERGED: &str = "merged-retry";
const STALE: &str = "stale-receipt";
const MAX_STEPS: u32 = 14;
const FILES: [&str; 2] = ["first", "second"];
const ORIGINAL: [&str; 2] = ["first source", "second source"];
const EXTERNAL: &str = "external replacement";
const NEIGHBOR: &str = "unrelated file";

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Action {
    Copy,
    Replace(usize),
    Remove(usize),
    Undo,
    Redo,
}

#[derive(Clone, Deserialize, Serialize)]
struct Snapshot {
    source: [Option<String>; 2],
    copies: [Option<String>; 2],
    neighbor: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unexpected: Vec<String>,
    trash: Vec<String>,
    undo: Vec<Vec<String>>,
    redo: Vec<Vec<String>>,
}

struct Fixture {
    sources: [PathBuf; 2],
    destination: PathBuf,
    trash: PathBuf,
    bug: Option<String>,
    undo: Vec<HistoryAction>,
    redo: Vec<HistoryAction>,
}

impl Fixture {
    fn open(bug: Option<String>) -> Result<Self> {
        let root = env::current_dir()?.canonicalize()?;
        let source = root.join("source");
        let destination = root.join("destination");
        let trash = root.join("trash");
        ensure!(
            env::var_os("TALLY_TRASH_DIR").as_deref() == Some(trash.as_os_str()),
            "missing isolated Trash override"
        );
        for path in [&source, &destination, &trash] {
            fs::create_dir(path)?;
            ensure!(!operations::is_remote(path), "fixture must be local");
        }
        let topdir = trash::topdir_for(&destination);
        ensure!(
            topdir.metadata()?.dev() == trash.metadata()?.dev(),
            "fixture and Trash must share a filesystem"
        );
        ensure!(
            trash::ensure_trash_root(&topdir)? == trash,
            "fixture must use its own Trash"
        );
        let sources = FILES.map(|name| source.join(name));
        for (path, bytes) in sources.iter().zip(ORIGINAL) {
            fs::write(path, bytes)?;
        }
        fs::write(destination.join("neighbor"), NEIGHBOR)?;
        Ok(Self {
            sources,
            destination,
            trash,
            bug,
            undo: Vec::new(),
            redo: Vec::new(),
        })
    }

    fn act(&mut self, action: Action) -> Result<Snapshot> {
        let ctx = OpContext::default();
        match action {
            Action::Copy => {
                let report = operations::copy(&self.sources, &self.destination, &ctx);
                ensure!(report.ok(), "fixture copy failed: {}", report.summary());
                self.undo.push(HistoryAction::Copy {
                    copies: report.copy_records(),
                });
                self.redo.clear();
            }
            Action::Replace(slot) => {
                let incoming = self.destination.join("incoming");
                fs::write(&incoming, EXTERNAL)?;
                fs::rename(incoming, self.destination.join(FILES[slot]))?;
            }
            Action::Remove(slot) => fs::remove_file(self.destination.join(FILES[slot]))?,
            Action::Undo | Action::Redo => {
                let undo = matches!(action, Action::Undo);
                let (from, to) = if undo {
                    (&mut self.undo, &mut self.redo)
                } else {
                    (&mut self.redo, &mut self.undo)
                };
                if let Some(entry) = from.pop() {
                    let report = if undo {
                        entry.reverse_with(&ctx)?
                    } else {
                        entry.forward(&ctx)?
                    };
                    if self.bug.as_deref() == Some(MERGED) {
                        to.push(entry);
                        return self.snapshot();
                    }
                    let stale = entry.clone();
                    let (mut done, retry) = entry.reconciled(undo, &report);
                    if let (Some(STALE), false, Some(HistoryAction::Copy { copies })) =
                        (self.bug.as_deref(), undo, &mut done)
                        && let HistoryAction::Copy { copies: old } = stale
                    {
                        for copy in copies {
                            if let Some(record) = old
                                .iter()
                                .find(|record| record.destination == copy.destination)
                            {
                                copy.clone_from(record);
                            }
                        }
                    }
                    to.extend(done);
                    from.extend(retry);
                }
            }
        }
        self.snapshot()
    }

    fn snapshot(&self) -> Result<Snapshot> {
        let mut unexpected = Vec::new();
        for entry in fs::read_dir(&self.destination)? {
            let entry = entry?;
            let name = entry.file_name();
            if !entry.file_type()?.is_file()
                || !(name == "neighbor" || FILES.iter().any(|file| name == *file))
            {
                unexpected.push(name.to_string_lossy().into_owned());
            }
        }
        unexpected.sort();
        let mut trash = Vec::new();
        let entries = match fs::read_dir(self.trash.join("files")) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        for entry in entries.into_iter().flatten() {
            let path = entry?.path();
            trash.push(read(&path)?.context("missing or non-file Trash entry")?);
        }
        trash.sort();
        Ok(Snapshot {
            unexpected,
            trash,
            source: [read(&self.sources[0])?, read(&self.sources[1])?],
            copies: [
                read(&self.destination.join(FILES[0]))?,
                read(&self.destination.join(FILES[1]))?,
            ],
            neighbor: read(&self.destination.join("neighbor"))?,
            undo: self.entries(&self.undo),
            redo: self.entries(&self.redo),
        })
    }

    fn entries(&self, stack: &[HistoryAction]) -> Vec<Vec<String>> {
        stack
            .iter()
            .map(|entry| match entry {
                HistoryAction::Copy { copies } => copies
                    .iter()
                    .map(
                        |copy| match copy.destination.strip_prefix(&self.destination) {
                            Ok(name) => name.display().to_string(),
                            Err(_) => copy.destination.display().to_string(),
                        },
                    )
                    .collect(),
                other => vec![other.label().to_owned()],
            })
            .collect()
    }
}

fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn worker(bug: Option<String>) -> Result<()> {
    let mut fixture = Fixture::open(bug)?;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let action = serde_json::from_str(&line?)?;
        let snapshot = fixture.act(action)?;
        serde_json::to_writer(&mut output, &snapshot)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

struct Trial {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    _root: TempDir,
}

impl Trial {
    fn open(bug: Option<&str>) -> Result<Self> {
        let root = tempfile::Builder::new()
            .prefix("tally-tear-")
            .tempdir_in("/tmp")?;
        let path = root.path().canonicalize()?;
        let mut command = Command::new(env::current_exe()?);
        command.arg(WORKER).args(bug);
        let mut child = command
            .current_dir(&path)
            .env_clear()
            .env("HOME", &path)
            .env("XDG_RUNTIME_DIR", &path)
            .env("TALLY_TRASH_DIR", path.join("trash"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            input,
            output,
            _root: root,
        })
    }

    fn act(&mut self, action: Action) -> Result<Snapshot> {
        serde_json::to_writer(&mut self.input, &action)?;
        writeln!(self.input)?;
        let mut line = String::new();
        ensure!(
            self.output.read_line(&mut line)? != 0,
            "isolated trial worker exited"
        );
        serde_json::from_str(&line).context("invalid trial snapshot")
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HistoryHost;

impl Host for HistoryHost {
    type App = Trial;
    type Action = Action;
    type Reply = Snapshot;
    type Snap = ();

    fn open(&self, ctx: &HostCtx) -> Result<Trial, Failure> {
        Trial::open(ctx.bug.as_deref())
            .map_err(|error| Failure::assert("trial-start", error.to_string()))
    }

    fn act(&self, trial: &mut Trial, action: Action, _: &HostCtx) -> Result<Snapshot, Failure> {
        trial
            .act(action)
            .map_err(|error| Failure::assert("trial-worker", error.to_string()))
    }
}

#[derive(Default, Serialize)]
struct Model {
    seen: Option<Snapshot>,
    restored: [bool; 2],
    blocked: [bool; 2],
}

fn replay(
    w: &mut World<'_, Model>,
    before: &Snapshot,
    after: &Snapshot,
    undo: bool,
) -> Result<(), Failure> {
    let (from, to, from_after, to_after) = if undo {
        (&before.undo, &before.redo, &after.undo, &after.redo)
    } else {
        (&before.redo, &before.undo, &after.redo, &after.undo)
    };
    let mut trash = before.trash.clone();
    let mut done = Vec::new();
    let mut pending = Vec::new();
    let (entry, rest) = from
        .split_last()
        .map_or((&[][..], &[][..]), |(e, r)| (&e[..], r));
    let mut touched = [false; 2];
    for name in entry {
        let Some(slot) = FILES.iter().position(|file| file == name) else {
            return Err(Failure::assert(
                "history-entry",
                format!("unknown entry {name}"),
            ));
        };
        touched[slot] = true;
        let was = before.copies[slot].as_deref();
        let now = after.copies[slot].as_deref();
        let finished = match (undo, was) {
            (true, Some(text)) if text == ORIGINAL[slot] => {
                w.emit(
                    if w.state.restored[slot] {
                        "undo-restored"
                    } else {
                        "undo-intact"
                    },
                    slot,
                );
                expect_eq!("intact-copy-removed", now, None::<&str>);
                trash.push(text.to_owned());
                w.state.restored[slot] = false;
                true
            }
            (true, Some(text)) => {
                w.emit("undo-changed", slot);
                expect_eq!("replacement-preserved", now, Some(text));
                false
            }
            (true, None) => {
                w.emit("undo-missing", slot);
                expect_eq!("missing-stays-missing", now, None::<&str>);
                true
            }
            (false, None) => {
                w.emit("redo-recreated", slot);
                expect_eq!("redo-restores-copy", now, Some(ORIGINAL[slot]));
                w.state.restored[slot] = true;
                true
            }
            (false, Some(text)) => {
                w.emit("redo-blocked", slot);
                expect_eq!("blocked-redo-preserves", now, Some(text));
                false
            }
        };
        if finished {
            if std::mem::take(&mut w.state.blocked[slot]) {
                w.emit("cleared-retry", slot);
            }
            done.push(name.clone());
        } else {
            w.state.blocked[slot] = true;
            pending.push(name.clone());
        }
    }
    for slot in 0..2 {
        if !touched[slot] {
            expect_eq!(
                "unrelated-preserved",
                after.copies[slot].as_deref(),
                before.copies[slot].as_deref()
            );
        }
    }
    if !done.is_empty() && !pending.is_empty() {
        w.emit("partial", undo);
    }
    if pending.len() == FILES.len() {
        w.emit("all-blocked", undo);
    }
    trash.sort();
    expect_eq!("trash-receives-intact-copies", after.trash, trash);
    let mut retry = rest.to_vec();
    retry.extend((!pending.is_empty()).then_some(pending));
    let mut moved = to.clone();
    moved.extend((!done.is_empty()).then_some(done));
    expect_eq!("retry-stays-pending", from_after, &retry);
    expect_eq!("success-moves-across", to_after, &moved);
    Ok(())
}

struct CopyHistory;

impl Test for CopyHistory {
    type State = Model;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: TEST.into(),
            description: None,
            max_steps: Some(MAX_STEPS),
            bug: Some(MERGED.into()),
            services: None,
            hosts: vec![TEST.into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host(TEST, HistoryHost)
    }

    fn state(&self) -> Model {
        Model::default()
    }

    fn choices(&self, w: &World<'_, Model>) -> Vec<Choice<Action>> {
        let Some(seen) = &w.state.seen else {
            return vec![Choice::exact(Action::Copy)];
        };
        let mut choices = Vec::new();
        if seen.copies.iter().all(Option::is_none) {
            choices.push(Choice::exact(Action::Copy));
        }
        if !seen.undo.is_empty() {
            choices.push(Choice::exact(Action::Undo).weight(3));
        }
        if !seen.redo.is_empty() {
            choices.push(Choice::exact(Action::Redo).weight(3));
        }
        for (slot, copy) in seen.copies.iter().enumerate() {
            if copy.as_deref() != Some(EXTERNAL) {
                choices.push(Choice::exact(Action::Replace(slot)));
            }
            if copy.is_some() {
                choices.push(Choice::exact(Action::Remove(slot)));
            }
        }
        choices
    }

    fn act(&self, w: &mut World<'_, Model>, action: Action) -> Result<(), Failure> {
        w.send(TEST, action);
        Ok(())
    }

    fn reply(
        &self,
        w: &mut World<'_, Model>,
        sent: &Sent,
        reply: serde_json::Value,
    ) -> Result<(), Failure> {
        let action: Action = sent.decode()?;
        let after: Snapshot = serde_json::from_value(reply)
            .map_err(|error| Failure::assert("snapshot", error.to_string()))?;
        expect_eq!(
            "sources-preserved",
            after.source,
            ORIGINAL.map(|text| Some(text.to_owned()))
        );
        expect_eq!(
            "neighbor-preserved",
            after.neighbor.as_deref(),
            Some(NEIGHBOR)
        );
        expect_eq!(
            "no-unexpected-entries",
            after.unexpected,
            Vec::<String>::new()
        );
        let before = w.state.seen.take();
        match action {
            Action::Copy => {
                if before.as_ref().is_some_and(|seen| !seen.redo.is_empty()) {
                    w.emit("copy-after-undo", ());
                }
                expect_eq!(
                    "copy-round-trip",
                    after.copies,
                    ORIGINAL.map(|text| Some(text.to_owned()))
                );
                let mut recorded = after.undo.last().cloned().unwrap_or_default();
                recorded.sort();
                expect_eq!(
                    "undo-covers-both-copies",
                    recorded,
                    FILES.map(str::to_owned).to_vec()
                );
                let prior_trash = before.as_ref().map_or(&[][..], |s| s.trash.as_slice());
                expect_eq!("copy-leaves-trash", after.trash.as_slice(), prior_trash);
                w.state.restored = [false; 2];
                w.state.blocked = [false; 2];
            }
            Action::Replace(slot) | Action::Remove(slot) => w.state.restored[slot] = false,
            Action::Undo | Action::Redo => {
                let before = before.as_ref().ok_or_else(|| {
                    Failure::assert("history-entry", "history replayed before any copy")
                })?;
                replay(w, before, &after, matches!(action, Action::Undo))?;
            }
        }
        w.state.seen = Some(after);
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() == Some(WORKER.as_ref()) {
        return worker(args.next().map(|bug| bug.to_string_lossy().into_owned()));
    }
    tear_host::serve_tests(vec![Box::new(CopyHistory)]).map_err(|error| anyhow::anyhow!("{error}"))
}
