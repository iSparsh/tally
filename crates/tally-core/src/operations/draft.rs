use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, linkat, mkdirat, openat, renameat, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;

use super::OpContext;
use crate::journal::Claim;
use crate::safe_fs::rename_new_at;

pub(crate) const PART_SUFFIX: &str = ".part";
const NAME_LIMIT: usize = 255;
const NAMES_TRIED: u64 = 10_000;
const ARCHIVE_MODE: u32 = 0o666;
const FOLDER_MODE: Mode = Mode::from_raw_mode(0o700);
const UNNAMED: &str = "/proc/self/fd";

#[derive(Clone, Copy)]
pub(crate) struct Spot<'a> {
    at: BorrowedFd<'a>,
    name: &'a Path,
    shown: &'a Path,
}

impl<'a> Spot<'a> {
    pub fn at(target: &'a Path) -> Self {
        Self {
            at: CWD,
            name: target,
            shown: target,
        }
    }

    pub fn within(folder: &'a OwnedFd, name: &'a OsStr, shown: &'a Path) -> Self {
        Self {
            at: folder.as_fd(),
            name: Path::new(name),
            shown,
        }
    }

    fn folder(&self) -> &Path {
        self.name
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    fn part(&self, number: u64) -> Part {
        Part {
            name: part_path(self.name, number),
            shown: part_path(self.shown, number),
        }
    }
}

struct Part {
    name: PathBuf,
    shown: PathBuf,
}

pub(crate) struct Draft {
    pub file: File,
    part: Option<Part>,
}

pub(crate) fn part_name(name: &OsStr, number: u64) -> OsString {
    let ending = if number > 1 {
        format!(" ({number}){PART_SUFFIX}")
    } else {
        PART_SUFFIX.to_owned()
    };
    let mut bytes = name.as_bytes().to_vec();
    let mut length = bytes.len().min(NAME_LIMIT - ending.len());
    while length < bytes.len() && length > 0 && bytes[length] & 0xC0 == 0x80 {
        length -= 1;
    }
    bytes.truncate(length);
    bytes.extend_from_slice(ending.as_bytes());
    OsString::from_vec(bytes)
}

fn part_path(target: &Path, number: u64) -> PathBuf {
    target.with_file_name(part_name(target.file_name().unwrap_or_default(), number))
}

fn nameless(spot: &Spot, mode: Mode) -> Option<File> {
    let flags = OFlags::RDWR | OFlags::TMPFILE | OFlags::CLOEXEC;
    openat(spot.at, spot.folder(), flags, mode)
        .ok()
        .map(File::from)
}

fn name_it(file: &File, at: BorrowedFd, name: &Path) -> rustix::io::Result<()> {
    match linkat(file, "", at, name, AtFlags::EMPTY_PATH) {
        Err(Errno::NOENT | Errno::PERM | Errno::INVAL) => {
            let open = format!("{UNNAMED}/{}", file.as_raw_fd());
            linkat(CWD, open, at, name, AtFlags::SYMLINK_FOLLOW)
        }
        other => other,
    }
}

fn first_free<T>(
    spot: &Spot,
    source: &Path,
    ctx: &OpContext,
    claim: Claim,
    make: impl Fn(&Part) -> rustix::io::Result<T>,
) -> io::Result<(Part, T)> {
    for number in 1..NAMES_TRIED {
        let part = spot.part(number);
        if statat(spot.at, &part.name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            continue;
        }
        ctx.note(|journal| journal.partial(&part.shown, source, claim))?;
        match make(&part) {
            Ok(made) => return Ok((part, made)),
            Err(e) => {
                ctx.settled(&part.shown);
                if e != Errno::EXIST {
                    return Err(e.into());
                }
            }
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn show(spot: &Spot, file: &File, source: &Path, ctx: &OpContext) -> io::Result<Part> {
    let claim = Claim::Inode(file.metadata()?.ino());
    let make = |part: &Part| name_it(file, spot.at, &part.name);
    first_free(spot, source, ctx, claim, make).map(|(part, ())| part)
}

impl Draft {
    pub fn begin(
        spot: &Spot,
        (size, mode): (u64, u32),
        source: &Path,
        ctx: &OpContext,
    ) -> io::Result<Self> {
        let mode = Mode::from_raw_mode(mode);
        let unnamed = ctx.drafts.nameless.then(|| nameless(spot, mode));
        if let Some(file) = unnamed.flatten() {
            if size < ctx.drafts.shown_from {
                return Ok(Self { file, part: None });
            }
            if let Ok(part) = show(spot, &file, source, ctx) {
                let part = Some(part);
                return Ok(Self { file, part });
            }
        }
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let make = |part: &Part| openat(spot.at, &part.name, flags, mode).map(File::from);
        let (part, file) = first_free(spot, source, ctx, Claim::Empty, make)?;
        let draft = Self {
            file,
            part: Some(part),
        };
        draft.claimed(source, ctx)?;
        Ok(draft)
    }

    pub fn shown(target: &Path, ctx: &OpContext) -> io::Result<(Self, PathBuf)> {
        let draft = Self::begin(&Spot::at(target), (u64::MAX, ARCHIVE_MODE), target, ctx)?;
        let path = draft.path().map(Path::to_owned).unwrap_or_default();
        Ok((draft, path))
    }

    pub fn resumed(file: File, path: PathBuf) -> Self {
        let part = Some(Part {
            name: path.clone(),
            shown: path,
        });
        Self { file, part }
    }

    fn claimed(&self, source: &Path, ctx: &OpContext) -> io::Result<()> {
        let claim = Claim::Inode(self.file.metadata()?.ino());
        self.path().map_or(Ok(()), |path| {
            ctx.note(|journal| journal.partial(path, source, claim))
        })
    }

    pub(super) fn path(&self) -> Option<&Path> {
        self.part.as_ref().map(|part| part.shown.as_path())
    }

    pub fn land(
        &mut self,
        spot: &Spot,
        replace: bool,
        source: &Path,
        ctx: &OpContext,
    ) -> io::Result<()> {
        if self.part.is_none() {
            match name_it(&self.file, spot.at, spot.name) {
                Err(Errno::EXIST) if replace => {
                    self.part = Some(show(spot, &self.file, source, ctx)?);
                }
                other => return Ok(other?),
            }
        }
        let Some(part) = &self.part else {
            return Ok(());
        };
        if replace {
            renameat(spot.at, &part.name, spot.at, spot.name)?;
        } else {
            rename_new_at(spot.at, &part.name, spot.name)?;
        }
        ctx.settled(&part.shown);
        self.part = None;
        Ok(())
    }

    pub fn discard(self, at: BorrowedFd, ctx: &OpContext) {
        let Some(part) = self.part else {
            return;
        };
        let Ok(meta) = self.file.metadata() else {
            return;
        };
        let removed = match statat(at, &part.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(found) if meta.dev() == found.st_dev && meta.ino() == found.st_ino => {
                unlinkat(at, &part.name, AtFlags::empty())
            }
            Ok(_) | Err(Errno::NOENT) => Ok(()),
            Err(_) => return,
        };
        if matches!(removed, Ok(()) | Err(Errno::NOENT)) {
            ctx.settled(&part.shown);
        }
    }
}

pub(crate) fn folder_for(target: &Path, source: &Path, ctx: &OpContext) -> io::Result<PathBuf> {
    let make = |part: &Part| mkdirat(CWD, &part.name, FOLDER_MODE);
    let (part, ()) = first_free(&Spot::at(target), source, ctx, Claim::Empty, make)?;
    let claim = Claim::Inode(part.name.symlink_metadata()?.ino());
    ctx.note(|journal| journal.partial(&part.shown, source, claim))?;
    Ok(part.name)
}

pub(crate) fn name_for(target: &Path, source: &Path, ctx: &OpContext) -> io::Result<PathBuf> {
    first_free(&Spot::at(target), source, ctx, Claim::Name, |_| Ok(())).map(|(part, ())| part.name)
}

pub(crate) fn link_over(
    points_to: &Path,
    target: &Path,
    source: &Path,
    ctx: &OpContext,
) -> io::Result<()> {
    let make = |part: &Part| symlinkat(points_to, CWD, &part.name);
    let (part, ()) = first_free(&Spot::at(target), source, ctx, Claim::Empty, make)?;
    let moved = std::fs::rename(&part.name, target);
    if moved.is_err() {
        std::fs::remove_file(&part.name)?;
    }
    ctx.settled(&part.shown);
    moved
}
