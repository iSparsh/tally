use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::trash::{self, TrashItem};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Replace,
    Skip,
    KeepBoth,
    Merge,
}

#[derive(Clone, Debug)]
pub struct Conflict {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub is_dir: bool,
    pub top_level: bool,
}

pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;
pub type ConflictFn = Arc<dyn Fn(&Conflict) -> ConflictChoice + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub operation: String,
    pub current: PathBuf,
    pub done_items: u64,
    pub total_items: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub paused: bool,
}

pub struct OpContext {
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub progress: Option<ProgressFn>,
    pub conflict: Option<ConflictFn>,
}

impl Default for OpContext {
    fn default() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            progress: None,
            conflict: None,
        }
    }
}

impl OpContext {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn wait_here(&self) -> bool {
        while self.paused.load(Ordering::Relaxed) {
            if self.cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        !self.cancelled()
    }

    pub fn report(&self, progress: Progress) {
        if let Some(f) = &self.progress {
            f(Progress {
                paused: self.paused.load(Ordering::Relaxed),
                ..progress
            });
        }
    }

    fn resolve(&self, conflict: Conflict) -> ConflictChoice {
        match &self.conflict {
            Some(f) => f(&conflict),
            None => ConflictChoice::KeepBoth,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OpReport {
    pub operation: String,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub created: Vec<PathBuf>,
    pub moved: Vec<(PathBuf, PathBuf)>,
    pub copied: Vec<(PathBuf, PathBuf)>,
    pub trashed: Vec<TrashItem>,
    pub bytes: u64,
    pub items: u64,
    pub cancelled: bool,
    pub elapsed: Duration,
}

impl OpReport {
    pub fn ok(&self) -> bool {
        self.failed.is_empty() && !self.cancelled
    }

    pub fn summary(&self) -> String {
        if !self.failed.is_empty() {
            return format!("{} failed", self.failed.len());
        }
        if self.cancelled {
            return "Cancelled".into();
        }
        let noun = if self.items == 1 { "item" } else { "items" };
        format!("{} {noun}", self.items)
    }
}

pub fn copy(paths: &[PathBuf], destination: &Path, ctx: &OpContext) -> OpReport {
    if paths.iter().any(|p| is_remote(p)) || is_remote(destination) {
        return gio_transfer(paths, destination, false, ctx);
    }
    let start = Instant::now();
    let mut report = OpReport {
        operation: "Copy".into(),
        ..OpReport::default()
    };
    if !destination.is_dir() {
        report.failed.push((
            destination.to_path_buf(),
            "destination is not a folder".into(),
        ));
        return report;
    }
    let total = paths.iter().map(|p| estimate_size(p)).sum();
    let mut done_bytes = 0u64;
    let mut done_items = 0u64;
    for source in paths {
        if !ctx.wait_here() {
            report.cancelled = true;
            break;
        }
        let name = match source.file_name() {
            Some(n) => n,
            None => {
                report
                    .failed
                    .push((source.clone(), "has no file name".into()));
                continue;
            }
        };
        let wanted = destination.join(name);
        let (target, choice) = resolve_destination(source, &wanted, true, &mut report, ctx);
        let Some(target) = target else { continue };
        match choice {
            ConflictChoice::Skip => {
                report.skipped += 1;
                continue;
            }
            _ => {}
        }
        let result = copy_tree(
            source,
            &target,
            ctx,
            &mut report,
            &mut done_bytes,
            &mut done_items,
            total,
            start,
            true,
        );
        match result {
            Ok(()) => {
                report.succeeded += 1;
                report.copied.push((source.clone(), target.clone()));
                report.created.push(target);
            }
            Err(e) if e.to_string() == "cancelled" => {
                report.cancelled = true;
                break;
            }
            Err(e) => report.failed.push((source.clone(), e.to_string())),
        }
    }
    report.bytes = done_bytes;
    report.items = done_items;
    report.elapsed = start.elapsed();
    report
}

pub fn move_paths(paths: &[PathBuf], destination: &Path, ctx: &OpContext) -> OpReport {
    if paths.iter().any(|p| is_remote(p)) || is_remote(destination) {
        return gio_transfer(paths, destination, true, ctx);
    }
    let start = Instant::now();
    let mut report = OpReport {
        operation: "Move".into(),
        ..OpReport::default()
    };
    if !destination.is_dir() {
        report.failed.push((
            destination.to_path_buf(),
            "destination is not a folder".into(),
        ));
        return report;
    }
    for source in paths {
        if !ctx.wait_here() {
            report.cancelled = true;
            break;
        }
        let Some(name) = source.file_name() else {
            report
                .failed
                .push((source.clone(), "has no file name".into()));
            continue;
        };
        if source.is_dir() {
            if let (Ok(from), Ok(to)) = (source.canonicalize(), destination.canonicalize()) {
                if to.starts_with(&from) {
                    report
                        .failed
                        .push((source.clone(), "cannot move a folder into itself".into()));
                    continue;
                }
            }
        }
        let wanted = destination.join(name);
        if source == &wanted {
            report.skipped += 1;
            continue;
        }
        let (target, choice) = resolve_destination(source, &wanted, true, &mut report, ctx);
        let Some(target) = target else { continue };
        if choice == ConflictChoice::Skip {
            report.skipped += 1;
            continue;
        }
        let same_device = same_device(source, &target);
        let result = if same_device && !wanted.exists() {
            fs::rename(source, &target).map_err(Into::into)
        } else if same_device {
            move_replace(source, &target, choice, ctx)
        } else {
            let mut bytes = 0;
            let mut items = 0;
            let result = copy_tree(
                source,
                &target,
                ctx,
                &mut report,
                &mut bytes,
                &mut items,
                estimate_size(source),
                start,
                true,
            );
            match result {
                Ok(()) => {
                    let _ = remove_tree(source);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        };
        match result {
            Ok(()) => {
                report.succeeded += 1;
                report.moved.push((source.clone(), target.clone()));
                report.items += 1;
            }
            Err(e) if e.to_string() == "cancelled" => {
                report.cancelled = true;
                break;
            }
            Err(e) => report.failed.push((source.clone(), e.to_string())),
        }
    }
    report.elapsed = start.elapsed();
    report
}

pub fn create_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    let name = valid_name(name)?;
    if parent.to_string_lossy().contains("://") {
        let uri = format!(
            "{}/{}",
            parent.to_string_lossy().trim_end_matches('/'),
            name
        );
        run_gio(&["mkdir", &uri]).map_err(anyhow::Error::msg)?;
        return Ok(PathBuf::from(uri));
    }
    let path = parent.join(name);
    fs::create_dir(&path)?;
    Ok(path)
}

pub fn create_file(parent: &Path, name: &str, contents: &[u8]) -> Result<PathBuf> {
    let path = parent.join(valid_name(name)?);
    fs::write(&path, contents)?;
    Ok(path)
}

pub fn create_link(target: &Path, link: &Path, hard: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        if hard {
            fs::hard_link(target, link)?;
        } else {
            symlink(target, link)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        bail!("links are not supported on this platform")
    }
}

pub fn rename_one(path: &Path, new_name: &str) -> Result<PathBuf> {
    let parent = path.parent().context("item has no parent folder")?;
    let new_name = valid_name(new_name)?;
    let dest = parent.join(&new_name);
    if dest == path {
        return Ok(dest);
    }
    if path.to_string_lossy().contains("://") {
        run_gio(&["rename", &path.to_string_lossy(), &new_name]).map_err(anyhow::Error::msg)?;
        return Ok(dest);
    }
    if dest.symlink_metadata().is_ok() {
        bail!("a file of that name already exists");
    }
    fs::rename(path, &dest)?;
    Ok(dest)
}

pub fn valid_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("the name cannot be empty");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\0') {
        bail!("that name cannot be used");
    }
    Ok(trimmed.to_string())
}

pub fn delete_permanently(paths: &[PathBuf], ctx: &OpContext) -> OpReport {
    let mut report = OpReport {
        operation: "Delete".into(),
        ..OpReport::default()
    };
    for path in paths {
        if !ctx.wait_here() {
            report.cancelled = true;
            break;
        }
        match remove_tree(path) {
            Ok(()) => {
                report.succeeded += 1;
                report.items += 1;
            }
            Err(e) => report.failed.push((path.clone(), e.to_string())),
        }
    }
    report
}

pub fn remove_tree(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn resolve_destination(
    source: &Path,
    wanted: &Path,
    top_level: bool,
    report: &mut OpReport,
    ctx: &OpContext,
) -> (Option<PathBuf>, ConflictChoice) {
    let exists = wanted.symlink_metadata().is_ok();
    if !exists {
        return (Some(wanted.to_path_buf()), ConflictChoice::KeepBoth);
    }
    let is_dir = source
        .symlink_metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    let dest_is_dir = wanted
        .symlink_metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if is_dir && dest_is_dir {
        let choice = ctx.resolve(Conflict {
            source: source.to_path_buf(),
            destination: wanted.to_path_buf(),
            is_dir,
            top_level,
        });
        return match choice {
            ConflictChoice::Skip => (None, ConflictChoice::Skip),
            ConflictChoice::KeepBoth => (Some(unique_path(wanted)), ConflictChoice::KeepBoth),
            _ => (Some(wanted.to_path_buf()), choice),
        };
    }
    if same_file(source, wanted) {
        report.skipped += 1;
        return (None, ConflictChoice::Skip);
    }
    let choice = ctx.resolve(Conflict {
        source: source.to_path_buf(),
        destination: wanted.to_path_buf(),
        is_dir,
        top_level,
    });
    match choice {
        ConflictChoice::Skip => (None, ConflictChoice::Skip),
        ConflictChoice::KeepBoth => (Some(unique_path(wanted)), ConflictChoice::KeepBoth),
        other => (Some(wanted.to_path_buf()), other),
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_tree(
    source: &Path,
    target: &Path,
    ctx: &OpContext,
    report: &mut OpReport,
    done_bytes: &mut u64,
    done_items: &mut u64,
    total_bytes: u64,
    start: Instant,
    top: bool,
) -> Result<()> {
    if !ctx.wait_here() {
        return Err(anyhow::anyhow!("cancelled"));
    }
    let meta = source.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        if target.symlink_metadata().is_ok() {
            remove_tree(target)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = fs::read_link(source)?;
            symlink(link, target)?;
        }
        *done_items += 1;
        return Ok(());
    }
    if meta.is_dir() {
        if target.symlink_metadata().is_ok() {
            if !target.is_dir() {
                remove_tree(target)?;
                fs::create_dir_all(target)?;
            }
        } else {
            fs::create_dir_all(target)?;
        }
        copy_permissions(&meta, target);
        let read = fs::read_dir(source)?;
        for child in read.flatten() {
            if !ctx.wait_here() {
                return Err(anyhow::anyhow!("cancelled"));
            }
            let name = child.file_name();
            let child_target = target.join(&name);
            if child_target.symlink_metadata().is_ok() {
                let choice = ctx.resolve(Conflict {
                    source: child.path(),
                    destination: child_target.clone(),
                    is_dir: child.path().is_dir(),
                    top_level: false,
                });
                match choice {
                    ConflictChoice::Skip => continue,
                    ConflictChoice::KeepBoth => {
                        copy_tree(
                            &child.path(),
                            &unique_path(&child_target),
                            ctx,
                            report,
                            done_bytes,
                            done_items,
                            total_bytes,
                            start,
                            false,
                        )?;
                        continue;
                    }
                    ConflictChoice::Replace => {
                        remove_tree(&child_target)?;
                    }
                    ConflictChoice::Merge => {}
                }
            }
            copy_tree(
                &child.path(),
                &child_target,
                ctx,
                report,
                done_bytes,
                done_items,
                total_bytes,
                start,
                false,
            )?;
        }
        *done_items += 1;
        return Ok(());
    }
    if target.symlink_metadata().is_ok() && target.is_dir() {
        remove_tree(target)?;
    }
    let copied = fs::copy(source, target)?;
    *done_bytes += copied;
    *done_items += 1;
    copy_permissions(&meta, target);
    copy_modified(&meta, target);
    ctx.report(Progress {
        operation: "Copy".into(),
        current: source.to_path_buf(),
        done_items: *done_items,
        total_items: 0,
        done_bytes: *done_bytes,
        total_bytes,
        paused: false,
    });
    let _ = start;
    let _ = top;
    Ok(())
}

fn copy_modified(meta: &fs::Metadata, target: &Path) {
    if let Ok(modified) = meta.modified() {
        if let Ok(file) = fs::OpenOptions::new().write(true).open(target) {
            let times = fs::FileTimes::new().set_modified(modified);
            let _ = file.set_times(times);
        }
    }
}

fn copy_permissions(meta: &fs::Metadata, target: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(
            target,
            fs::Permissions::from_mode(meta.permissions().mode()),
        );
    }
    #[cfg(not(unix))]
    {
        let _ = fs::set_permissions(target, meta.permissions());
    }
}

fn move_replace(
    source: &Path,
    target: &Path,
    choice: ConflictChoice,
    _ctx: &OpContext,
) -> Result<()> {
    if target.symlink_metadata().is_ok() {
        if choice == ConflictChoice::Merge && target.is_dir() && source.is_dir() {
            merge_dirs(source, target)?;
            return Ok(());
        }
        remove_tree(target)?;
    }
    fs::rename(source, target)?;
    Ok(())
}

fn merge_dirs(source: &Path, target: &Path) -> Result<()> {
    for child in fs::read_dir(source)?.flatten() {
        let dest = target.join(child.file_name());
        if dest.symlink_metadata().is_ok() {
            if child.path().is_dir() && dest.is_dir() {
                merge_dirs(&child.path(), &dest)?;
            } else {
                remove_tree(&dest)?;
                fs::rename(child.path(), &dest)?;
            }
        } else {
            fs::rename(child.path(), &dest)?;
        }
    }
    let _ = fs::remove_dir(source);
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(am), Ok(bm)) = (a.symlink_metadata(), b.symlink_metadata()) {
            return am.dev() == bm.dev() && am.ino() == bm.ino();
        }
    }
    false
}

fn same_device(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| p.parent().and_then(|p| p.metadata().ok()).map(|m| m.dev());
        return dev(a) == dev(b);
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn unique_path(wanted: &Path) -> PathBuf {
    if wanted.symlink_metadata().is_err() {
        return wanted.to_path_buf();
    }
    let parent = wanted.parent().unwrap_or_else(|| Path::new("/"));
    let stem = wanted
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let ext = wanted
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 2.. {
        let candidate = parent.join(format!("{stem} ({i}){ext}"));
        if candidate.symlink_metadata().is_err() {
            return candidate;
        }
    }
    wanted.to_path_buf()
}

pub fn estimate_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0;
        for entry in walkdir::WalkDir::new(path)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    total += meta.len();
                }
            }
        }
        return total;
    }
    0
}

