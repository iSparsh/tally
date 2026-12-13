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
const FILES: [&str; 2] = ["first", "second"];
const ORIGINAL: [&str; 2] = ["first source", "second source"];
const EXTERNAL: &str = "external replacement";
const NEIGHBOR: &str = "unrelated file";

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Action {
    Copy,
    ReplaceFirst,
    ReplaceSecond,
    Undo,
    Redo,
}

impl Action {
    fn replacement(self) -> Option<usize> {
        match self {
            Self::ReplaceFirst => Some(0),
            Self::ReplaceSecond => Some(1),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Snapshot {
    source: [Option<String>; 2],
    copies: [Option<String>; 2],
    neighbor: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unexpected: Vec<String>,
}

struct Fixture {
    sources: [PathBuf; 2],
    destination: PathBuf,
    undo: Vec<HistoryAction>,
    redo: Vec<HistoryAction>,
}

impl Fixture {
    fn open() -> Result<Self> {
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
            Action::ReplaceFirst | Action::ReplaceSecond => {
                let name = FILES[action.replacement().unwrap()];
                let incoming = self.destination.join("incoming");
                fs::write(&incoming, EXTERNAL)?;
                fs::rename(incoming, self.destination.join(name))?;
            }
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
                    let (done, retry) = entry.reconciled(undo, &report);
                    to.extend(done);
                    from.extend(retry);
                }
            }
        }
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
        Ok(Snapshot {
            unexpected,
            source: [read(&self.sources[0])?, read(&self.sources[1])?],
            copies: [
                read(&self.destination.join(FILES[0]))?,
                read(&self.destination.join(FILES[1]))?,
            ],
            neighbor: read(&self.destination.join("neighbor"))?,
        })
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

fn worker() -> Result<()> {
    let mut fixture = Fixture::open()?;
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
    fn open() -> Result<Self> {
        let root = tempfile::Builder::new()
            .prefix("tally-tear-")
            .tempdir_in("/tmp")?;
        let path = root.path().canonicalize()?;
        let mut child = Command::new(env::current_exe()?)
            .arg(WORKER)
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

    fn open(&self, _: &HostCtx) -> Result<Trial, Failure> {
        Trial::open().map_err(|error| Failure::assert("trial-start", error.to_string()))
    }

    fn act(&self, trial: &mut Trial, action: Action, _: &HostCtx) -> Result<Snapshot, Failure> {
        trial
            .act(action)
            .map_err(|error| Failure::assert("trial-worker", error.to_string()))
    }
}

#[derive(Default, Serialize)]
enum Phase {
    #[default]
    Empty,
    Copied,
    Undone,
}

#[derive(Default, Serialize)]
struct Model {
    phase: Phase,
    replacement: Option<usize>,
}

struct CopyHistory;

impl Test for CopyHistory {
    type State = Model;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: TEST.into(),
            description: None,
            max_steps: Some(10),
            bug: None,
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
        let action = match w.state.phase {
            Phase::Empty => return vec![Choice::exact(Action::Copy)],
            Phase::Copied => Action::Undo,
            Phase::Undone => Action::Redo,
        };
        let mut choices = vec![Choice::exact(action)];
        if w.state.replacement.is_none() {
            choices.extend([
                Choice::exact(Action::ReplaceFirst),
                Choice::exact(Action::ReplaceSecond),
            ]);
        }
        choices
    }

    fn act(&self, w: &mut World<'_, Model>, action: Action) -> Result<(), Failure> {
        match action {
            Action::Copy | Action::Redo => w.state.phase = Phase::Copied,
            Action::Undo => w.state.phase = Phase::Undone,
            Action::ReplaceFirst | Action::ReplaceSecond => {
                w.state.replacement = action.replacement();
            }
        }
        w.send(TEST, action);
        Ok(())
    }

    fn reply(
        &self,
        w: &mut World<'_, Model>,
        _: &Sent,
        reply: serde_json::Value,
    ) -> Result<(), Failure> {
        let snapshot: Snapshot = serde_json::from_value(reply)
            .map_err(|error| Failure::assert("snapshot", error.to_string()))?;
        expect_eq!(
            "sources-preserved",
            snapshot.source,
            ORIGINAL.map(|text| Some(text.to_owned()))
        );
        expect_eq!(
            "neighbor-preserved",
            snapshot.neighbor.as_deref(),
            Some(NEIGHBOR)
        );
        expect_eq!(
            "no-unexpected-entries",
            snapshot.unexpected,
            Vec::<String>::new()
        );
        for (index, (actual, original)) in snapshot.copies.iter().zip(ORIGINAL).enumerate() {
            if w.state.replacement == Some(index) {
                expect_eq!("replacement-preserved", actual.as_deref(), Some(EXTERNAL));
            } else {
                let expected = matches!(w.state.phase, Phase::Copied).then_some(original);
                expect_eq!("copy-round-trip", actual.as_deref(), expected);
            }
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    if env::args_os().nth(1).as_deref() == Some(WORKER.as_ref()) {
        return worker();
    }
    tear_host::serve_tests(vec![Box::new(CopyHistory)]).map_err(|error| anyhow::anyhow!("{error}"))
}
