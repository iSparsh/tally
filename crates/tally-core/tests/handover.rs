mod own_home;
mod selection;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use tally_core::background::{self, Desk};
use tally_core::journal::{self, Journal, Kind, Unfinished};
use tally_core::operations::{Conflict, ConflictChoice, OpContext, OpReport};
use tally_core::task::{HistoryDirection, Task};

const WINDOW: &str = "--window";
const LARGE: usize = 48 * 1024 * 1024;
const SMALL: usize = 40;
const LIMIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(5);
const ASKED: &str = "asked";
const FINISHED: &str = "finished";
const TAKEN: &[u8] = b"already here";
const LEAVES_AT_ONCE: &str = "at once";
const LEAVES_WHEN_ASKED: &str = "when asked";

struct Notes;

impl Notes {
    fn write(&self, name: &str) {
        fs::write(state().join(name), "").unwrap();
    }
}

impl Desk for Notes {
    fn alone(&self, _: &Task) {}

    fn asked(&self, _: &Conflict) {
        self.write(ASKED);
    }

    fn finished(&self, _: &OpReport) {
        self.write(FINISHED);
    }

    fn handed_over(&self) {}
}

fn state() -> PathBuf {
    std::env::var_os("TALLY_STATE_DIR").unwrap().into()
}

struct Place {
    here: tempfile::TempDir,
    there: tempfile::TempDir,
    kind: Kind,
}

impl Place {
    fn new(kind: Kind) -> Self {
        let place = Self {
            here: tempfile::tempdir().unwrap(),
            there: tempfile::tempdir_in(own_home::other_drive()).unwrap(),
            kind,
        };
        let album = place.here.path().join("items/album");
        fs::create_dir_all(&album).unwrap();
        fs::create_dir(place.here.path().join("state")).unwrap();
        for at in 0..SMALL {
            fs::write(album.join(format!("{at}")), vec![at as u8; at * 997]).unwrap();
        }
        static BYTES: LazyLock<Vec<u8>> =
            LazyLock::new(|| (0..LARGE).map(|at| (at / 4096 * 31 + at) as u8).collect());
        let large = &*BYTES;
        fs::write(album.join("large"), large).unwrap();
        fs::write(place.here.path().join("items/single"), &large[7..]).unwrap();
        place
    }

    fn records(&self) -> PathBuf {
        self.here.path().join("state/unfinished")
    }

    fn task(&self) -> Task {
        transfer(self.kind, self.here.path(), self.there.path())
    }

    fn window(&self, leaves: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args([WINDOW, leaves])
            .arg(format!("{:?}", self.kind))
            .arg(self.here.path())
            .arg(self.there.path())
            .env("TALLY_STATE_DIR", self.here.path().join("state"))
            .spawn()
            .unwrap()
    }

    fn taken(&self) -> (Tree, Tree) {
        let single = Path::new("single");
        fs::write(self.there.path().join(single), TAKEN).unwrap();
        let all = tree(&self.here.path().join("items"));
        let (stays, mut arrives): (Tree, Tree) =
            all.into_iter().partition(|(name, _)| name == single);
        arrives.push((single.into(), TAKEN.to_vec()));
        (stays, arrives)
    }

    fn noted(&self, name: &str) -> bool {
        self.here.path().join("state").join(name).exists()
    }

    fn take_over(&self) -> Vec<Unfinished> {
        journal::take_over_in(&self.records());
        journal::unfinished_in(&self.records())
    }

    fn matches(&self, stays: &Tree, arrives: &Tree) {
        assert!(&tree(self.there.path()) == arrives, "{:?}", self.kind);
        assert_eq!(fs::read_dir(self.records()).unwrap().count(), 0);
        if self.kind == Kind::Move {
            assert!(&tree(&self.here.path().join("items")) == stays);
        }
    }

    fn finish(&self, waiting: bool) {
        let mut record = self.take_over().pop().unwrap();
        assert_eq!(record.waiting, waiting);
        record.tidy().unwrap();
        let (task, journal) = record.resume().unwrap();
        let report = carry(&task, journal, ConflictChoice::Skip);
        assert!(report.ok(), "{:?}", report.failed);
        let done = report.copied.len() + report.moved.len();
        assert_eq!((report.skipped, done), (1, 1));
    }
}

fn transfer(kind: Kind, here: &Path, there: &Path) -> Task {
    let items = here.join("items");
    let paths = vec![items.join("album"), items.join("single")];
    let dest = there.to_owned();
    if kind == Kind::Move {
        Task::Move { paths, dest }
    } else {
        Task::Copy { paths, dest }
    }
}

type Tree = Vec<(PathBuf, Vec<u8>)>;

fn tree(root: &Path) -> Tree {
    let mut found: Tree = walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let name = entry.path().strip_prefix(root).unwrap().to_owned();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect();
    found.sort();
    found
}

fn wait(what: &str, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < LIMIT, "waited too long: {what}");
        std::thread::sleep(POLL);
    }
}

fn carry(task: &Task, journal: Journal, choice: ConflictChoice) -> OpReport {
    let mut ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(move |_| choice)),
        ..Default::default()
    };
    background::run(task, &mut ctx, || ()).unwrap()
}

fn leave() {
    unsafe { libc::raise(libc::SIGKILL) };
}