#[derive(Clone, Debug)]
pub enum HistoryAction {
    Copy { pairs: Vec<(PathBuf, PathBuf)> },
    Move { pairs: Vec<(PathBuf, PathBuf)> },
    Trash { items: Vec<TrashItem> },
    CreateDir { paths: Vec<PathBuf> },
    CreateFile { paths: Vec<PathBuf> },
    Link { links: Vec<(PathBuf, PathBuf)> },
    Batch(Vec<HistoryAction>),
}

impl HistoryAction {
    pub fn label(&self) -> &'static str {
        match self {
            HistoryAction::Copy { .. } => "Copy",
            HistoryAction::Move { .. } => "Move",
            HistoryAction::Trash { .. } => "Move to Trash",
            HistoryAction::CreateDir { .. } => "Create Folder",
            HistoryAction::CreateFile { .. } => "Create File",
            HistoryAction::Link { .. } => "Create Link",
            HistoryAction::Batch(_) => "Changes",
        }
    }

    pub fn forward(&self, ctx: &OpContext) -> Result<OpReport> {
        match self {
            HistoryAction::Copy { pairs } => {
                let mut report = OpReport {
                    operation: "Copy".into(),
                    ..OpReport::default()
                };
                for (from, to) in pairs {
                    if to.exists() {
                        report
                            .failed
                            .push((to.clone(), "the destination already exists".into()));
                        continue;
                    }
                    if let Some(parent) = to.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let mut bytes = 0;
                    let mut items = 0;
                    match copy_tree(
                        from,
                        to,
                        ctx,
                        &mut report,
                        &mut bytes,
                        &mut items,
                        0,
                        Instant::now(),
                        true,
                    ) {
                        Ok(()) => report.succeeded += 1,
                        Err(e) => report.failed.push((from.clone(), e.to_string())),
                    }
                }
                Ok(report)
            }
            HistoryAction::Move { pairs } => Ok(move_paths(
                &pairs
                    .iter()
                    .map(|(from, _)| from.clone())
                    .collect::<Vec<_>>(),
                pairs
                    .first()
                    .and_then(|(_, to)| to.parent())
                    .unwrap_or_else(|| Path::new("/")),
                ctx,
            )),
            HistoryAction::Trash { items } => {
                let paths: Vec<PathBuf> = items.iter().map(|i| i.original_path.clone()).collect();
                let trashed = trash::trash_paths(&paths)?;
                Ok(OpReport {
                    operation: "Move to Trash".into(),
                    trashed,
                    succeeded: paths.len(),
                    items: paths.len() as u64,
                    ..OpReport::default()
                })
            }
            HistoryAction::CreateDir { paths } => {
                for path in paths {
                    fs::create_dir_all(path)?;
                }
                Ok(OpReport {
                    operation: "Create Folder".into(),
                    created: paths.clone(),
                    succeeded: paths.len(),
                    items: paths.len() as u64,
                    ..OpReport::default()
                })
            }
            HistoryAction::CreateFile { paths } => {
                for path in paths {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(path, b"")?;
                }
                Ok(OpReport {
                    operation: "Create File".into(),
                    created: paths.clone(),
                    succeeded: paths.len(),
                    items: paths.len() as u64,
                    ..OpReport::default()
                })
            }
            HistoryAction::Link { links } => {
                for (link, target) in links {
                    create_link(target, link, false)?;
                }
                Ok(OpReport {
                    operation: "Create Link".into(),
                    created: links.iter().map(|(l, _)| l.clone()).collect(),
                    succeeded: links.len(),
                    items: links.len() as u64,
                    ..OpReport::default()
                })
            }
            HistoryAction::Batch(actions) => {
                let mut report = OpReport::default();
                for action in actions {
                    let r = action.forward(ctx)?;
                    report.succeeded += r.succeeded;
                    report.failed.extend(r.failed);
                }
                Ok(report)
            }
        }
    }

    pub fn reverse(&self, ctx: &OpContext) -> Result<OpReport> {
        match self {
            HistoryAction::Copy { pairs } => {
                let mut report = OpReport {
                    operation: "Undo Copy".into(),
                    ..OpReport::default()
                };
                for (_, to) in pairs.iter().rev() {
                    if to.symlink_metadata().is_ok() {
                        match remove_tree(to) {
                            Ok(()) => report.succeeded += 1,
                            Err(e) => report.failed.push((to.clone(), e.to_string())),
                        }
                    }
                }
                Ok(report)
            }
            HistoryAction::Move { pairs } => {
                let mut report = OpReport {
                    operation: "Undo Move".into(),
                    ..OpReport::default()
                };
                for (from, to) in pairs.iter().rev() {
                    if to.exists() {
                        if let Some(parent) = from.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        match fs::rename(to, from) {
                            Ok(()) => report.succeeded += 1,
                            Err(e) => report.failed.push((to.clone(), e.to_string())),
                        }
                    } else {
                        report
                            .failed
                            .push((to.clone(), "the moved item is gone".into()));
                    }
                }
                Ok(report)
            }
            HistoryAction::Trash { items } => {
                trash::restore(items)?;
                Ok(OpReport {
                    operation: "Undo Move to Trash".into(),
                    succeeded: items.len(),
                    items: items.len() as u64,
                    ..OpReport::default()
                })
            }
            HistoryAction::CreateDir { paths } | HistoryAction::CreateFile { paths } => {
                let mut report = OpReport {
                    operation: "Undo Create".into(),
                    ..OpReport::default()
                };
                for path in paths.iter().rev() {
                    match remove_tree(path) {
                        Ok(()) => report.succeeded += 1,
                        Err(e) => report.failed.push((path.clone(), e.to_string())),
                    }
                }
                Ok(report)
            }
            HistoryAction::Link { links } => {
                let mut report = OpReport {
                    operation: "Undo Link".into(),
                    ..OpReport::default()
                };
                for (link, _) in links.iter().rev() {
                    match fs::remove_file(link) {
                        Ok(()) => report.succeeded += 1,
                        Err(e) => report.failed.push((link.clone(), e.to_string())),
                    }
                }
                Ok(report)
            }
            HistoryAction::Batch(actions) => {
                let mut report = OpReport::default();
                for action in actions.iter().rev() {
                    let r = action.reverse(ctx)?;
                    report.succeeded += r.succeeded;
                    report.failed.extend(r.failed);
                }
                Ok(report)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_and_move_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), "hello").unwrap();
        let report = copy(&[src.join("a.txt")], &dst, &OpContext::default());
        assert!(report.ok());
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
        let report = move_paths(&[dst.join("a.txt")], &src, &OpContext::default());
        assert!(report.ok());
        assert!(src.join("a.txt").exists());
    }

    #[test]
    fn keep_both_numbers_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a");
        let dst = dir.path().join("b");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("x.txt"), "1").unwrap();
        fs::write(dst.join("x.txt"), "2").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::KeepBoth)),
            ..OpContext::default()
        };
        copy(&[src.join("x.txt")], &dst, &ctx);
        assert!(dst.join("x (2).txt").exists());
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn merging_folders_keeps_existing_children() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("new.txt"), "new").unwrap();
        std::fs::write(dst.join("old.txt"), "old").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Merge)),
            ..OpContext::default()
        };
        let report = copy(&[src], &dst, &ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert!(dst.join("src/new.txt").exists());
        assert!(dst.join("old.txt").exists());
    }
}

