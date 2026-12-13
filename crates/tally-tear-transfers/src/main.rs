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
const MERGE_TEST: &str = "transfer-merges";
const WORKER: &str = "--trial-worker";
const SKIP_REPLACES: &str = "skip-replaces";
const CANCEL_DROPPED: &str = "cancel-dropped";
const PROGRESS_CANCEL_DROPPED: &str = "progress-cancel-dropped";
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
const FOLDER: &str = "folder";
const SOURCE_CHILDREN: [(&str, &str); 2] = [("a", "source a"), ("b", "source b")];
const EXISTING_CHILDREN: [(&str, &str); 2] = [("a", "existing a"), ("c", "existing c")];
const NEIGHBOR: (&str, &str) = ("neighbor", "unrelated file");
const OUTSIDE: (&str, &str) = ("outside", "outside file");
const ORIGINAL: &str = "first source";
const EXISTING: &str = "existing destination";
const LOCKED: u32 = 0o555;
const OPEN: u32 = 0o755;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Decision {
    Skip,
    KeepBoth,
    Replace,
    Merge,
}

impl Decision {
    const FILE: [Self; 3] = [Self::Skip, Self::KeepBoth, Self::Replace];
    const FOLDER: [Self; 4] = [Self::Skip, Self::KeepBoth, Self::Replace, Self::Merge];