fn window(args: &[String]) {
    let kind = if args[1] == format!("{:?}", Kind::Move) {
        Kind::Move
    } else {
        Kind::Copy
    };
    let task = transfer(kind, Path::new(&args[2]), Path::new(&args[3]));
    let mut ctx = OpContext {
        journal: Some(Journal::begin(&task).unwrap()),
        conflict: Some(Arc::new(|_| {
            leave();
            ConflictChoice::Skip
        })),
        ..Default::default()
    };
    if args[0] == LEAVES_AT_ONCE {
        ctx.progress = Some(Arc::new(|_| leave()));
    }
    background::run(&task, &mut ctx, || ()).unwrap();
}

fn finishes_without_its_window(kind: Kind) {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    place.window(LEAVES_AT_ONCE).wait().unwrap();
    wait("the copy", || {
        fs::read_dir(place.records()).unwrap().count() == 0
    });
    place.matches(&Tree::new(), &expected);
}

fn keeps_a_question_for_the_next_window(kind: Kind) {
    let place = Place::new(kind);
    let (stays, arrives) = place.taken();
    place.window(LEAVES_WHEN_ASKED).wait().unwrap();
    wait("the question", || place.noted(ASKED));
    assert!(!place.noted(FINISHED));
    place.finish(true);
    place.matches(&stays, &arrives);
}

fn survives_losing_its_helper(kind: Kind) {
    let place = Place::new(kind);
    let (stays, arrives) = place.taken();
    let task = place.task();
    let mut ctx = OpContext {
        journal: Some(Journal::begin_in(&place.records(), &task).unwrap()),
        conflict: Some(Arc::new(|_| {
            let children = format!("/proc/self/task/{}/children", std::process::id());
            for pid in fs::read_to_string(children).unwrap().split_whitespace() {
                unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
            }
            ConflictChoice::Skip
        })),
        ..Default::default()
    };
    let report = background::run(&task, &mut ctx, || ()).unwrap();
    assert!(!report.ok() && !report.failed.is_empty());
    place.finish(false);
    place.matches(&stays, &arrives);
}

fn leaves_newer_records_alone() {
    let place = Place::new(Kind::Copy);
    let journal = Journal::begin_in(&place.records(), &place.task()).unwrap();
    journal.detached();
    let mut records = fs::read_dir(place.records()).unwrap();
    let path = records.next().unwrap().unwrap().path();
    let text = fs::read_to_string(&path).unwrap();
    let newer = text.replacen("\"version\":4", "\"version\":9", 1);
    assert_ne!(text, newer);
    fs::write(&path, &newer).unwrap();
    assert!(place.take_over().is_empty());
    drop(journal);
    assert!(place.take_over().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);
}

fn pauses_when_the_window_asks() {
    let place = Place::new(Kind::Move);
    let expected = tree(&place.here.path().join("items"));
    let task = place.task();
    let mut ctx = OpContext {
        journal: Some(Journal::begin_in(&place.records(), &task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    ctx.progress = Some(Arc::new(move |_| {
        suspended.store(true, Ordering::Release);
        tally_core::operations::control_changed();
    }));
    let report = background::run(&task, &mut ctx, || ()).unwrap();
    assert!(report.suspended && report.failed.is_empty());
    let record = place.take_over().pop().unwrap();
    assert!(record.waiting);
    let (task, journal) = record.resume().unwrap();
    assert!(carry(&task, journal, ConflictChoice::Skip).ok());
    place.matches(&Tree::new(), &expected);
}

fn carry_single(records: &Path, task: &Task) -> OpReport {
    let mut ctx = OpContext {
        journal: Some(Journal::begin_in(records, task).unwrap()),
        ..Default::default()
    };
    let report = background::run(task, &mut ctx, || ()).unwrap_or_else(|| task.perform(&ctx));
    if let Some(journal) = ctx.journal.take() {
        journal.conclude(task, &report, false);
    }
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(fs::read_dir(records).unwrap().count(), 0);
    report
}

fn undoes_and_redoes_single_steps() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let [folder, before, after] = ["folder", "before", "after"].map(|name| dir.path().join(name));
    fs::write(&before, TAKEN).unwrap();
    let new_folder = Task::CreateDir {
        parent: dir.path().to_owned(),
        name: "folder".into(),
    };
    let rename = Task::Rename {
        path: before.clone(),
        name: "after".into(),
    };
    let applied = || (folder.is_dir(), before.exists(), after.exists());
    for (task, done, undone) in [
        (new_folder, (true, true, false), (false, true, false)),
        (rename, (false, false, true), (false, true, false)),
    ] {
        let report = carry_single(&records, &task);
        assert_eq!(applied(), done);
        let action = task.undoable(&report).unwrap();
        let undo = Task::History {
            action,
            direction: HistoryDirection::Undo,
        };
        let report = carry_single(&records, &undo);
        assert_eq!(applied(), undone);
        let Task::History { action, .. } = undo else {
            unreachable!()
        };
        let (action, _) = action.reconciled(true, &report);
        let redo = Task::History {
            action: action.unwrap(),
            direction: HistoryDirection::Redo,
        };
        carry_single(&records, &redo);
        assert_eq!(applied(), done);
        let _ = fs::remove_dir(&folder);
        let _ = fs::rename(&after, &before);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some(background::FLAG) => std::process::exit(background::serve(&Notes)),
        first => {
            tally_core::worker::enable(std::env::current_exe().unwrap());
            if first == Some(WINDOW) {
                return window(&args[1..]);
            }
        }
    }
    if !selection::Selection::new().run("handover") {
        return;
    }
    for kind in [Kind::Copy, Kind::Move] {
        finishes_without_its_window(kind);
        keeps_a_question_for_the_next_window(kind);
        survives_losing_its_helper(kind);
    }
    leaves_newer_records_alone();
    pauses_when_the_window_asks();
    undoes_and_redoes_single_steps();
}
