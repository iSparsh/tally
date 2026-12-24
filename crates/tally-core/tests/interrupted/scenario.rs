use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::journal::{self, Journal, Kind, Plan};
use tally_core::operations::{self, ConflictChoice, OpContext, OpReport};
use tally_core::trash;

pub const SOURCES: &str = "from";
pub const RESULTS: &str = "to";
const STATE: &str = "state";
const TRASH: &str = "trash";
const MADE: SystemTime = SystemTime::UNIX_EPOCH;
const ARCHIVE: &str = "bundle.tar";
const FOLDER: &str = "trip";
const REPLACED: &str = "note";
const KEPT: (&str, &str) = ("neighbour", "an unrelated file");
const LARGE: usize = 300 * 1024;

pub type Tree = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    CopyReplacing,
    CopyKeepingBoth,
    MoveReplacing,
    MoveToAnotherDrive,
    MoveMerging,
    Trash,
    Rename,
    Extract,
    Compress,
}

pub const ALL: [Scenario; 9] = [
    Scenario::CopyReplacing,
    Scenario::CopyKeepingBoth,
    Scenario::MoveReplacing,
    Scenario::MoveToAnotherDrive,
    Scenario::MoveMerging,
    Scenario::Trash,
    Scenario::Rename,
    Scenario::Extract,
    Scenario::Compress,
];

pub struct World {
    pub here: PathBuf,
    pub there: PathBuf,
}

fn sources() -> Vec<(PathBuf, Vec<u8>)> {
    vec![
        (REPLACED.into(), b"the new note".to_vec()),
        ("photo".into(), vec![0x4f; LARGE]),
        (Path::new(FOLDER).join("map"), b"a map".to_vec()),
        (Path::new(FOLDER).join("day/one"), b"day one".to_vec()),
    ]
}

fn names() -> [&'static str; 3] {
    [REPLACED, "photo", FOLDER]
}

pub fn tree(root: &Path) -> Tree {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let path = entry.path().strip_prefix(root).unwrap().to_owned();
            (path, fs::read(entry.path()).unwrap())
        })
        .collect()
}

impl World {
    pub fn sources(&self) -> PathBuf {
        self.here.join(SOURCES)
    }

    pub fn results(&self) -> PathBuf {
        self.there.join(RESULTS)
    }

    pub fn trash(&self) -> PathBuf {
        self.here.join(TRASH)
    }

    pub fn state(&self) -> PathBuf {
        self.here.join(STATE)
    }

    pub fn unfinished(&self) -> usize {
        fs::read_dir(self.state().join("unfinished")).map_or(0, Iterator::count)
    }

    pub fn prepare(&self, scenario: Scenario) {
        for (path, contents) in sources() {
            let path = self.sources().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        for entry in walkdir::WalkDir::new(self.sources()).contents_first(true) {
            let made = fs::File::open(entry.unwrap().path()).unwrap();
            made.set_modified(MADE).unwrap();
        }
        fs::create_dir_all(self.results()).unwrap();
        fs::create_dir_all(self.trash()).unwrap();
        fs::write(self.results().join(KEPT.0), KEPT.1).unwrap();
        match scenario {
            Scenario::CopyReplacing
            | Scenario::CopyKeepingBoth
            | Scenario::MoveReplacing
            | Scenario::MoveToAnotherDrive => {
                fs::write(self.results().join(REPLACED), "the old note").unwrap();
            }
            Scenario::MoveMerging => {
                let folder = self.results().join(FOLDER);
                fs::create_dir(&folder).unwrap();
                fs::write(folder.join("ticket"), "already here").unwrap();
            }
            Scenario::Extract => {
                let report = archive::create(
                    &self.items(),
                    &self.here.join(ARCHIVE),
                    ArchiveFormat::Tar,
                    Compression::Fast,
                    None,
                    &OpContext::default(),
                )
                .unwrap();
                assert!(report.ok());
            }
            Scenario::Trash | Scenario::Rename | Scenario::Compress => (),
        }
    }

    fn items(&self) -> Vec<PathBuf> {
        names()
            .iter()
            .map(|name| self.sources().join(name))
            .collect()
    }
}

impl Scenario {
    pub fn named(name: &str) -> Self {
        ALL.into_iter()
            .find(|scenario| format!("{scenario:?}") == name)
            .unwrap()
    }

    pub fn crosses_drives(self) -> bool {
        self == Self::MoveToAnotherDrive
    }

