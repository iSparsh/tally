use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::Entry;
use crate::archive::{self, ArchiveFormat, Compression};
use crate::journal::{Before, Kind};
use crate::operations::{
    self, DeleteTarget, HistoryAction, OpContext, OpReport, is_remote, written,
};
use crate::trash::{self, TrashItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryDirection {
    Undo,
    Redo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Restoring {
    pub target: DeleteTarget,
    pub is_dir: bool,
    pub size: u64,
    pub volume_device: Option<u64>,
    #[serde(with = "written")]
    pub held_at: Option<PathBuf>,
}

impl From<&Entry> for Restoring {
    fn from(entry: &Entry) -> Self {
        Self {
            target: DeleteTarget::selected(entry),
            is_dir: entry.is_dir(),
            size: entry.size,
            volume_device: (entry.dev != 0).then_some(entry.dev),
            held_at: entry.real_path().map(Path::to_owned),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Retry {
    pub task: Task,
    #[serde(with = "written")]
    pub begun: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Task {
    Copy {
        #[serde(with = "written")]
        paths: Vec<PathBuf>,
        #[serde(with = "written")]
        dest: PathBuf,
    },
    Move {
        #[serde(with = "written")]
        paths: Vec<PathBuf>,
        #[serde(with = "written")]
        dest: PathBuf,
    },
    Trash {
        #[serde(with = "written")]
        paths: Vec<PathBuf>,
    },
    Restore {
        items: Vec<Restoring>,
    },
    Delete {
        targets: Vec<DeleteTarget>,
        in_trash: bool,
    },
    CreateDir {
        #[serde(with = "written")]
        parent: PathBuf,
        name: String,
    },
    CreateFile {
        #[serde(with = "written")]
        parent: PathBuf,
        name: String,
        #[serde(with = "written")]
        contents: Arc<[u8]>,
        #[serde(default = "operations::new_file_mode")]
        mode: u32,
    },
    CreateLink {
        #[serde(with = "written")]
        target: PathBuf,
        #[serde(with = "written")]
        link: PathBuf,
        hard: bool,
    },
    Rename {
        #[serde(with = "written")]
        path: PathBuf,
        name: String,
    },
    BatchRename {
        #[serde(with = "written")]
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Compress {
        #[serde(with = "written")]
        sources: Vec<PathBuf>,
        #[serde(with = "written")]
        dest: PathBuf,
        format: ArchiveFormat,
        compression: Compression,
        #[serde(skip)]
        password: Option<String>,
    },
    Extract {
        #[serde(with = "written")]
        archive: PathBuf,
        members: Option<Vec<String>>,
        #[serde(default)]
        named: Vec<(String, String)>,
        #[serde(with = "written")]
        dest: PathBuf,
        #[serde(skip)]
        password: Option<String>,
    },
    Chmod {
        target: DeleteTarget,
        seen: u32,
        mode: u32,
    },
    Chown {
        target: DeleteTarget,
        owner: Option<u32>,
        group: Option<u32>,
    },
    History {
        action: HistoryAction,
        direction: HistoryDirection,
    },
}

impl Task {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Copy { .. } => Kind::Copy,
            Self::Move { .. } => Kind::Move,
            Self::Trash { .. } => Kind::Trash,
            Self::Restore { .. } => Kind::Restore,
            Self::Delete { .. } => Kind::Delete,
            Self::CreateDir { .. } | Self::CreateFile { .. } | Self::CreateLink { .. } => {
                Kind::Create
            }
            Self::Rename { .. } | Self::BatchRename { .. } => Kind::Rename,
            Self::Compress { .. } => Kind::Compress,
            Self::Extract { .. } => Kind::Extract,
            Self::Chmod { .. } => Kind::Chmod,
            Self::Chown { .. } => Kind::Chown,
            Self::History { direction, .. } => match direction {
                HistoryDirection::Undo => Kind::Undo,
                HistoryDirection::Redo => Kind::Redo,
            },
        }
    }

    pub fn items(&self) -> Vec<PathBuf> {
        match self {
            Self::Copy { paths, .. } | Self::Move { paths, .. } | Self::Trash { paths } => {
                paths.clone()
            }
            Self::Restore { items } => items.iter().map(|item| item.target.path.clone()).collect(),
            Self::Delete { targets, .. } => {
                targets.iter().map(|target| target.path.clone()).collect()
            }
            Self::CreateDir { parent, name } | Self::CreateFile { parent, name, .. } => {
                vec![parent.join(name)]
            }
            Self::CreateLink { link, .. } => vec![link.clone()],
            Self::Rename { path, .. } => vec![path.clone()],
            Self::BatchRename { pairs } => pairs.iter().map(|(from, _)| from.clone()).collect(),
            Self::Compress { sources, .. } => sources.clone(),
            Self::Extract { archive, .. } => vec![archive.clone()],
            Self::Chmod { target, .. } | Self::Chown { target, .. } => vec![target.path.clone()],
            Self::History { .. } => Vec::new(),
        }
    }

    pub fn destination(&self) -> Option<&Path> {
        match self {
            Self::Copy { dest, .. } | Self::Move { dest, .. } | Self::Extract { dest, .. } => {
                Some(dest)
            }
            Self::Compress { dest, .. } => dest.parent(),
            _ => None,
        }
    }

    pub fn password(&self) -> Option<&str> {
        match self {
            Self::Compress { password, .. } | Self::Extract { password, .. } => password.as_deref(),
            _ => None,
        }
    }

    pub fn archive(&self) -> Option<&Path> {
        match self {
            Self::Compress { dest, .. } => Some(dest),
            Self::Extract { archive, .. } => Some(archive),
            _ => None,
        }
    }

    pub fn unlock(&mut self, secret: Option<String>) {
        if let Self::Compress { password, .. } | Self::Extract { password, .. } = self {
            *password = secret;
        }
    }

    pub fn keeps_running(&self) -> bool {
        matches!(self, Self::Compress { .. } | Self::Extract { .. })
    }

    pub(crate) fn single_step(&self) -> bool {
        matches!(
            self,
            Self::CreateDir { .. }
                | Self::CreateFile { .. }
                | Self::CreateLink { .. }
                | Self::Rename { .. }
                | Self::BatchRename { .. }
                | Self::Chmod { .. }
                | Self::Chown { .. }
        ) && !self.items().iter().any(|item| is_remote(item))
    }

    pub fn destroys(&self) -> bool {
        matches!(self, Self::Delete { .. })
    }

    pub(crate) fn reachable(&self) -> bool {
        let sources = match self {
            Self::Copy { .. }
            | Self::Move { .. }
            | Self::Trash { .. }
            | Self::Delete { .. }
            | Self::Compress { .. }
            | Self::Extract { .. } => self.items(),
            _ => Vec::new(),
        };
        let landing = match self {
            Self::Extract { dest, .. } if !dest.is_dir() => dest.parent(),
            _ => self.destination(),
        };
        let places: HashSet<&Path> = sources
            .iter()
            .filter_map(|path| path.parent())
            .chain(landing)
            .collect();
        places.into_iter().all(operations::is_folder)
    }

    pub fn left(&self, before: &Before) -> Self {
        let mut task = self.clone();
        let waits = |path: &Path| !before.done.contains(path);
        let there = |path: &Path| {
            waits(path) && (!before.started || is_remote(path) || path.symlink_metadata().is_ok())
        };
        match &mut task {
            Self::Copy { paths, .. } => paths.retain(|path| waits(path)),
            Self::Move { paths, .. } | Self::Trash { paths } => paths.retain(|path| there(path)),
            Self::Delete { targets, in_trash } => {
                targets.retain(|target| (*in_trash && waits(&target.path)) || there(&target.path))
            }
            Self::Restore { items } => items.retain(|item| there(&item.target.path)),
            _ => (),
        }
        task
    }

    pub(crate) fn left_over(&self, report: &OpReport) -> Option<Self> {
        let failed = report.failed.iter().map(|(path, _)| path);
        let stays: HashSet<&PathBuf> = failed.chain(&report.untried).collect();
        let mut task = self.clone();
        let (Self::Copy { paths, .. } | Self::Move { paths, .. } | Self::Trash { paths }) =
            &mut task
        else {
            return None;
        };
        paths.retain(|path| stays.contains(path));
        (!paths.is_empty()).then_some(task)
    }

    pub fn perform(&self, ctx: &OpContext) -> OpReport {
        let start = Instant::now();
        let before = ctx.journal.as_ref().map(|journal| journal.start());
        let task = match &before {
            Some(before) => self.left(before),
            None => self.clone(),
        };
        let mut report = task.run(ctx);
        if report.cancelled && ctx.suspended() && !ctx.cancelled() {
            report.cancelled = false;
            report.suspended = true;
        }
        report.again = self.left_over(&report).map(|task| {
            let begun = report.begun.clone();
            Box::new(Retry { task, begun })
        });
        report.elapsed = start.elapsed();
        report
    }

    fn run(self, ctx: &OpContext) -> OpReport {
        let failed = |name: &str, path: PathBuf| {
            let name = name.to_owned();
            move |error: anyhow::Error| {
                let path = match error.downcast_ref::<operations::Refused>() {
                    Some(refused) => refused.path.clone(),
                    None => path,
                };
                OpReport {
                    operation: name,
                    failed: vec![(path, format!("{error:#}"))],
                    ..OpReport::default()
                }
            }
        };
        match self {
            Self::Copy { paths, dest } => operations::copy(&paths, &dest, ctx),
            Self::Move { paths, dest } => operations::move_paths(&paths, &dest, ctx),
            Self::Trash { paths } => trash::trash_paths(&paths, ctx),
            Self::Restore { items } => trash::restore_all(&items, ctx),
            Self::Delete { targets, in_trash } => {
                if in_trash {
                    trash::delete_confirmed(&targets, ctx)
                } else {
                    operations::delete_confirmed(&targets, ctx)
                }
            }
            Self::CreateDir { parent, name } => operations::create_dir_in(&parent, &name, ctx)
                .unwrap_or_else(failed("New Folder", parent.join(&name))),
            Self::CreateFile {
                parent,
                name,
                contents,
                mode,
            } => operations::create_file_in(&parent, &name, (&contents, mode), ctx)
                .unwrap_or_else(failed("New File", parent.join(&name))),
            Self::CreateLink { target, link, hard } => {
                operations::create_link_in(&target, &link, hard, ctx)
                    .unwrap_or_else(failed("Create Link", link))
            }
            Self::Rename { path, name } => {
                operations::rename_in(&path, &name, ctx).unwrap_or_else(failed("Rename", path))
            }
            Self::BatchRename { pairs } => {
                let first = pairs
                    .first()
                    .map(|(from, _)| from.clone())
                    .unwrap_or_default();
                operations::batch_rename(&pairs, ctx).unwrap_or_else(failed("Rename", first))
            }
            Self::Compress {
                sources,
                dest,
                format,
                compression,
                password,
            } => archive::create(
                &sources,
                &dest,
                format,
                compression,
                password.as_deref(),
                ctx,
            )
            .unwrap_or_else(failed("Compress", dest)),
            Self::Extract {
                archive,
                members,
                named,
                dest,
                password,
            } => {
                let password = password.as_deref();
                if named.is_empty() {
                    archive::extract(&archive, members.as_deref(), &dest, password, ctx)
                } else {
                    archive::extract_named(&archive, &named, &dest, password, ctx)
                }
            }
            .unwrap_or_else(|error| archive::stopped_report(&error, archive, &dest)),
            Self::Chmod { target, seen, mode } => {
                operations::set_permissions(&target, seen, mode, ctx)
                    .unwrap_or_else(failed(operations::SET_PERMISSIONS, target.path))
            }
            Self::Chown {
                target,
                owner,
                group,
            } => operations::set_owner(&target, owner, group, ctx)
                .unwrap_or_else(failed(operations::SET_OWNER, target.path)),
            Self::History { action, direction } => match direction {
                HistoryDirection::Undo => action.reverse_with(ctx),
                HistoryDirection::Redo => action.forward(ctx),
            }
            .unwrap_or_else(failed("History", "<history>".into())),
        }
    }

    pub fn relocated<'a>(&self, report: &'a OpReport) -> &'a [(PathBuf, PathBuf)] {
        match self {
            Self::History {
                action: HistoryAction::Move { .. } | HistoryAction::Rename { .. },
                ..
            } => &report.completed,
            _ => &report.moved,
        }
    }

    pub fn lasting(&self, report: &OpReport) -> Option<&'static str> {
        if report.items == 0 && report.succeeded == 0 {
            return None;
        }
        match self {
            Self::History { .. } | Self::Chmod { .. } | Self::Chown { .. } => None,
            Self::Copy { .. } | Self::Move { .. } => Some("Replacing files"),
            Self::Delete { .. } => Some("Deleting"),
            Self::Compress { .. } => Some("Compressing"),
            Self::Extract { .. } => Some("Extracting"),
            _ => Some("That change"),
        }
    }

    pub fn undoable(&self, report: &OpReport) -> Option<HistoryAction> {
        let changed = || {
            let change = report.access.first()?;
            (change.before != change.after).then(|| change.clone())
        };
        let made = || report.created.first().filter(|path| !is_remote(path));
        match self {
            Self::Copy { .. } => (!report.copied.is_empty()).then(|| HistoryAction::Copy {
                copies: report.copy_records(),
            }),
            Self::Move { .. }
                if report.moved.is_empty()
                    && report.emptied.is_empty()
                    && !report.copied.is_empty() =>
            {
                Some(HistoryAction::Copy {
                    copies: report.copy_records(),
                })
            }
            Self::Move { .. } => {
                (!report.moved.is_empty() || !report.emptied.is_empty()).then(|| {
                    HistoryAction::Move {
                        pairs: report.moved.clone(),
                        emptied: report.emptied.clone(),
                    }
                })
            }
            Self::Trash { .. } => (!report.trashed.is_empty()).then(|| HistoryAction::Trash {
                items: report.trashed.clone(),
            }),
            Self::Restore { items } => {
                let mut held = HashMap::new();
                for item in items {
                    held.entry(&item.target.path).or_insert(item);
                }
                let restored: Vec<TrashItem> = report
                    .receipts
                    .iter()
                    .filter_map(|receipt| {
                        held.get(&receipt.source)
                            .and_then(|item| trash::restored_item(item, receipt))
                    })
                    .collect();
                (!restored.is_empty()).then_some(HistoryAction::Restore { items: restored })
            }
            Self::CreateDir { .. } => made().map(|path| HistoryAction::CreateDir {
                paths: vec![path.clone()],
            }),
            Self::CreateFile { contents, mode, .. } => {
                made().map(|path| operations::created_file(path.clone(), contents.clone(), *mode))
            }
            Self::CreateLink { target, hard, .. } => made().map(|path| HistoryAction::Link {
                hard: *hard,
                links: vec![(path.clone(), target.clone())],
            }),
            Self::Rename { .. } => {
                let (from, to) = report.moved.first()?;
                (from != to && !is_remote(from)).then(|| HistoryAction::Move {
                    pairs: vec![(from.clone(), to.clone())],
                    emptied: Vec::new(),
                })
            }
            Self::BatchRename { .. } => report.ok().then(|| HistoryAction::Rename {
                pairs: report.moved.clone(),
            }),
            Self::Extract { .. } => (!report.receipts.is_empty()).then(|| HistoryAction::Restore {
                items: report.receipts.iter().map(trash::made_item).collect(),
            }),
            Self::Chmod { .. } => changed().map(|change| HistoryAction::Chmod { change }),
            Self::Chown { .. } => changed().map(|change| HistoryAction::Chown { change }),
            Self::Delete { .. } | Self::Compress { .. } | Self::History { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_transfer_retries_failed_and_untried_items_in_order() {
        let paths: Vec<PathBuf> = (0..5000)
            .map(|index| format!("/a/{index}").into())
            .collect();
        let task = Task::Copy {
            paths: paths.clone(),
            dest: "/dest".into(),
        };
        let mut untried: Vec<PathBuf> = paths[1001..].iter().rev().cloned().collect();
        untried.push("/a/5".into());
        untried.push("/a/7/inside".into());
        let report = OpReport {
            failed: vec![
                ("/a/1000".into(), "disk full".into()),
                ("/a/5".into(), "permission denied".into()),
            ],
            untried,
            ..OpReport::default()
        };
        let Some(Task::Copy { paths: left, .. }) = task.left_over(&report) else {
            panic!("nothing left to retry");
        };
        let mut wanted = vec![paths[5].clone()];
        wanted.extend_from_slice(&paths[1000..]);
        assert_eq!(left, wanted);
        assert!(task.left_over(&OpReport::default()).is_none());
    }
}
