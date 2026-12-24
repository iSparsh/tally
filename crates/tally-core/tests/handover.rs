use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use tally_core::background::{self, Desk};
use tally_core::journal::{self, Journal, Kind, Plan, Unfinished};
use tally_core::operations::{Conflict, ConflictChoice, OpContext, OpReport};

const WINDOW: &str = "--window";
const OTHER_DRIVE: &str = "/dev/shm";
const LARGE: usize = 48 * 1024 * 1024;
const SMALL: usize = 40;
const DELAYS_MS: [u64; 7] = [0, 2, 5, 9, 15, 25, 45];
const LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(5);
const ASKED: &str = "asked";
const FINISHED: &str = "finished";

struct Notes;

impl Notes {
    fn write(&self, name: &str) {
        fs::write(state().join(name), "").unwrap();
    }
}

impl Desk for Notes {
    fn alone(&self, _: &Plan) {}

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
            there: tempfile::tempdir_in(OTHER_DRIVE).unwrap(),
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

    fn plan(&self) -> Plan {
        let items = self.here.path().join("items");
        Plan {
            kind: self.kind,
            items: vec![items.join("album"), items.join("single")],
            destination: Some(self.there.path().to_owned()),
        }
    }

    fn window(&self) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .arg(WINDOW)
            .arg(if self.kind == Kind::Move {
                "move"
            } else {
                "copy"
            })
            .arg(self.here.path())
            .arg(self.there.path())
            .env("TALLY_STATE_DIR", self.here.path().join("state"))
            .spawn()
            .unwrap()
    }

    fn noted(&self, name: &str) -> bool {
        self.here.path().join("state").join(name).exists()
    }

    fn take_over(&self) -> Vec<Unfinished> {
        journal::take_over_in(&self.records());
        journal::unfinished_in(&self.records())
    }

    fn matches(&self, expected: &[(PathBuf, Vec<u8>)]) {
        assert!(tree(self.there.path()) == expected, "{:?}", self.kind);
        assert_eq!(fs::read_dir(self.records()).unwrap().count(), 0);
        let left = tree(&self.here.path().join("items"));
        assert_eq!(left.is_empty(), self.kind == Kind::Move);
    }
}

fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found: Vec<_> = walkdir::WalkDir::new(root)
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

fn carry(plan: &Plan, journal: Journal, choice: ConflictChoice) -> OpReport {
    let mut ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(move |_| choice)),
        ..Default::default()
    };
    background::run(plan, &mut ctx, || ()).unwrap()
}

fn window(args: &[String]) {
    let place = |at: usize| PathBuf::from(&args[at]);
    let items = place(1).join("items");
    let plan = Plan {
        kind: if args[0] == "move" {
            Kind::Move
        } else {
            Kind::Copy
        },
        items: vec![items.join("album"), items.join("single")],
        destination: Some(place(2)),
    };
    let journal = Journal::begin(&plan).unwrap();
    let mut ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(|_| {
            loop {
                std::thread::park();
            }
        })),
        ..Default::default()
    };
    background::run(&plan, &mut ctx, || ()).unwrap();
}

fn finishes_without_its_window(kind: Kind, delay: Duration) {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    let mut window = place.window();
    wait("the record", || place.records().is_dir());
    std::thread::sleep(delay);
    window.kill().unwrap();
    window.wait().unwrap();
    wait("the copy", || {
        fs::read_dir(place.records()).unwrap().count() == 0
    });
    place.matches(&expected);
}

fn moves_to_the_next_window(kind: Kind, delay: Duration) -> bool {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    let mut window = place.window();
    wait("the record", || place.records().is_dir());
    std::thread::sleep(delay);
    window.kill().unwrap();
    window.wait().unwrap();
    std::thread::sleep(POLL);
    let mut found = place.take_over();
    let Some(mut record) = found.pop() else {
        place.matches(&expected);
        return false;
    };
    assert!(record.paused);
    record.tidy().unwrap();
    let (plan, journal) = record.resume().unwrap();
    let report = carry(&plan, journal, ConflictChoice::Skip);
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(report.copied.len() + report.moved.len(), 2);
    place.matches(&expected);
    true
}

