use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tally_core::{
    operations::{self, ConflictChoice, OpContext, OpReport, ProgressFn},
    trash,
};
use tear_host::{Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, expect_eq};
use tempfile::TempDir;

const TEST: &str = "transfer-conflicts";
const WORKER: &str = "--trial-worker";
const SKIP_REPLACES: &str = "skip-replaces";
const CANCEL_DROPPED: &str = "cancel-dropped";
const RACE_DROPPED: &str = "race-dropped";
const LOCK_DROPPED: &str = "lock-dropped";
const MAX_STEPS: u32 = 10;
const ROOT_PREFIX: &str = "tally-tear-transfers-";
const ROOT_PARENT: &str = "/tmp";
const ELSEWHERE_PARENT: &str = "/dev/shm";
const ELSEWHERE_VAR: &str = "TALLY_TEAR_ELSEWHERE";
const SOURCE: &str = "source";
const DESTINATION: &str = "destination";
const ELSEWHERE: &str = "elsewhere";
const TRASH: &str = "trash";
const INCOMING: &str = ".incoming";
const NAME: &str = "note";
const NEIGHBOR: (&str, &str) = ("neighbor", "unrelated file");
const OUTSIDE: (&str, &str) = ("outside", "outside file");
const ORIGINAL: &str = "first source";
const EXISTING: &str = "existing destination";
const LOCKED: u32 = 0o555;
const OPEN: u32 = 0o755;
const OTHER_WEIGHT: u32 = 20;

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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum During {
    Nothing,
    CancelAtDecision,
    CancelWhileCopying,
    ChangeDestination,
    ChangeSource,
    LockDestination,
    LockSource,
}

impl During {
    const ALL: [Self; 7] = [
        Self::Nothing,
        Self::CancelAtDecision,
        Self::CancelWhileCopying,
        Self::ChangeDestination,
        Self::ChangeSource,
        Self::LockDestination,
        Self::LockSource,
    ];
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Target {
    Destination,
    Elsewhere,
}

impl Target {
    const ALL: [Self; 2] = [Self::Destination, Self::Elsewhere];

