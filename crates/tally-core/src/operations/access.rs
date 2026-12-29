use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::target::CHANGED;
use super::{DeleteTarget, OpContext, OpReport, PERMISSION_BITS, is_remote, write_denied, written};

pub const SET_PERMISSIONS: &str = "Change Permissions";
pub const SET_OWNER: &str = "Change Ownership";
const MODE_BITS: u32 = 0o7777;
const OPEN_FILES: &str = "/proc/self/fd";
const NEEDS_LOCAL: &str = "Permissions can only be changed on local files";
const IS_LINK: &str = "The permissions of a link can’t be changed";
const NOT_KEPT: &str = "This drive does not keep that change";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessChange {
    #[serde(with = "written")]
    pub path: PathBuf,
    pub before: Access,
    pub after: Access,
}

#[derive(Default)]
struct Wanted {
    owner: Option<u32>,
    group: Option<u32>,
    mode: Option<u32>,
}

impl Access {
    fn of(meta: &Metadata) -> Self {
        Self {
            mode: meta.mode() & MODE_BITS,
            uid: meta.uid(),
            gid: meta.gid(),
        }
    }

    fn same_permissions(self, other: Self) -> bool {
        self.mode & PERMISSION_BITS == other.mode & PERMISSION_BITS
    }

    fn owners(self) -> (u32, u32) {
        (self.uid, self.gid)
    }
}

impl AccessChange {
    fn ends(&self, undo: bool) -> (Access, Access) {
        if undo {
            (self.after, self.before)
        } else {
            (self.before, self.after)
        }
    }

    fn replay(
        &self,
        operation: &str,
        ctx: &OpContext,
        wanted: impl FnOnce(Access) -> Option<Wanted>,
    ) -> OpReport {
        change(operation, &self.path, ctx, |_, now| {
            wanted(now).context(CHANGED)
        })
        .unwrap_or_else(|error| OpReport {
            operation: operation.into(),
            failed: vec![(self.path.clone(), format!("{error:#}"))],
            ..OpReport::default()
        })
    }

    pub(super) fn replay_mode(&self, undo: bool, ctx: &OpContext) -> OpReport {
        let (from, to) = self.ends(undo);
        self.replay(SET_PERMISSIONS, ctx, |now| {
            now.same_permissions(from).then_some(Wanted {
                mode: Some(to.mode),
                ..Wanted::default()
            })
        })
    }

    pub(super) fn replay_owner(&self, undo: bool, ctx: &OpContext) -> OpReport {
        let (from, to) = self.ends(undo);
        self.replay(SET_OWNER, ctx, |now| {
            (now.owners() == from.owners()).then_some(Wanted {
                owner: Some(to.uid),
                group: Some(to.gid),
                mode: (now.mode == from.mode).then_some(to.mode),
            })
        })
    }
}

pub fn set_permissions(
    target: &DeleteTarget,
    seen: u32,
    mode: u32,
    ctx: &OpContext,
) -> Result<OpReport> {
    change(SET_PERMISSIONS, &target.path, ctx, |meta, now| {
        target.verify_found(meta)?;
        ensure!(
            now.mode & PERMISSION_BITS == seen & PERMISSION_BITS,
            CHANGED
        );
        Ok(Wanted {
            mode: Some(now.mode & !PERMISSION_BITS | mode & PERMISSION_BITS),
            ..Wanted::default()
        })
    })
}

pub fn set_owner(
    target: &DeleteTarget,
    owner: Option<u32>,
    group: Option<u32>,
    ctx: &OpContext,
) -> Result<OpReport> {
    change(SET_OWNER, &target.path, ctx, |meta, _| {
        target.verify_found(meta)?;
        Ok(Wanted {
            owner,
            group,
            mode: None,
        })
    })
}

fn hold(path: &Path) -> Result<(File, PathBuf)> {
    let held = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    let door = Path::new(OPEN_FILES).join(held.as_raw_fd().to_string());
    Ok((held, door))
}

fn change(
    operation: &str,
    path: &Path,
    ctx: &OpContext,
    wanted: impl FnOnce(&Metadata, Access) -> Result<Wanted>,
) -> Result<OpReport> {
    ensure!(!is_remote(path), NEEDS_LOCAL);
    if ctx.finished(path) {
        return Ok(ctx.report_so_far(operation));
    }
    let (held, door) = hold(path)?;
    let meta = held.metadata()?;
    ensure!(!meta.is_symlink(), IS_LINK);
    let before = Access::of(&meta);
    let wanted = wanted(&meta, before)?;
    let owner = wanted.owner.filter(|uid| *uid != before.uid);
    let group = wanted.group.filter(|gid| *gid != before.gid);
    if owner.is_some() || group.is_some() {
        chown(&door, owner, group).map_err(|error| write_denied(error, path))?;
    }
    if let Some(mode) = wanted.mode
        && mode != held.metadata()?.mode() & MODE_BITS
    {
        fs::set_permissions(&door, Permissions::from_mode(mode))
            .map_err(|error| write_denied(error, path))?;
    }
    let after = Access::of(&held.metadata()?);
    let kept = wanted
        .mode
        .is_none_or(|mode| mode & PERMISSION_BITS == after.mode & PERMISSION_BITS)
        && wanted.owner.is_none_or(|uid| uid == after.uid)
        && wanted.group.is_none_or(|gid| gid == after.gid);
    ensure!(kept, NOT_KEPT);
    let mut report = OpReport {
        operation: operation.into(),
        ..OpReport::default()
    };
    let part = OpReport {
        completed: vec![(path.to_owned(), path.to_owned())],
        access: vec![AccessChange {
            path: path.to_owned(),
            before,
            after,
        }],
        ..OpReport::one()
    };
    ctx.part(path, part, &mut report);
    Ok(report)
}
