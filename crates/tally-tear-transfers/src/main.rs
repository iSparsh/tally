use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tally_core::{
    operations::{self, ConflictChoice, OpContext, OpReport},
    trash,
};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, expect_eq};
use tempfile::TempDir;

const TEST: &str = "transfer-conflicts";
const WORKER: &str = "--trial-worker";
const PLANT: &str = "skip-replaces";
const MAX_STEPS: u32 = 8;
const SOURCE: &str = "source";
const DESTINATION: &str = "destination";
const TRASH: &str = "trash";
const NAME: &str = "note";
const NEIGHBOR: (&str, &str) = ("neighbor", "unrelated file");
const OUTSIDE: (&str, &str) = ("outside", "outside file");
const ORIGINAL: &str = "first source";
const EXISTING: &str = "existing destination";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Decision {
    Skip,
    KeepBoth,
    Replace,
}

impl Decision {
    const ALL: [Self; 3] = [Self::Skip, Self::KeepBoth, Self::Replace];

    fn choice(self) -> ConflictChoice {
        match self {
            Self::Skip => ConflictChoice::Skip,
            Self::KeepBoth => ConflictChoice::KeepBoth,
            Self::Replace => ConflictChoice::Replace,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Action {
    Copy { decision: Decision },
    Move { decision: Decision },
    Refill,
    Disturb,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Node {
    File(String),
    Folder(Tree),
    Link(String),
    Other,
}

type Tree = BTreeMap<String, Node>;

#[derive(Debug, Default, Deserialize, Serialize)]
struct Outcome {
    ok: bool,
    cancelled: bool,
    skipped: usize,
    succeeded: usize,
    failed: Vec<String>,
    asked: Vec<String>,
    copied: Vec<(String, String)>,
    moved: Vec<(String, String)>,
    completed: Vec<(String, String)>,
    created: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Reply {
    before: Tree,
    after: Tree,
    outcome: Option<Outcome>,
}

struct Fixture {
    root: PathBuf,
    plant: Option<String>,
    counter: usize,
}

impl Fixture {
    fn open(plant: Option<String>) -> Result<Self> {
        let root = env::current_dir()?.canonicalize()?;
        let trash = root.join(TRASH);
        ensure!(
            env::var_os("TALLY_TRASH_DIR").as_deref() == Some(trash.as_os_str()),
            "missing isolated Trash override"
        );
        ensure!(
            env::var_os("HOME").as_deref() == Some(root.as_os_str()),
            "missing isolated home"
        );
        for name in [SOURCE, DESTINATION, TRASH] {
            fs::create_dir(root.join(name))?;
            ensure!(
                !operations::is_remote(&root.join(name)),
                "fixture must be local"
            );
        }
        ensure!(
            trash::home_trash() == trash,
            "fixture must use its own Trash"
        );
        ensure!(
            trash::ensure_trash_root(&trash::topdir_for(&root.join(DESTINATION)))? == trash,
            "fixture must use its own Trash"
        );
        fs::write(root.join(SOURCE).join(NAME), ORIGINAL)?;
        fs::write(root.join(DESTINATION).join(NAME), EXISTING)?;
        fs::write(root.join(DESTINATION).join(NEIGHBOR.0), NEIGHBOR.1)?;
        fs::write(root.join(OUTSIDE.0), OUTSIDE.1)?;
        Ok(Self {
            root,
            plant,
            counter: 0,
        })
    }

    fn act(&mut self, action: Action) -> Result<Reply> {
        let before = tree(&self.root)?;
        let outcome = match action {
            Action::Copy { decision } | Action::Move { decision } => {
                Some(self.transfer(matches!(action, Action::Move { .. }), decision))
            }
            Action::Refill | Action::Disturb => {
                self.counter += 1;
                let (folder, text) = if matches!(action, Action::Refill) {
                    (SOURCE, format!("source {}", self.counter))
                } else {
                    (DESTINATION, format!("external {}", self.counter))
                };
                let incoming = self.root.join("incoming");
                fs::write(&incoming, text)?;
                fs::rename(incoming, self.root.join(folder).join(NAME))?;
                None
            }
        };
        Ok(Reply {
            before,
            after: tree(&self.root)?,
            outcome,
        })
    }

    fn transfer(&self, moving: bool, decision: Decision) -> Outcome {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let planted = self.plant.as_deref() == Some(PLANT);
        let ctx = OpContext {
            conflict: Some(Arc::new({
                let asked = asked.clone();
                let root = self.root.clone();
                move |conflict| {
                    asked
                        .lock()
                        .unwrap()
                        .push(relative(&root, &conflict.destination));
                    if planted && decision == Decision::Skip {
                        ConflictChoice::Replace
                    } else {
                        decision.choice()
                    }
                }
            })),
            ..Default::default()
        };
        let sources = [self.root.join(SOURCE).join(NAME)];
        let destination = self.root.join(DESTINATION);
        let report = if moving {
            operations::move_paths(&sources, &destination, &ctx)
        } else {
            operations::copy(&sources, &destination, &ctx)
        };
        let asked = asked.lock().unwrap().clone();
        self.outcome(report, asked)
    }

    fn outcome(&self, report: OpReport, asked: Vec<String>) -> Outcome {
        let pairs = |pairs: &[(PathBuf, PathBuf)]| {
            pairs
                .iter()
                .map(|(a, b)| (relative(&self.root, a), relative(&self.root, b)))
                .collect()
        };
        Outcome {
            ok: report.ok(),
            cancelled: report.cancelled,
            skipped: report.skipped,
            succeeded: report.succeeded,
            failed: report
                .failed
                .iter()
                .map(|(path, why)| format!("{}: {why}", relative(&self.root, path)))
                .collect(),
            asked,
            copied: pairs(&report.copied),
            moved: pairs(&report.moved),
            completed: pairs(&report.completed),
            created: report
                .created
                .iter()
                .map(|path| relative(&self.root, path))
                .collect(),
        }
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn tree(dir: &Path) -> io::Result<Tree> {
    let mut out = Tree::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let node = if kind.is_symlink() {
            Node::Link(fs::read_link(&path)?.to_string_lossy().into_owned())
        } else if kind.is_dir() {
            Node::Folder(tree(&path)?)
        } else if kind.is_file() {
            Node::File(fs::read_to_string(&path)?)
        } else {
            Node::Other
        };
        out.insert(entry.file_name().to_string_lossy().into_owned(), node);
    }
    Ok(out)
}

fn worker(plant: Option<String>) -> Result<()> {
    let mut fixture = Fixture::open(plant)?;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let action = serde_json::from_str(&line?)?;
        let reply = fixture.act(action)?;
        serde_json::to_writer(&mut output, &reply)?;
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
    fn open(plant: Option<&str>) -> Result<Self> {
        let root = tempfile::Builder::new()
            .prefix("tally-tear-transfers-")
            .tempdir_in("/tmp")?;
        let path = root.path().canonicalize()?;
        let xdg = path.join(".xdg");
        let mut command = Command::new(env::current_exe()?);
        command
            .arg(WORKER)
            .args(plant)
            .current_dir(&path)
            .env_clear()
            .env("HOME", &path)
            .env("XDG_RUNTIME_DIR", &path)
            .env("XDG_DATA_HOME", xdg.join("data"))
            .env("XDG_CONFIG_HOME", xdg.join("config"))
            .env("XDG_CACHE_HOME", xdg.join("cache"))
            .env("XDG_STATE_HOME", xdg.join("state"))
            .env("TALLY_TRASH_DIR", path.join(TRASH))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            input,
            output,
            _root: root,
        })
    }

    fn act(&mut self, action: Action) -> Result<Reply> {
        serde_json::to_writer(&mut self.input, &action)?;
        writeln!(self.input)?;
        let mut line = String::new();
        ensure!(
            self.output.read_line(&mut line)? != 0,
            "isolated trial worker exited"
        );
        serde_json::from_str(&line).context("invalid trial reply")
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TransferHost;

impl Host for TransferHost {
    type App = Trial;
    type Action = Action;
    type Reply = Reply;
    type Snap = ();

    fn open(&self, ctx: &HostCtx) -> Result<Trial, Failure> {
        Trial::open(ctx.bug.as_deref())
            .map_err(|error| Failure::assert("trial-start", error.to_string()))
    }

    fn act(&self, trial: &mut Trial, action: Action, _: &HostCtx) -> Result<Reply, Failure> {
        trial
            .act(action)
            .map_err(|error| Failure::assert("trial-worker", error.to_string()))
    }
}

#[derive(Default, Serialize)]
struct Model {
    last: Option<Tree>,
}

fn path(parts: &[&str]) -> String {
    parts.join("/")
}

fn get<'a>(tree: &'a Tree, parts: &[&str]) -> Option<&'a Node> {
    let (last, folders) = parts.split_last()?;
    let mut current = tree;
    for folder in folders {
        match current.get(*folder)? {
            Node::Folder(inner) => current = inner,
            _ => return None,
        }
    }
    current.get(*last)
}

fn folder_mut<'a>(tree: &'a mut Tree, name: &str) -> &'a mut Tree {
    match tree.get_mut(name) {
        Some(Node::Folder(inner)) => inner,
        _ => panic!("fixture folder {name} is missing"),
    }
}

fn check_transfer(
    reply: &Reply,
    outcome: &Outcome,
    moving: bool,
    decision: Decision,
) -> Result<(), Failure> {
    let before = &reply.before;
    let after = &reply.after;
    let Some(source) = get(before, &[SOURCE, NAME]).cloned() else {
        expect_eq!("missing-source-changes-nothing", after, before);
        expect_eq!("missing-source-is-not-success", outcome.ok, false);
        return Ok(());
    };
    let conflict = get(before, &[DESTINATION, NAME]).is_some();
    let mut expected = before.clone();
    if conflict && decision == Decision::Skip {
        expect_eq!("skip-changes-nothing", after, before);
        expect_eq!("skip-is-success", outcome.ok, true);
        expect_eq!("skip-is-counted", outcome.skipped, 1);
        expect_eq!(
            "skip-records-nothing",
            [&outcome.copied, &outcome.moved, &outcome.completed],
            [&Vec::<(String, String)>::new(); 3]
        );
        return Ok(());
    }
    let target = if conflict && decision == Decision::KeepBoth {
        let added: Vec<&String> = get(after, &[DESTINATION])
            .and_then(|node| match node {
                Node::Folder(inner) => Some(inner),
                _ => None,
            })
            .map(|inner| {
                inner
                    .keys()
                    .filter(|name| get(before, &[DESTINATION, name]).is_none())
                    .collect()
            })
            .unwrap_or_default();
        expect_eq!("keep-both-adds-one-name", added.len(), 1);
        added[0].clone()
    } else {
        NAME.to_owned()
    };
    folder_mut(&mut expected, DESTINATION).insert(target.clone(), source.clone());
    if moving {
        folder_mut(&mut expected, SOURCE).remove(NAME);
    }
    let effect = match (conflict, decision) {
        (false, _) => "fresh-transfer-publishes-source",
        (true, Decision::KeepBoth) => "keep-both-adds-source-beside-existing",
        _ => "replace-publishes-source",
    };
    expect_eq!(effect, after, &expected);
    expect_eq!("transfer-is-success", outcome.ok, true);
    expect_eq!("transfer-not-skipped", outcome.skipped, 0);
    let source_path = path(&[SOURCE, NAME]);
    let target_path = path(&[DESTINATION, &target]);
    let replaced = conflict && decision == Decision::Replace;
    if moving && replaced {
        expect_eq!("replace-move-offers-no-undo", outcome.moved.len(), 0);
    }
    let records = if moving && replaced {
        vec![outcome.completed.clone()]
    } else if moving {
        vec![outcome.completed.clone(), outcome.moved.clone()]
    } else if replaced {
        vec![
            outcome
                .created
                .iter()
                .map(|created| (source_path.clone(), created.clone()))
                .collect(),
        ]
    } else {
        vec![outcome.copied.clone()]
    };
    for record in records {
        expect_eq!(
            "completion-names-published-path",
            record,
            vec![(source_path.clone(), target_path.clone())]
        );
    }
    Ok(())
}

fn check_external(reply: &Reply, folder: &str) -> Result<(), Failure> {
    let mut expected = reply.before.clone();
    let written = get(&reply.after, &[folder, NAME]).cloned();
    let name = format!("{folder}-write-touches-only-its-file");
    if let Some(node) = written {
        folder_mut(&mut expected, folder).insert(NAME.to_owned(), node);
    }
    expect_eq!(name.as_str(), &reply.after, &expected);
    Ok(())
}

struct TransferConflicts;

impl Test for TransferConflicts {
    type State = Model;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: TEST.into(),
            description: None,
            max_steps: Some(MAX_STEPS),
            bug: Some(PLANT.into()),
            services: None,
            hosts: vec![TEST.into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host(TEST, TransferHost)
    }

    fn state(&self) -> Model {
        Model::default()
    }

    fn choices(&self, _: &World<'_, Model>) -> Vec<Choice<Action>> {
        let mut choices = Vec::new();
        for decision in Decision::ALL {
            choices.push(Choice::exact(Action::Copy { decision }));
            choices.push(Choice::exact(Action::Move { decision }));
        }
        choices.push(Choice::exact(Action::Refill).weight(2));
        choices.push(Choice::exact(Action::Disturb).weight(2));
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
        let reply: Reply = serde_json::from_value(reply)
            .map_err(|error| Failure::assert("reply", error.to_string()))?;
        if let Some(last) = &w.state.last {
            expect_eq!("nothing-changes-between-steps", &reply.before, last);
        }
        expect_eq!(
            "unrelated-paths-preserved",
            (
                get(&reply.after, &[OUTSIDE.0]),
                get(&reply.after, &[DESTINATION, NEIGHBOR.0]),
                get(&reply.after, &[TRASH]),
            ),
            (
                Some(&Node::File(OUTSIDE.1.into())),
                Some(&Node::File(NEIGHBOR.1.into())),
                Some(&Node::Folder(Tree::new())),
            )
        );
        match action {
            Action::Copy { decision } | Action::Move { decision } => {
                let outcome = reply
                    .outcome
                    .as_ref()
                    .ok_or_else(|| Failure::assert("reply", "transfer without a report"))?;
                check_transfer(
                    &reply,
                    outcome,
                    matches!(action, Action::Move { .. }),
                    decision,
                )?;
            }
            Action::Refill => check_external(&reply, SOURCE)?,
            Action::Disturb => check_external(&reply, DESTINATION)?,
        }
        w.state.last = Some(reply.after);
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    if args.next().as_deref() == Some(WORKER) {
        return worker(args.next());
    }
    tear_host::serve_tests(vec![Box::new(TransferConflicts)])
        .map_err(|error| anyhow::anyhow!("{error}"))
}