    pub fn writes_before_removing(self) -> bool {
        matches!(self, Self::MoveToAnotherDrive | Self::CopyReplacing)
    }

    fn choice(self) -> ConflictChoice {
        match self {
            Self::CopyKeepingBoth => ConflictChoice::KeepBoth,
            Self::MoveMerging => ConflictChoice::Merge,
            _ => ConflictChoice::Replace,
        }
    }

    pub fn replaces(self) -> bool {
        matches!(
            self,
            Self::CopyReplacing | Self::MoveReplacing | Self::MoveToAnotherDrive
        )
    }

    fn context(self, world: &World) -> OpContext {
        let (kind, items, destination) = match self {
            Self::CopyReplacing | Self::CopyKeepingBoth => {
                (Kind::Copy, world.items(), Some(world.results()))
            }
            Self::MoveReplacing | Self::MoveToAnotherDrive | Self::MoveMerging => {
                (Kind::Move, world.items(), Some(world.results()))
            }
            Self::Trash => (Kind::Trash, world.items(), None),
            Self::Rename => (Kind::Rename, world.items(), None),
            Self::Extract => (
                Kind::Extract,
                vec![world.here.join(ARCHIVE)],
                Some(world.results()),
            ),
            Self::Compress => (Kind::Compress, world.items(), Some(world.results())),
        };
        let plan = Plan {
            kind,
            items,
            destination,
        };
        OpContext {
            journal: Some(Journal::begin(&plan).unwrap()),
            ..self.answers()
        }
    }

    fn answers(self) -> OpContext {
        let choice = self.choice();
        OpContext {
            conflict: Some(Arc::new(move |conflict| match choice {
                ConflictChoice::Merge if !conflict.is_dir => ConflictChoice::Replace,
                ConflictChoice::Replace if conflict.is_dir => ConflictChoice::Merge,
                choice => choice,
            })),
            ..Default::default()
        }
    }

    pub fn start(self, world: &World) -> impl FnOnce(&World) -> OpReport {
        let ctx = self.context(world);
        move |world| {
            let report = self.run(world, &ctx);
            if let Some(journal) = ctx.journal {
                journal.finish();
            }
            report
        }
    }

    fn run(self, world: &World, ctx: &OpContext) -> OpReport {
        let items = world.items();
        let failed = |error: anyhow::Error| OpReport {
            failed: vec![(PathBuf::new(), format!("{error:#}"))],
            ..Default::default()
        };
        match self {
            Self::CopyReplacing | Self::CopyKeepingBoth => {
                operations::copy(&items, &world.results(), ctx)
            }
            Self::MoveReplacing | Self::MoveToAnotherDrive | Self::MoveMerging => {
                operations::move_paths(&items, &world.results(), ctx)
            }
            Self::Trash => trash::trash_paths(&items, ctx),
            Self::Rename => {
                let [note, photo, trip] = names().map(|name| world.sources().join(name));
                operations::batch_rename(
                    &[
                        (note.clone(), photo.clone()),
                        (photo, note),
                        (trip.clone(), trip.with_file_name("journey")),
                    ],
                    ctx,
                )
                .unwrap_or_else(failed)
            }
            Self::Extract => {
                archive::extract(&world.here.join(ARCHIVE), None, &world.results(), None, ctx)
                    .unwrap_or_else(failed)
            }
            Self::Compress => archive::create(
                &items,
                &world.results().join(ARCHIVE),
                ArchiveFormat::Tar,
                Compression::Fast,
                None,
                ctx,
            )
            .unwrap_or_else(failed),
        }
    }

    pub fn recover(self) {
        for mut record in journal::unfinished() {
            record.tidy().unwrap();
            if record.closed {
                record.forget();
                continue;
            }
            let (plan, journal) = record.resume().unwrap();
            let ctx = OpContext {
                journal: Some(journal),
                ..self.answers()
            };
            let report = match (plan.kind, plan.destination) {
                (Kind::Copy, Some(folder)) => operations::copy(&plan.items, &folder, &ctx),
                (Kind::Move, Some(folder)) => operations::move_paths(&plan.items, &folder, &ctx),
                (Kind::Trash, _) => trash::trash_paths(&plan.items, &ctx),
                _ => OpReport::default(),
            };
            assert!(report.failed.is_empty(), "{:?}", report.failed);
            ctx.journal.unwrap().finish();
        }
    }
}

pub fn originals() -> Vec<Vec<u8>> {
    sources()
        .into_iter()
        .map(|(_, contents)| contents)
        .collect()
}