    fn choice(self) -> ConflictChoice {
        match self {
            Self::Skip => ConflictChoice::Skip,
            Self::KeepBoth => ConflictChoice::KeepBoth,
            Self::Replace => ConflictChoice::Replace,
            Self::Merge => ConflictChoice::Merge,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Item {
    File,
    Folder,
}

impl Item {
    fn name(self) -> &'static str {
        match self {
            Self::File => NAME,
            Self::Folder => FOLDER,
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
    const MERGE: [Self; 5] = [
        Self::Nothing,
        Self::CancelAtDecision,
        Self::CancelWhileCopying,
        Self::ChangeDestination,
        Self::ChangeSource,
    ];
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
    item: Item,
    decision: Decision,
    inner: Decision,
    during: During,
    to: Target,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Action {
    Copy(Transfer),
    Move(Transfer),
    Refill { item: Item },
    Disturb { item: Item },
}

impl Action {
    fn transfer(self) -> Option<(bool, Transfer)> {
        match self {
            Self::Copy(transfer) => Some((false, transfer)),
            Self::Move(transfer) => Some((true, transfer)),
            Self::Refill { .. } | Self::Disturb { .. } => None,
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
type Raced = Option<(Tree, Vec<String>)>;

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
    raced: Vec<String>,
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

    fn refill(&self, folder: &str, item: Item, text: &str) -> io::Result<()> {
        let dir = self.dir(folder);
        match item {
            Item::File => write_over(&dir.join(NAME), text),
            Item::Folder => {
                let folder = dir.join(FOLDER);
                if !folder.exists() {
                    fs::create_dir(&folder)?;
                }
                let children: &[(&str, &str)] = if dir == self.dir(SOURCE) {
                    &SOURCE_CHILDREN
                } else {
                    &EXISTING_CHILDREN[..1]
                };
                for (child, _) in children {
                    write_over(&folder.join(child), &format!("{text} {child}"))?;
                }
                Ok(())
            }
        }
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
        for (side, children) in [(SOURCE, SOURCE_CHILDREN), (DESTINATION, EXISTING_CHILDREN)] {
            let folder = root.join(side).join(FOLDER);
            fs::create_dir(&folder)?;
            for (child, text) in children {
                fs::write(folder.join(child), text)?;
            }
        }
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
                (Some(snapshot), Some(outcome))
            }
            None => {
                let (folder, item, text) = match action {
                    Action::Refill { item } => (SOURCE, item, format!("source {}", self.counter)),
                    Action::Disturb { item } => {
                        (DESTINATION, item, format!("external {}", self.counter))
                    }
                    Action::Copy(_) | Action::Move(_) => unreachable!(),
                };
                self.places.refill(folder, item, &text)?;
                (None, None)
            }
        };
        let (during, raced) = during.flatten().unzip();
        let raced = raced.unwrap_or_default();
        Ok(Reply {
            before,
            during,
            raced,
            after: self.places.snapshot()?,
            outcome,
        })
    }

    fn transfer(&self, moving: bool, transfer: Transfer) -> Result<(Raced, Outcome)> {
        let Transfer {
            item,
            decision,
            inner,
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
                    let child = item == Item::Folder && !conflict.is_dir;
                    let decision = if child { inner } else { decision };
                    let raced = match during {
                        During::CancelAtDecision if !conflict.is_dir => {
                            cancel.store(cancels, Ordering::Relaxed);
                            None
                        }
                        During::ChangeDestination if !conflict.is_dir => {
                            Some(&conflict.destination)
                        }
                        During::ChangeSource if !conflict.is_dir => Some(&conflict.source),
                        _ => None,
                    };
                    if let Some(raced) = raced {
                        if races {
                            let name = raced.file_name().unwrap().to_string_lossy();
                            write_over(raced, &format!("{text} {name}")).unwrap();
                        }
                        let mut snapshot = snapshot.lock().unwrap();
                        let mut paths: Vec<String> =
                            snapshot.take().map(|(_, paths)| paths).unwrap_or_default();
                        paths.push(places.name(raced));
                        *snapshot = Some((places.snapshot().unwrap(), paths));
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
                let enabled = cancels && !self.planted(PROGRESS_CANCEL_DROPPED);
                Arc::new(move |_| cancel.store(enabled, Ordering::Relaxed)) as ProgressFn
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
        let sources = [self.places.dir(SOURCE).join(item.name())];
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

fn write_over(path: &Path, text: &str) -> io::Result<()> {
    let incoming = path.with_file_name(INCOMING);
    fs::write(&incoming, text)?;
    fs::rename(incoming, path)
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

fn base(reply: &Reply) -> Tree {
    let mut out = reply.before.clone();
    let Some(during) = &reply.during else {
        return out;
    };
    for raced in &reply.raced {
        let parts: Vec<&str> = raced.split('/').collect();
        let (last, folders) = parts.split_last().unwrap();
        let mut current = &mut out;
        for folder in folders {
            current = folder_mut(current, folder);
        }
        match get(during, &parts) {
            Some(node) => current.insert((*last).to_owned(), node.clone()),
            None => current.remove(*last),
        };
    }
    out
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
        ..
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
    let base = &base(reply);
    let skip = conflict && decision == Decision::Skip;
    let keep_both = conflict && decision == Decision::KeepBoth;
    let replaced = conflict && decision == Decision::Replace;
    match during {
        During::CancelAtDecision if conflict => {
            expect_eq!("cancel-at-decision-is-cancelled", outcome.cancelled, true);
            return refused("cancel-at-decision-changes-nothing", after, before, outcome);
        }
        During::CancelWhileCopying if (!moving && !skip) || outcome.cancelled => {
            expect_eq!("copy-honors-progress-cancellation", outcome.cancelled, true);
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
    } else if replaced {
        expect_eq!("replace-copy-offers-no-undo", outcome.copied.len(), 0);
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

fn check_external(reply: &Reply, folder: &str, item: Item) -> Result<(), Failure> {
    let mut expected = reply.before.clone();
    let written = get(&reply.after, &[folder, item.name()]).cloned();
    let name = format!("{folder}-write-touches-only-its-item");
    if let Some(node) = written {
        folder_mut(&mut expected, folder).insert(item.name().to_owned(), node);
    }
    expect_eq!(name.as_str(), &reply.after, &expected);
    Ok(())
}

fn folder_at(tree: &Tree, parts: &[&str]) -> Option<Tree> {
    match get(tree, parts) {
        Some(Node::Folder(inner)) => Some(inner.clone()),
        _ => None,
    }
}

fn without(tree: &Tree, folders: [&str; 2]) -> Tree {
    let mut out = tree.clone();
    for folder in folders {
        folder_mut(&mut out, folder).remove(FOLDER);
    }
    out
}

fn check_whole(
    reply: &Reply,
    outcome: &Outcome,
    moving: bool,
    to: &str,
    keep_both: bool,
) -> Result<(), Failure> {
    let before = &reply.before;
    let after = &reply.after;
    if outcome.cancelled {
        return refused("cancelled-folder-publishes-nothing", after, before, outcome);
    }
    let target = if keep_both {
        let added = added_names(before, after, to);
        expect_eq!("keep-both-adds-one-folder", added.len(), 1);
        added[0].clone()
    } else {
        FOLDER.to_owned()
    };
    let mut expected = before.clone();
    let source = get(before, &[SOURCE, FOLDER]).cloned().unwrap();
    folder_mut(&mut expected, to).insert(target.clone(), source);
    if moving {
        folder_mut(&mut expected, SOURCE).remove(FOLDER);
    }
    expect_eq!("whole-folder-published", after, &expected);
    expect_eq!("whole-folder-is-success", outcome.ok, true);
    let record = vec![(path(&[SOURCE, FOLDER]), path(&[to, &target]))];
    if moving {
        expect_eq!(
            "whole-folder-move-recorded",
            (&outcome.completed, &outcome.moved),
            (&record, &record)
        );
    } else {
        expect_eq!("whole-folder-copy-recorded", &outcome.copied, &record);
    }
    Ok(())
}

fn check_merge(
    reply: &Reply,
    outcome: &Outcome,
    moving: bool,
    transfer: Transfer,
) -> Result<(), Failure> {
    let to = transfer.to.folder();
    let before = &reply.before;
    let after = &reply.after;
    if folder_at(before, &[SOURCE, FOLDER]).is_none() {
        return refused("missing-source-changes-nothing", after, before, outcome);
    }
    let existing = folder_at(before, &[to, FOLDER]).is_some();
    if !moving
        && transfer.during == During::CancelWhileCopying
        && (!existing || transfer.decision == Decision::KeepBoth)
    {
        expect_eq!(
            "folder-copy-honors-progress-cancellation",
            outcome.cancelled,
            true
        );
    }
    expect_eq!(
        "asks-about-folder-only-on-conflict",
        outcome.asked.first().cloned(),
        existing.then(|| path(&[to, FOLDER]))
    );
    if !existing {
        return check_whole(reply, outcome, moving, to, false);
    }
    match transfer.decision {
        Decision::Skip => {
            expect_eq!("folder-skip-changes-nothing", after, before);
            expect_eq!("folder-skip-is-success", outcome.ok, true);
            expect_eq!("folder-skip-is-counted", outcome.skipped, 1);
            expect_eq!(
                "folder-skip-records-nothing",
                records_nothing(outcome),
                true
            );
            Ok(())
        }
        Decision::Replace => refused("folder-replace-is-refused", after, before, outcome),
        Decision::KeepBoth => check_whole(reply, outcome, moving, to, true),
        Decision::Merge => check_merged(reply, outcome, moving, transfer),
    }
}

fn check_merged(
    reply: &Reply,
    outcome: &Outcome,
    moving: bool,
    transfer: Transfer,
) -> Result<(), Failure> {
    let to = transfer.to.folder();
    let inner = transfer.inner;
    let after = &reply.after;
    let base = &base(reply);
    let s0 = folder_at(base, &[SOURCE, FOLDER]).unwrap();
    let d0 = folder_at(base, &[to, FOLDER]).unwrap();
    let s1 = folder_at(after, &[SOURCE, FOLDER]);
    let Some(d1) = folder_at(after, &[to, FOLDER]) else {
        return Err(Failure::assert(
            "merge-keeps-destination-folder",
            "the destination folder disappeared",
        ));
    };
    expect_eq!(
        "merge-touches-only-the-two-folders",
        without(after, [SOURCE, to]),
        without(base, [SOURCE, to])
    );
    for (name, old) in &d0 {
        let new = d1.get(name);
        let kept = new == Some(old) || (inner == Decision::Replace && new == s0.get(name));
        expect_eq!(
            "merge-keeps-or-replaces-existing",
            (name, kept),
            (name, true)
        );
    }
    for (name, node) in d1.iter().filter(|(name, _)| !d0.contains_key(*name)) {
        let fresh = s0.get(name) == Some(node);
        let beside = inner == Decision::KeepBoth
            && s0
                .iter()
                .any(|(other, value)| d0.contains_key(other) && value == node);
        expect_eq!(
            "merge-adds-only-source-content",
            (name, fresh || beside),
            (name, true)
        );
    }
    let landed = |name: &String, node: &Node, fresh_only: bool| {
        let at_name = d1.get(name) == Some(node) && (!fresh_only || d0.get(name) != Some(node));
        at_name
            || d1
                .iter()
                .any(|(other, value)| !d0.contains_key(other) && value == node)
    };
    if moving {
        let remaining = s1.clone().unwrap_or_default();
        for (name, node) in &s0 {
            let stays = remaining.get(name) == Some(node);
            expect_eq!(
                "merge-move-loses-nothing",
                (name, stays || landed(name, node, false)),
                (name, true)
            );
            expect_eq!(
                "merge-move-leaves-no-duplicate",
                (name, stays && landed(name, node, true)),
                (name, false)
            );
            if !stays {
                expect_eq!(
                    "merge-move-leaves-no-partial-source",
                    (name, remaining.contains_key(name)),
                    (name, false)
                );
            }
        }
        expect_eq!(
            "merge-move-adds-nothing-to-source",
            remaining.keys().all(|name| s0.contains_key(name)),
            true
        );
    } else {
        expect_eq!("merge-copy-keeps-source", s1.as_ref(), Some(&s0));
    }
    for (source, destination) in outcome.copied.iter().chain(&outcome.moved) {
        let source_parts: Vec<&str> = source.split('/').collect();
        let destination_parts: Vec<&str> = destination.split('/').collect();
        expect_eq!(
            "records-name-published-content",
            (destination, get(after, &destination_parts)),
            (destination, get(base, &source_parts))
        );
    }
    let child_asked = outcome.asked.len() > 1;
    let raced_child = child_asked && reply.during.is_some();
    match transfer.during {
        During::CancelAtDecision if child_asked => {
            expect_eq!("cancel-at-child-is-cancelled", outcome.cancelled, true);
            expect_eq!("cancelled-merge-is-not-success", outcome.ok, false);
            for asked in &outcome.asked[1..] {
                let child = asked.rsplit('/').next().unwrap();
                expect_eq!(
                    "cancel-at-child-leaves-it",
                    (d1.get(child), s1.as_ref().and_then(|s| s.get(child))),
                    (d0.get(child), s0.get(child))
                );
            }
            return Ok(());
        }
        During::CancelWhileCopying if outcome.cancelled => {
            expect_eq!("cancelled-merge-is-not-success", outcome.ok, false);
            return Ok(());
        }
        During::ChangeSource if raced_child && inner != Decision::Skip => {
            expect_eq!("changed-child-source-is-refused", outcome.ok, false);
            return Ok(());
        }
        During::ChangeDestination if raced_child && inner == Decision::Replace => {
            expect_eq!("changed-child-is-not-replaced", outcome.ok, false);
            return Ok(());
        }
        _ => {}
    }
    expect_eq!(
        "uncancelled-merge-is-not-reported-cancelled",
        outcome.cancelled,
        false
    );
    let mut expected = base.clone();
    let mut skipped = 0;
    for (name, node) in &s0 {
        let target = if d0.contains_key(name) {
            match inner {
                Decision::Skip => {
                    skipped += 1;
                    continue;
                }
                Decision::KeepBoth => {
                    let added: Vec<&String> = d1
                        .iter()
                        .filter(|(other, value)| !d0.contains_key(*other) && *value == node)
                        .map(|(other, _)| other)
                        .collect();
                    expect_eq!("keep-both-child-adds-one-name", added.len(), 1);
                    added[0].clone()
                }
                _ => name.clone(),
            }
        } else {
            name.clone()
        };
        if let Some(Node::Folder(folder)) = folder_mut(&mut expected, to).get_mut(FOLDER) {
            folder.insert(target, node.clone());
        }
        if moving
            && let Some(Node::Folder(folder)) = folder_mut(&mut expected, SOURCE).get_mut(FOLDER)
        {
            folder.remove(name);
        }
    }
    if moving && skipped == 0 {
        folder_mut(&mut expected, SOURCE).remove(FOLDER);
    }
    expect_eq!("merge-result", after, &expected);
    expect_eq!("merge-is-success", outcome.ok, true);
    expect_eq!("merge-counts-skips", outcome.skipped, skipped);
    Ok(())
}

struct Suite {
    id: &'static str,
    merges: bool,
}

impl Test for Suite {
    type State = Model;
    type Action = Action;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: self.id.into(),
            description: None,
            max_steps: Some(MAX_STEPS),
            bug: Some(SKIP_REPLACES.into()),
            services: None,
            hosts: vec![self.id.into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host(self.id, TransferHost)
    }

    fn state(&self) -> Model {
        Model::default()
    }

    fn choices(&self, _: &World<'_, Model>) -> Vec<Choice<Action>> {
        let (item, decisions, inners, durings): (_, &[Decision], &[Decision], &[During]) =
            if self.merges {
                (
                    Item::Folder,
                    &Decision::FOLDER,
                    &Decision::FILE,
                    &During::MERGE,
                )
            } else {
                (Item::File, &Decision::FILE, &[Decision::Skip], &During::ALL)
            };
        let mut choices = Vec::new();
        for &decision in decisions {
            for &inner in inners {
                for &during in durings {
                    for to in Target::ALL {
                        let transfer = Transfer {
                            item,
                            decision,
                            inner,
                            during,
                            to,
                        };
                        choices.push(Choice::exact(Action::Copy(transfer)));
                        choices.push(Choice::exact(Action::Move(transfer)));
                    }
                }
            }
        }
        let weight = choices.len() as u32 / 4;
        choices.push(Choice::exact(Action::Refill { item }).weight(weight));
        choices.push(Choice::exact(Action::Disturb { item }).weight(weight));
        choices
    }

    fn act(&self, w: &mut World<'_, Model>, action: Action) -> Result<(), Failure> {
        w.send(self.id, action);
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
            Action::Copy(transfer) | Action::Move(transfer) => {
                let moving = matches!(action, Action::Move(_));
                let outcome = reply
                    .outcome
                    .as_ref()
                    .ok_or_else(|| Failure::assert("reply", "transfer without a report"))?;
                if self.merges {
                    check_merge(&reply, outcome, moving, transfer)?;
                } else {
                    check_transfer(&reply, outcome, moving, transfer)?;
                }
            }
            Action::Refill { item } => check_external(&reply, SOURCE, item)?,
            Action::Disturb { item } => check_external(&reply, DESTINATION, item)?,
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
    tear_host::serve_tests(vec![
        Box::new(Suite {
            id: TEST,
            merges: false,
        }),
        Box::new(Suite {
            id: MERGE_TEST,
            merges: true,
        }),
    ])
    .map_err(|error| anyhow::anyhow!("{error}"))
}
