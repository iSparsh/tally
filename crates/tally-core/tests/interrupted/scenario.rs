use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::journal::{self, Journal};
use tally_core::operations::{ConflictChoice, DeleteTarget, Drafts, OpContext, OpReport};
use tally_core::task::{HistoryDirection, Task};
use tally_core::trash;

pub const SOURCES: &str = "from";
pub const RESULTS: &str = "to";
const STATE: &str = "state";
const TRASH: &str = "trash";
const MADE: SystemTime = SystemTime::UNIX_EPOCH;
const ARCHIVE: &str = "bundle.tar";
const ZIP: &str = "bundle.zip";
const DRAFT: &str = "draft";
pub const DRAFTED: &[u8] = b"a draft";
const FOLDER: &str = "trip";
const REPLACED: &str = "note";
const KEPT: (&str, &str) = ("neighbour", "an unrelated file");
const LARGE: usize = 300 * 1024;

pub type Tree = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Usual,
    Shown,
    Named,
}

pub const MODES: [Mode; 3] = [Mode::Usual, Mode::Shown, Mode::Named];

impl Mode {
    pub fn drafts(self) -> Drafts {
        let usual = Drafts::default();
        match self {
            Self::Usual => usual,
            Self::Shown => Drafts {
                shown_from: 0,
                ..usual
            },
            Self::Named => Drafts {
                nameless: false,
                ..usual
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    CopyReplacing,
    CopyFolderOverFile,
    CopyKeepingBoth,
    MoveReplacing,
    MoveToAnotherDrive,
    MoveMerging,
    Trash,
    Rename,
    RenameOne,
    Extract,
    ExtractZip,
    Compress,
    CompressZip,
    Delete,
    DeleteFromTrash,
    Restore,
    NewFolder,
    NewFile,
    NewLink,
    UndoCopy,
    UndoMove,
    UndoMoveToAnotherDrive,
    UndoTrash,
    RedoTrash,
    UndoRename,
    UndoNewFile,
}

pub const ALL: [Scenario; 26] = [
    Scenario::CopyReplacing,
    Scenario::CopyFolderOverFile,
    Scenario::CopyKeepingBoth,
    Scenario::MoveReplacing,
    Scenario::MoveToAnotherDrive,
    Scenario::MoveMerging,
    Scenario::Trash,
    Scenario::Rename,
    Scenario::RenameOne,
    Scenario::Extract,
    Scenario::ExtractZip,
    Scenario::Compress,
    Scenario::CompressZip,
    Scenario::Delete,
    Scenario::DeleteFromTrash,
    Scenario::Restore,
    Scenario::NewFolder,
    Scenario::NewFile,
    Scenario::NewLink,
    Scenario::UndoCopy,
    Scenario::UndoMove,
    Scenario::UndoMoveToAnotherDrive,
    Scenario::UndoTrash,
    Scenario::RedoTrash,
    Scenario::UndoRename,
    Scenario::UndoNewFile,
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
            Scenario::CopyFolderOverFile => {
                fs::write(self.results().join(FOLDER), "a plain file").unwrap();
            }
            Scenario::MoveMerging => {
                let folder = self.results().join(FOLDER);
                fs::create_dir(&folder).unwrap();
                fs::write(folder.join("ticket"), "already here").unwrap();
            }
            Scenario::Extract => self.pack(ARCHIVE, ArchiveFormat::Tar),
            Scenario::ExtractZip => self.pack(ZIP, ArchiveFormat::Zip),
            _ => (),
        }
    }

    fn pack(&self, name: &str, format: ArchiveFormat) {
        let report = archive::create(
            &self.items(),
            &self.here.join(name),
            format,
            Compression::Fast,
            None,
            &OpContext::default(),
        )
        .unwrap();
        assert!(report.ok());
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
        matches!(
            self,
            Self::MoveToAnotherDrive | Self::UndoMoveToAnotherDrive
        )
    }

    pub fn writes_files(self) -> bool {
        matches!(
            self,
            Self::CopyReplacing
                | Self::CopyFolderOverFile
                | Self::CopyKeepingBoth
                | Self::MoveToAnotherDrive
                | Self::UndoMoveToAnotherDrive
                | Self::Extract
                | Self::ExtractZip
                | Self::NewFile
        )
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

    pub fn deletes(self) -> bool {
        matches!(self, Self::Delete | Self::DeleteFromTrash)
    }

    pub fn replaces(self) -> bool {
        matches!(
            self,
            Self::CopyReplacing
                | Self::CopyFolderOverFile
                | Self::MoveReplacing
                | Self::MoveToAnotherDrive
        )
    }

    fn task(self, world: &World) -> Task {
        let paths = world.items();
        let dest = world.results();
        let [note, photo, trip] = names().map(|name| world.sources().join(name));
        let rename = Task::BatchRename {
            pairs: vec![
                (note.clone(), photo.clone()),
                (photo, note.clone()),
                (trip.clone(), trip.with_file_name("journey")),
            ],
        };
        let new_file = Task::CreateFile {
            parent: world.results(),
            name: DRAFT.into(),
            contents: Arc::from(DRAFTED),
            mode: tally_core::operations::new_file_mode(),
        };
        let trash = Task::Trash {
            paths: paths.clone(),
        };
        let extract = |name: &str| Task::Extract {
            archive: world.here.join(name),
            members: None,
            named: Vec::new(),
            dest: world.results(),
            password: None,
        };
        let compress = |name: &str, format| Task::Compress {
            sources: world.items(),
            dest: world.results().join(name),
            format,
            compression: Compression::Fast,
            password: None,
        };
        let targets = |paths: Vec<PathBuf>| {
            paths
                .into_iter()
                .map(|path| DeleteTarget::local(path).unwrap())
                .collect()
        };
        match self {
            Self::CopyReplacing | Self::CopyFolderOverFile | Self::CopyKeepingBoth => {
                Task::Copy { paths, dest }
            }
            Self::MoveReplacing | Self::MoveToAnotherDrive | Self::MoveMerging => {
                Task::Move { paths, dest }
            }
            Self::Trash => trash,
            Self::Rename => rename,
            Self::RenameOne => Task::Rename {
                path: note,
                name: "letter".into(),
            },
            Self::Extract => extract(ARCHIVE),
            Self::ExtractZip => extract(ZIP),
            Self::Compress => compress(ARCHIVE, ArchiveFormat::Tar),
            Self::CompressZip => compress(ZIP, ArchiveFormat::Zip),
            Self::Delete => Task::Delete {
                targets: targets(paths),
                in_trash: false,
            },
            Self::DeleteFromTrash => {
                done(&trash);
                let trashed = trash::list_items().unwrap().into_iter();
                let trashed = trashed
                    .map(|item| item.trashed_path)
                    .filter(|path| path.starts_with(world.trash()))
                    .collect();
                Task::Delete {
                    targets: targets(trashed),
                    in_trash: true,
                }
            }
            Self::Restore => {
                done(&trash);
                let entries = trash::list_entries().unwrap();
                Task::Restore {
                    items: entries
                        .iter()
                        .filter(|entry| entry.path().starts_with(world.trash()))
                        .map(Into::into)
                        .collect(),
                }
            }
            Self::NewFolder => Task::CreateDir {
                parent: dest,
                name: DRAFT.into(),
            },
            Self::NewFile => new_file,
            Self::NewLink => Task::CreateLink {
                target: note,
                link: dest.join(DRAFT),
                hard: false,
            },
            Self::UndoCopy => undo(&Task::Copy { paths, dest }),
            Self::UndoMove | Self::UndoMoveToAnotherDrive => undo(&Task::Move { paths, dest }),
            Self::UndoTrash => undo(&trash),
            Self::RedoTrash => {
                let Task::History { action, .. } = undo(&trash) else {
                    unreachable!()
                };
                let report = action.reverse().unwrap();
                let (action, _) = action.reconciled(true, &report);
                Task::History {
                    action: action.unwrap(),
                    direction: HistoryDirection::Redo,
                }
            }
            Self::UndoRename => undo(&rename),
            Self::UndoNewFile => undo(&new_file),
        }
    }

    fn answers(self, mode: Mode) -> OpContext {
        let choice = self.choice();
        OpContext {
            drafts: mode.drafts(),
            conflict: Some(Arc::new(move |conflict| match choice {
                ConflictChoice::Merge if !conflict.is_dir => ConflictChoice::Replace,
                ConflictChoice::Replace if conflict.is_dir => ConflictChoice::Merge,
                choice => choice,
            })),
            ..Default::default()
        }
    }

    pub fn start(self, mode: Mode, world: &World) -> impl FnOnce() -> OpReport {
        let task = self.task(world);
        let ctx = OpContext {
            journal: Some(Journal::begin(&task).unwrap()),
            ..self.answers(mode)
        };
        move || carry_out(&task, ctx)
    }

    pub fn recover(self, mode: Mode) {
        for mut record in journal::unfinished() {
            record.tidy().unwrap();
            if record.finished() {
                record.dismiss().unwrap();
                continue;
            }
            let (task, journal) = record.resume().unwrap();
            let ctx = OpContext {
                journal: Some(journal),
                ..self.answers(mode)
            };
            let report = carry_out(&task, ctx);
            assert!(report.failed.is_empty(), "{:?}", report.failed);
        }
    }
}

fn carry_out(task: &Task, mut ctx: OpContext) -> OpReport {
    let report = task.perform(&ctx);
    if let Some(journal) = ctx.journal.take() {
        journal.conclude(task, &report, false);
    }
    report
}

fn done(task: &Task) -> OpReport {
    let report = task.perform(&OpContext::default());
    assert!(report.ok(), "{:?}", report.failed);
    report
}

fn undo(task: &Task) -> Task {
    Task::History {
        action: task.undoable(&done(task)).unwrap(),
        direction: HistoryDirection::Undo,
    }
}

pub fn originals() -> Vec<Vec<u8>> {
    sources()
        .into_iter()
        .map(|(_, contents)| contents)
        .collect()
}
