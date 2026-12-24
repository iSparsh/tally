mod own_home;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use tally_core::archive::{ArchiveFormat, Compression};
use tally_core::background::{self, Desk};
use tally_core::journal::{self, Journal, Kind, Unfinished};
use tally_core::operations::{Conflict, ConflictChoice, OpContext, OpReport};
use tally_core::task::Task;

const WINDOW: &str = "--window";
const LARGE: usize = 48 * 1024 * 1024;
const SMALL: usize = 40;
const DELAYS_MS: [u64; 7] = [0, 2, 5, 9, 15, 25, 45];
const LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(5);
const ASKED: &str = "asked";
const FINISHED: &str = "finished";
const PACK: &str = "pack";
const UNPACK: &str = "unpack";
const ARCHIVE: &str = "bundle.tar.xz";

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

    fn window(&self) -> Child {
        self.window_for(if self.kind == Kind::Move {
            "move"
        } else {
            "copy"
        })
    }

    fn window_for(&self, work: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .arg(WINDOW)
            .arg(work)
            .arg(self.here.path())
            .arg(self.there.path())
            .env("TALLY_STATE_DIR", self.here.path().join("state"))
            .spawn()
            .unwrap()
    }

    fn record_texts(&self) -> Vec<String> {
        fs::read_dir(self.records())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|record| fs::read_to_string(record.path()).ok())
            .collect()
    }

    fn under_way(&self) -> bool {
        let texts = self.record_texts();
        texts.iter().any(|text| text.contains("\"Started\""))
    }

    fn on_its_own(&self) -> bool {
        let texts = self.record_texts();
        texts.iter().all(|text| text.contains("\"Detached\""))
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

fn packing(work: &str, here: &Path, there: &Path) -> Task {
    let archive = here.join(ARCHIVE);
    if work == PACK {
        Task::Compress {
            sources: vec![here.join("items/album"), here.join("items/single")],
            dest: archive,
            format: ArchiveFormat::TarXz,
            compression: Compression::Fast,
            password: None,
        }
    } else {
        Task::Extract {
            archive,
            members: None,
            named: Vec::new(),
            dest: there.join("out"),
            password: None,
        }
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

fn carry(task: &Task, journal: Journal, choice: ConflictChoice) -> OpReport {
    let mut ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(move |_| choice)),
        ..Default::default()
    };
    background::run(task, &mut ctx, || ()).unwrap()
}

fn window(args: &[String]) {
    let place = |at: usize| PathBuf::from(&args[at]);
    let task = match args[0].as_str() {
        PACK | UNPACK => packing(&args[0], &place(1), &place(2)),
        "move" => transfer(Kind::Move, &place(1), &place(2)),
        _ => transfer(Kind::Copy, &place(1), &place(2)),
    };
    let journal = Journal::begin(&task).unwrap();
    let mut ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(|_| {
            loop {
                std::thread::park();
            }
        })),
        ..Default::default()
    };
    background::run(&task, &mut ctx, || ()).unwrap();
}

fn finishes_without_its_window(kind: Kind, delay: Duration) {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    let mut window = place.window();
    wait("the helper", || place.under_way());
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
    wait("the helper", || place.under_way());
    std::thread::sleep(delay);
    window.kill().unwrap();
    window.wait().unwrap();
    wait("the helper to be alone", || place.on_its_own());
    let mut found = place.take_over();
    let Some(mut record) = found.pop() else {
        place.matches(&expected);
        return false;
    };
    assert!(record.waiting);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let report = carry(&task, journal, ConflictChoice::Skip);
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(report.copied.len() + report.moved.len(), 2);
    place.matches(&expected);
    true
}

fn survives_losing_its_helper(kind: Kind) {
    let place = Place::new(kind);
    let expected = tree(&place.here.path().join("items"));
    let task = place.task();
    let journal = Journal::begin_in(&place.records(), &task).unwrap();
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
    let report = background::run(&task, &mut ctx, || ()).unwrap();
    assert!(!report.ok() && !report.failed.is_empty());
    let mut record = place.take_over().pop().unwrap();
    assert!(!record.waiting);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let report = carry(&task, journal, ConflictChoice::Skip);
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
    assert!(record.waiting);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let report = carry(&task, journal, ConflictChoice::Skip);
    assert!(report.ok());
    assert_eq!((report.skipped, report.copied.len()), (1, 1));
    expected.retain(|(name, _)| name != Path::new("single"));
    expected.push(("single".into(), b"already here".to_vec()));
    place.matches(&expected);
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
    place.matches(&expected);
}

fn joins_an_archive_still_running(place: &Place, work: &str) {
    let mut window = place.window_for(work);
    wait("the helper", || place.under_way());
    window.kill().unwrap();
    window.wait().unwrap();
    wait("a job to join", || {
        !journal::running_in(&place.records()).is_empty()
    });
    assert!(place.take_over().is_empty());
    let running = journal::running_in(&place.records()).remove(0);
    let seen = Arc::new(AtomicU64::new(0));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let seen = seen.clone();
            move |progress| {
                seen.fetch_max(progress.done_bytes, Ordering::Relaxed);
            }
        })),
        ..Default::default()
    };
    let report = background::attach(&running, &ctx, || ()).unwrap();
    assert!(report.ok(), "{:?}", report.failed);
    assert!(seen.load(Ordering::Relaxed) > 0);
    wait("the record to go", || {
        fs::read_dir(place.records()).unwrap().count() == 0
    });
    assert!(!place.noted(FINISHED));
}

fn packs_and_unpacks_across_windows() {
    let place = Place::new(Kind::Copy);
    joins_an_archive_still_running(&place, PACK);
    joins_an_archive_still_running(&place, UNPACK);
    let expected = tree(&place.here.path().join("items"));
    assert!(tree(&place.there.path().join("out")) == expected);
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
    packs_and_unpacks_across_windows();
    pauses_when_the_window_asks();
}