    fn folder(self) -> &'static str {
        match self {
            Self::Destination => DESTINATION,
            Self::Elsewhere => ELSEWHERE,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Transfer {
    decision: Decision,
    during: During,
    to: Target,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Action {
    Copy(Transfer),
    Move(Transfer),
    Refill,
    Disturb,
}

impl Action {
    fn transfer(self) -> Option<(bool, Transfer)> {
        match self {
            Self::Copy(transfer) => Some((false, transfer)),
            Self::Move(transfer) => Some((true, transfer)),
            Self::Refill | Self::Disturb => None,
        }
    }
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
    during: Option<Tree>,
    after: Tree,
    outcome: Option<Outcome>,
}

#[derive(Clone)]
struct Places {
    root: PathBuf,
    elsewhere: PathBuf,
}

impl Places {
    fn dir(&self, folder: &str) -> PathBuf {
        if folder == ELSEWHERE {
            self.elsewhere.clone()
        } else {
            self.root.join(folder)
        }
    }

    fn name(&self, path: &Path) -> String {
        match path.strip_prefix(&self.elsewhere) {
            Ok(inner) => Path::new(ELSEWHERE).join(inner),
            Err(_) => path.strip_prefix(&self.root).unwrap_or(path).to_owned(),
        }
        .to_string_lossy()
        .into_owned()
    }

    fn snapshot(&self) -> io::Result<Tree> {
        let mut out = tree(&self.root)?;
        out.insert(ELSEWHERE.into(), Node::Folder(tree(&self.elsewhere)?));
        Ok(out)
    }

    fn write_over(&self, folder: &str, text: &str) -> io::Result<()> {
        let dir = self.dir(folder);
        let incoming = dir.join(INCOMING);
        fs::write(&incoming, text)?;
        fs::rename(incoming, dir.join(NAME))
    }

    fn set_mode(&self, folder: &str, mode: u32) -> io::Result<()> {
        fs::set_permissions(self.dir(folder), fs::Permissions::from_mode(mode))
    }
}

struct Fixture {
    places: Places,
    plant: Option<String>,
    counter: usize,
}

impl Fixture {
    fn open(plant: Option<String>) -> Result<Self> {
        let root = env::current_dir()?.canonicalize()?;
        let trash = root.join(TRASH);
        ensure!(
            root.parent() == Some(Path::new(ROOT_PARENT))
                && root
                    .file_name()
                    .is_some_and(|name| { name.to_string_lossy().starts_with(ROOT_PREFIX) }),
            "fixture root must be a disposable folder"
        );
        ensure!(
            env::var_os("TALLY_TRASH_DIR").as_deref() == Some(trash.as_os_str()),
            "missing isolated Trash override"
        );
        ensure!(
            env::var_os("HOME").as_deref() == Some(root.as_os_str()),
            "missing isolated home"
        );
        ensure!(
            root.metadata()?.uid() != 0,
            "permission cases need an unprivileged user"
        );
        let elsewhere = PathBuf::from(env::var_os(ELSEWHERE_VAR).context("missing second root")?)
            .canonicalize()?;
        let meta = elsewhere.symlink_metadata()?;
        ensure!(
            elsewhere.parent() == Some(Path::new(ELSEWHERE_PARENT))
                && elsewhere
                    .file_name()
                    .is_some_and(|name| { name.to_string_lossy().starts_with(ROOT_PREFIX) })
                && meta.is_dir()
                && meta.uid() == root.metadata()?.uid()
                && fs::read_dir(&elsewhere)?.next().is_none(),
            "second root must be an empty disposable folder"
        );
        for name in [SOURCE, DESTINATION, TRASH] {
            fs::create_dir(root.join(name))?;
        }
        for path in [root.join(SOURCE), root.join(DESTINATION), elsewhere.clone()] {
            ensure!(!operations::is_remote(&path), "fixture must be local");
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
            places: Places { root, elsewhere },
            plant,
            counter: 0,
        })
    }

    fn planted(&self, name: &str) -> bool {
        self.plant.as_deref() == Some(name)
    }

    fn act(&mut self, action: Action) -> Result<Reply> {
        let before = self.places.snapshot()?;
        self.counter += 1;
        let (during, outcome) = match action.transfer() {
            Some((moving, transfer)) => {
                let (snapshot, outcome) = self.transfer(moving, transfer)?;
                (snapshot, Some(outcome))
            }
            None => {
                let (folder, text) = if matches!(action, Action::Refill) {
                    (SOURCE, format!("source {}", self.counter))
                } else {
                    (DESTINATION, format!("external {}", self.counter))
                };
                self.places.write_over(folder, &text)?;
                (None, None)
            }
        };
        Ok(Reply {
            before,
            during,
            after: self.places.snapshot()?,
            outcome,
        })
    }

    fn transfer(&self, moving: bool, transfer: Transfer) -> Result<(Option<Tree>, Outcome)> {
        let Transfer {
            decision,
            during,
            to,
        } = transfer;
        let asked = Arc::new(Mutex::new(Vec::new()));
        let snapshot = Arc::new(Mutex::new(None));
        let skip_replaces = self.planted(SKIP_REPLACES);
        let cancels = !self.planted(CANCEL_DROPPED);
        let races = !self.planted(RACE_DROPPED);
        let cancel = Arc::new(AtomicBool::new(false));
        let text = format!("racing {}", self.counter);
        let ctx = OpContext {
            cancel: cancel.clone(),
            conflict: Some(Arc::new({
                let asked = asked.clone();
                let snapshot = snapshot.clone();
                let cancel = cancel.clone();
                let places = self.places.clone();
                move |conflict| {
                    asked
                        .lock()
                        .unwrap()
                        .push(places.name(&conflict.destination));
                    let folder = match during {
                        During::CancelAtDecision => {
                            cancel.store(cancels, Ordering::Relaxed);
                            None
                        }
                        During::ChangeDestination => Some(to.folder()),
                        During::ChangeSource => Some(SOURCE),
                        _ => None,
                    };
                    if let Some(folder) = folder {
                        if races {
                            places.write_over(folder, &text).unwrap();
                        }
                        *snapshot.lock().unwrap() = Some(places.snapshot().unwrap());
                    }
                    if skip_replaces && decision == Decision::Skip {
                        ConflictChoice::Replace
                    } else {
                        decision.choice()
                    }
                }
            })),
            progress: (during == During::CancelWhileCopying).then(|| {
                let cancel = cancel.clone();
                Arc::new(move |_| cancel.store(cancels, Ordering::Relaxed)) as ProgressFn
            }),
            ..Default::default()
        };
        let locked = match during {
            During::LockDestination => Some(to.folder()),
            During::LockSource => Some(SOURCE),
            _ => None,
        }
        .filter(|_| !self.planted(LOCK_DROPPED));
        if let Some(folder) = locked {
            self.places.set_mode(folder, LOCKED)?;
        }
        let sources = [self.places.dir(SOURCE).join(NAME)];
        let destination = self.places.dir(to.folder());
        let report = if moving {
            operations::move_paths(&sources, &destination, &ctx)
        } else {
            operations::copy(&sources, &destination, &ctx)
        };
        if let Some(folder) = locked {
            self.places.set_mode(folder, OPEN)?;
        }
        let asked = asked.lock().unwrap().clone();
        let snapshot = snapshot.lock().unwrap().take();
        Ok((snapshot, self.outcome(report, asked)))
    }

    fn outcome(&self, report: OpReport, asked: Vec<String>) -> Outcome {
        let name = |path: &Path| self.places.name(path);
        let pairs =
            |pairs: &[(PathBuf, PathBuf)]| pairs.iter().map(|(a, b)| (name(a), name(b))).collect();
        Outcome {
            ok: report.ok(),
            cancelled: report.cancelled,
            skipped: report.skipped,
            succeeded: report.succeeded,
            failed: report
                .failed
                .iter()
                .map(|(path, why)| format!("{}: {why}", name(path)))
                .collect(),
            asked,
            copied: pairs(&report.copied),
            moved: pairs(&report.moved),
            completed: pairs(&report.completed),
            created: report.created.iter().map(|path| name(path)).collect(),
        }
    }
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
    _roots: [TempDir; 2],
}

impl Trial {
    fn open(plant: Option<&str>) -> Result<Self> {
        let disposable = |parent: &str| {
            tempfile::Builder::new()
                .prefix(ROOT_PREFIX)
                .tempdir_in(parent)
        };
        let root = disposable(ROOT_PARENT)?;
        let elsewhere = disposable(ELSEWHERE_PARENT)?;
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
            .env(ELSEWHERE_VAR, elsewhere.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            input,
            output,
            _roots: [root, elsewhere],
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

fn added_names(base: &Tree, after: &Tree, folder: &str) -> Vec<String> {
    match get(after, &[folder]) {
        Some(Node::Folder(inner)) => inner
            .keys()
            .filter(|name| get(base, &[folder, name]).is_none())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

fn records_nothing(outcome: &Outcome) -> bool {
    outcome.copied.is_empty()
        && outcome.moved.is_empty()
        && outcome.completed.is_empty()
        && outcome.created.is_empty()
}

fn refused(name: &str, after: &Tree, base: &Tree, outcome: &Outcome) -> Result<(), Failure> {
    expect_eq!(name, after, base);
    expect_eq!("refusal-is-not-success", outcome.ok, false);
    expect_eq!("refusal-records-nothing", records_nothing(outcome), true);
    Ok(())
}

fn published(
    base: &Tree,
    after: &Tree,
    to: &str,
    keep_both: bool,
) -> Result<(Tree, String), Failure> {
    let target = if keep_both {
        let added = added_names(base, after, to);
        expect_eq!("keep-both-adds-one-name", added.len(), 1);
        added[0].clone()
    } else {
        NAME.to_owned()
    };
    let source = get(base, &[SOURCE, NAME]).cloned().unwrap();
    let mut expected = base.clone();
    folder_mut(&mut expected, to).insert(target.clone(), source);
    Ok((expected, target))
}

fn check_transfer(
    reply: &Reply,
    outcome: &Outcome,
    moving: bool,
    transfer: Transfer,
) -> Result<(), Failure> {
    let Transfer {
        decision,
        during,
        to,
    } = transfer;
    let to = to.folder();
    let before = &reply.before;
    let after = &reply.after;
    let conflict = get(before, &[to, NAME]).is_some();
    if get(before, &[SOURCE, NAME]).is_none() {
        return refused("missing-source-changes-nothing", after, before, outcome);
    }
    expect_eq!(
        "asks-only-on-conflict",
        outcome.asked.clone(),
        if conflict {
            vec![path(&[to, NAME])]
        } else {
            Vec::new()
        }
    );
    let base = reply.during.as_ref().unwrap_or(before);
    let skip = conflict && decision == Decision::Skip;
    let keep_both = conflict && decision == Decision::KeepBoth;
    let replaced = conflict && decision == Decision::Replace;
    match during {
        During::CancelAtDecision if conflict => {
            expect_eq!("cancel-at-decision-is-cancelled", outcome.cancelled, true);
            return refused("cancel-at-decision-changes-nothing", after, before, outcome);
        }
        During::CancelWhileCopying if outcome.cancelled => {
            return refused(
                "cancel-while-copying-publishes-nothing",
                after,
                before,
                outcome,
            );
        }
        During::ChangeSource if conflict && !skip => {
            return refused("changed-source-is-refused", after, base, outcome);
        }
        During::ChangeDestination if replaced => {
            return refused("changed-destination-is-not-replaced", after, base, outcome);
        }
        During::LockDestination if !skip => {
            return refused("locked-destination-is-refused", after, before, outcome);
        }
        During::LockSource if moving && !skip => {
            expect_eq!("locked-source-move-fails", outcome.ok, false);
            expect_eq!(
                "locked-source-records-nothing",
                records_nothing(outcome),
                true
            );
            expect_eq!(
                "locked-source-keeps-source",
                get(after, &[SOURCE]),
                get(before, &[SOURCE])
            );
            if after != before {
                let (expected, _) = published(before, after, to, keep_both)?;
                expect_eq!(
                    "locked-source-is-refused-or-fully-published",
                    after,
                    &expected
                );
            }
            return Ok(());
        }
        _ => {}
    }
    expect_eq!(
        "uncancelled-is-not-reported-cancelled",
        outcome.cancelled,
        false
    );
    if skip {
        expect_eq!("skip-changes-nothing", after, base);
        expect_eq!("skip-is-success", outcome.ok, true);
        expect_eq!("skip-is-counted", outcome.skipped, 1);
        expect_eq!("skip-records-nothing", records_nothing(outcome), true);
        return Ok(());
    }
    let (mut expected, target) = published(base, after, to, keep_both)?;
    if moving {
        folder_mut(&mut expected, SOURCE).remove(NAME);
    }
    let effect = if keep_both {
        "keep-both-adds-source-beside-existing"
    } else if replaced {
        "replace-publishes-source"
    } else {
        "fresh-transfer-publishes-source"
    };
    expect_eq!(effect, after, &expected);
    expect_eq!("transfer-is-success", outcome.ok, true);
    expect_eq!("transfer-not-skipped", outcome.skipped, 0);
    let source_path = path(&[SOURCE, NAME]);
    let target_path = path(&[to, &target]);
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
            bug: Some(SKIP_REPLACES.into()),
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
            for during in During::ALL {
                for to in Target::ALL {
                    let transfer = Transfer {
                        decision,
                        during,
                        to,
                    };
                    choices.push(Choice::exact(Action::Copy(transfer)));
                    choices.push(Choice::exact(Action::Move(transfer)));
                }
            }
        }
        choices.push(Choice::exact(Action::Refill).weight(OTHER_WEIGHT));
        choices.push(Choice::exact(Action::Disturb).weight(OTHER_WEIGHT));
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
        match action.transfer() {
            Some((moving, transfer)) => {
                let outcome = reply
                    .outcome
                    .as_ref()
                    .ok_or_else(|| Failure::assert("reply", "transfer without a report"))?;
                check_transfer(&reply, outcome, moving, transfer)?;
            }
            None if matches!(action, Action::Refill) => check_external(&reply, SOURCE)?,
            None => check_external(&reply, DESTINATION)?,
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