fn is_remote(path: &Path) -> bool {
    path.to_string_lossy().contains("://")
}

fn run_gio(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("gio")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&output.stderr);
        Err(if text.trim().is_empty() {
            "the remote operation failed".into()
        } else {
            text.trim().to_string()
        })
    }
}

fn gio_transfer(paths: &[PathBuf], destination: &Path, move_it: bool, ctx: &OpContext) -> OpReport {
    let start = Instant::now();
    let mut report = OpReport {
        operation: if move_it {
            "Move".into()
        } else {
            "Copy".into()
        },
        ..OpReport::default()
    };
    let verb = if move_it { "move" } else { "copy" };
    let destination_uri = destination.to_string_lossy().into_owned();
    for source in paths {
        if !ctx.wait_here() {
            report.cancelled = true;
            break;
        }
        let source_uri = source.to_string_lossy().into_owned();
        match run_gio(&[verb, &source_uri, &destination_uri]) {
            Ok(()) => {
                report.succeeded += 1;
                report.items += 1;
                if move_it {
                    report.moved.push((
                        source.clone(),
                        destination.join(source.file_name().unwrap_or_default()),
                    ));
                } else {
                    report.copied.push((
                        source.clone(),
                        destination.join(source.file_name().unwrap_or_default()),
                    ));
                    report
                        .created
                        .push(destination.join(source.file_name().unwrap_or_default()));
                }
            }
            Err(e) => report.failed.push((source.clone(), e)),
        }
    }
    report.elapsed = start.elapsed();
    report
}