fn survives_losing_its_helper(kind: Kind) {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    let plan = place.plan();
    let journal = Journal::begin_in(&place.records(), &plan).unwrap();
    let mut ctx = OpContext {
        journal: Some(journal),
        progress: Some(Arc::new(|progress| {
            if progress.done_bytes > 0 {
                let children = format!("/proc/self/task/{}/children", std::process::id());
                for pid in fs::read_to_string(children).unwrap().split_whitespace() {
                    unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
                }
            }
        })),
        ..Default::default()
    };
    let report = background::run(&plan, &mut ctx, || ()).unwrap();
    assert!(!report.ok() && !report.failed.is_empty());
    let mut record = place.take_over().pop().unwrap();
    assert!(!record.paused);
    record.tidy().unwrap();
    let (plan, journal) = record.resume().unwrap();
    let report = carry(&plan, journal, ConflictChoice::Skip);
    assert!(report.ok(), "{:?}", report.failed);
    place.matches(&expected);
}

fn keeps_a_question_for_the_next_window() {
    let place = Place::new(Kind::Copy);
    let mut expected = tree(&place.here.path().join("items"));
    let single = place.there.path().join("single");
    fs::write(&single, "already here").unwrap();
    let mut window = place.window();
    wait("the first item", || {
        place.there.path().join("album").exists()
    });
    std::thread::sleep(POLL * 10);
    window.kill().unwrap();
    window.wait().unwrap();
    wait("the question", || place.noted(ASKED));
    assert!(!place.noted(FINISHED));
    assert_eq!(fs::read(&single).unwrap(), b"already here");
    let mut record = place.take_over().pop().unwrap();
    assert!(record.paused);
    record.tidy().unwrap();
    let (plan, journal) = record.resume().unwrap();
    let report = carry(&plan, journal, ConflictChoice::Skip);
    assert!(report.ok());
    assert_eq!((report.skipped, report.copied.len()), (1, 1));
    expected.retain(|(name, _)| name != Path::new("single"));
    expected.push(("single".into(), b"already here".to_vec()));
    place.matches(&expected);
}

fn leaves_newer_records_alone() {
    let place = Place::new(Kind::Copy);
    let journal = Journal::begin_in(&place.records(), &place.plan()).unwrap();
    journal.detached();
    let mut records = fs::read_dir(place.records()).unwrap();
    let path = records.next().unwrap().unwrap().path();
    let text = fs::read_to_string(&path).unwrap();
    let newer = text.replacen("\"version\":1", "\"version\":9", 1);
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
    let plan = place.plan();
    let mut ctx = OpContext {
        journal: Some(Journal::begin_in(&place.records(), &plan).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    ctx.progress = Some(Arc::new(move |_| {
        suspended.store(true, Ordering::Release);
        tally_core::operations::control_changed();
    }));
    let report = background::run(&plan, &mut ctx, || ()).unwrap();
    assert!(report.suspended && report.failed.is_empty());
    let record = place.take_over().pop().unwrap();
    assert!(record.paused);
    let (plan, journal) = record.resume().unwrap();
    assert!(carry(&plan, journal, ConflictChoice::Skip).ok());
    place.matches(&expected);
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
    let mut handed_over = 0;
    for kind in [Kind::Copy, Kind::Move] {
        for delay in DELAYS_MS.map(Duration::from_millis) {
            finishes_without_its_window(kind, delay);
            handed_over += usize::from(moves_to_the_next_window(kind, delay));
        }
        survives_losing_its_helper(kind);
    }
    assert!(handed_over > 0);
    keeps_a_question_for_the_next_window();
    leaves_newer_records_alone();
    pauses_when_the_window_asks();
}
