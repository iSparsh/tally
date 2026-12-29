use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{Datelike, Timelike};
use gio::glib::{Checksum, ChecksumType};
use serde::{Deserialize, Serialize};

use super::{ArchiveFormat, Compression, Meter, Metered};
use crate::journal::Journal;
use crate::operations::STOPPED;

const SAVE_EVERY: Duration = Duration::from_secs(60);
const SAVE_BYTES: u64 = 64 << 20;
const INDEX_PREFIX: &str = "index";
const TAR_BLOCK: u64 = 512;
const BODY_CHUNK: usize = 256 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    entries: u64,
    names: String,
    length: u64,
    bytes: u64,
    partial: Option<Partial>,
    #[serde(default)]
    links: Vec<((u64, u64), Vec<u8>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Partial {
    offset: u64,
    size: u64,
    modified: (i64, i64),
}

impl Partial {
    fn of(meta: &Metadata, offset: u64) -> Self {
        Self {
            offset,
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }
}

enum Encoder {
    Plain(File),
    Gz(flate2::write::GzEncoder<File>),
    Bz(bzip2::write::BzEncoder<File>),
    Xz(xz2::write::XzEncoder<File>),
    Zst(zstd::stream::write::Encoder<'static, File>),
}

struct Frames {
    encoder: Option<Encoder>,
    format: ArchiveFormat,
    compression: Compression,
}

impl Frames {
    fn new(file: File, format: ArchiveFormat, compression: Compression) -> Result<Self> {
        let mut frames = Self {
            encoder: None,
            format,
            compression,
        };
        frames.open(file)?;
        Ok(frames)
    }

    fn open(&mut self, file: File) -> Result<()> {
        let pick = |fast, balanced, maximum, none| match self.compression {
            Compression::Fast => fast,
            Compression::Balanced => balanced,
            Compression::Maximum => maximum,
            Compression::None => none,
        };
        self.encoder = Some(match self.format {
            ArchiveFormat::Tar => Encoder::Plain(file),
            ArchiveFormat::TarGz => {
                let level = flate2::Compression::new(pick(1, 6, 9, 0));
                Encoder::Gz(flate2::write::GzEncoder::new(file, level))
            }
            ArchiveFormat::TarBz2 => {
                let level = bzip2::Compression::new(pick(1, 6, 9, 1));
                Encoder::Bz(bzip2::write::BzEncoder::new(file, level))
            }
            ArchiveFormat::TarXz => Encoder::Xz(xz2::write::XzEncoder::new(file, pick(2, 6, 9, 0))),
            ArchiveFormat::TarZst => {
                let level = pick(1, 7, 19, 0) as i32;
                Encoder::Zst(zstd::stream::write::Encoder::new(file, level)?)
            }
            _ => bail!("not a tar format"),
        });
        Ok(())
    }

    fn close(&mut self) -> Result<File> {
        Ok(
            match self.encoder.take().context("the archive is closed")? {
                Encoder::Plain(file) => file,
                Encoder::Gz(encoder) => encoder.finish()?,
                Encoder::Bz(encoder) => encoder.finish()?,
                Encoder::Xz(encoder) => encoder.finish()?,
                Encoder::Zst(encoder) => encoder.finish()?,
            },
        )
    }

    fn save(&mut self) -> Result<u64> {
        let mut file = self.close()?;
        let length = file.stream_position()?;
        file.sync_data()?;
        self.open(file)?;
        Ok(length)
    }

    fn encoder(&mut self) -> io::Result<&mut dyn Write> {
        Ok(match self.encoder.as_mut() {
            Some(Encoder::Plain(file)) => file,
            Some(Encoder::Gz(encoder)) => encoder,
            Some(Encoder::Bz(encoder)) => encoder,
            Some(Encoder::Xz(encoder)) => encoder,
            Some(Encoder::Zst(encoder)) => encoder,
            None => return Err(io::Error::other("the archive is closed")),
        })
    }
}

impl Write for Frames {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.encoder()?.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.encoder()?.flush()
    }
}

struct Sink {
    file: File,
    failed: bool,
}

impl Sink {
    fn new(file: File) -> Self {
        Self {
            file,
            failed: false,
        }
    }

    fn attempt<T>(&mut self, act: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
        if self.failed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let result = act(&mut self.file);
        self.failed = result
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::Interrupted);
        result
    }
}

impl Read for Sink {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.attempt(|file| file.read(buffer))
    }
}

impl Write for Sink {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.attempt(|file| file.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.attempt(|file| file.flush())
    }
}

impl Seek for Sink {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.attempt(|file| file.seek(to))
    }
}

enum Output {
    Tar(Box<tar::Builder<Frames>>),
    Zip(Option<Box<zip::ZipWriter<Sink>>>, File),
}

struct Item {
    source: PathBuf,
    name: PathBuf,
    meta: Metadata,
}

struct Packer<'p, 'a, 'c> {
    output: Output,
    part: &'p Path,
    options: zip::write::SimpleFileOptions,
    meter: &'p mut Meter<'c>,
    journal: Option<&'a Journal>,
    names: Checksum,
    entries: u64,
    skip: Option<Saved>,
    saved: (Instant, u64),
    index: Option<PathBuf>,
    links: HashMap<(u64, u64), PathBuf>,
}

fn index_at(folder: &Path, length: u64) -> PathBuf {
    folder.join(format!("{INDEX_PREFIX}-{length}"))
}

fn reopened(
    part: &Path,
    saved: &Saved,
    format: ArchiveFormat,
    journal: Option<&Journal>,
) -> Result<File> {
    let mut file = File::options().read(true).write(true).open(part)?;
    anyhow::ensure!(
        file.metadata()?.len() >= saved.length,
        "the archive is short"
    );
    file.set_len(saved.length)?;
    file.seek(SeekFrom::End(0))?;
    if format == ArchiveFormat::Zip {
        let folder = journal.context("nothing was saved")?.aside();
        file.write_all(&fs::read(index_at(&folder, saved.length))?)?;
    }
    Ok(file)
}

fn append_at(file: File, end: u64) -> Result<Box<zip::ZipWriter<Sink>>> {
    let mut place = file.try_clone()?;
    let zip = Box::new(zip::ZipWriter::new_append(Sink::new(file))?);
    place.set_len(end)?;
    place.seek(SeekFrom::Start(end))?;
    Ok(zip)
}

pub(super) fn pack(
    sources: &[PathBuf],
    part: &Path,
    file: File,
    how: (ArchiveFormat, Compression),
    meter: &mut Meter,
) -> Result<()> {
    write(sources, part, file, how, None, meter)
}

pub(super) fn resume(
    sources: &[PathBuf],
    part: &Path,
    how: (ArchiveFormat, Compression),
    saved: Saved,
    meter: &mut Meter,
) -> Result<()> {
    let file = reopened(part, &saved, how.0, meter.ctx.journal.as_ref())?;
    write(sources, part, file, how, Some(saved), meter)
}

fn write(
    sources: &[PathBuf],
    part: &Path,
    file: File,
    (format, compression): (ArchiveFormat, Compression),
    skip: Option<Saved>,
    meter: &mut Meter,
) -> Result<()> {
    let ctx = meter.ctx;
    let output = if format == ArchiveFormat::Zip {
        let place = file.try_clone()?;
        let zip = match &skip {
            Some(saved) => append_at(file, saved.length)?,
            None => Box::new(zip::ZipWriter::new(Sink::new(file))),
        };
        Output::Zip(Some(zip), place)
    } else {
        Output::Tar(Box::new(tar::Builder::new(Frames::new(
            file,
            format,
            compression,
        )?)))
    };
    let method = if compression == Compression::None {
        zip::CompressionMethod::Stored
    } else {
        zip::CompressionMethod::Deflated
    };
    let level = match compression {
        Compression::Fast => Some(1),
        Compression::Balanced => Some(6),
        Compression::Maximum => Some(9),
        Compression::None => None,
    };
    let mut options = zip::write::SimpleFileOptions::default()
        .compression_method(method)
        .large_file(true);
    if let Some(level) = level {
        options = options.compression_level(Some(level));
    }
    let mut packer = Packer {
        output,
        part,
        options,
        saved: (Instant::now(), 0),
        meter,
        journal: ctx.journal.as_ref(),
        names: Checksum::new(ChecksumType::Md5).context("starting a checksum")?,
        entries: 0,
        skip,
        index: None,
        links: HashMap::new(),
    };
    for (source, top) in sources.iter().zip(super::top_names(sources)) {
        packer.add_tree(source, &top)?;
    }
    anyhow::ensure!(packer.skip.is_none(), "the folder changed");
    packer.finish()
}

pub(super) fn found(root: &Path, entry: walkdir::Result<walkdir::DirEntry>) -> Result<PathBuf> {
    entry.map(walkdir::DirEntry::into_path).map_err(|error| {
        let at = error.path().unwrap_or(root).to_owned();
        let code = error.io_error().and_then(io::Error::raw_os_error);
        refusal(
            &at,
            code.map_or_else(|| error.into(), io::Error::from_raw_os_error),
        )
    })
}

pub(super) fn open(path: &Path) -> Result<File> {
    File::open(path).map_err(|error| refusal(path, error))
}

fn refusal(path: &Path, error: io::Error) -> anyhow::Error {
    let name = path.file_name().unwrap_or(path.as_os_str()).display();
    match error.kind() {
        io::ErrorKind::PermissionDenied => {
            anyhow::anyhow!("You don’t have permission to read “{name}”")
        }
        io::ErrorKind::NotFound => anyhow::anyhow!("“{name}” is no longer there"),
        _ => error.into(),
    }
}

impl Packer<'_, '_, '_> {
    fn add_tree(&mut self, root: &Path, top: &Path) -> Result<()> {
        anyhow::ensure!(!top.as_os_str().is_empty(), "source has no name");
        let walk = walkdir::WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name();
        for entry in walk {
            if !self.meter.ctx.wait_here() {
                return self.stop();
            }
            let source = found(root, entry)?;
            let within = source.strip_prefix(root)?;
            let name = if within.as_os_str().is_empty() {
                top.to_path_buf()
            } else {
                top.join(within)
            };
            let Some(from) = self.next(&name)? else {
                continue;
            };
            let item = Item {
                meta: source.symlink_metadata()?,
                source,
                name,
            };
            self.add(&item, from)?;
            self.completed(&item.name);
            self.meter.finished(&item.source);
            self.save_if_due(None)?;
        }
        Ok(())
    }

    fn next(&mut self, name: &Path) -> Result<Option<Option<Partial>>> {
        let done = self
            .skip
            .as_ref()
            .is_some_and(|saved| self.entries < saved.entries);
        let from = match self.skip.take_if(|_| !done) {
            Some(saved) => {
                anyhow::ensure!(self.digest() == saved.names, "the folder changed");
                self.meter.items = saved.entries;
                self.meter.bytes = saved.bytes;
                self.saved.1 = saved.bytes;
                self.links.extend(
                    saved.links.into_iter().map(|(key, name)| {
                        (key, PathBuf::from(std::ffi::OsString::from_vec(name)))
                    }),
                );
                saved.partial
            }
            None => None,
        };
        if done {
            self.completed(name);
            return Ok(None);
        }
        Ok(Some(from))
    }

    fn completed(&mut self, name: &Path) {
        self.names.update(name.as_os_str().as_bytes());
        self.names.update(&[0]);
        self.entries += 1;
    }

    fn digest(&self) -> String {
        self.names.clone().string().unwrap_or_default()
    }

    fn add(&mut self, item: &Item, from: Option<Partial>) -> Result<()> {
        match &mut self.output {
            Output::Tar(_) => self.add_to_tar(item, from),
            Output::Zip(zip, place) => {
                let zip = zip.as_mut().context("the archive is closed")?;
                let added = add_to_zip(zip, item, self.options, self.meter);
                if added.is_err() && self.meter.ctx.suspended() {
                    zip.abort_file()?;
                    let end = place.stream_position()?;
                    place.set_len(end)?;
                    return self.stop();
                }
                added
            }
        }
    }

    fn tar(&mut self) -> Result<&mut tar::Builder<Frames>> {
        match &mut self.output {
            Output::Tar(tar) => Ok(tar),
            Output::Zip(..) => bail!("not a tar format"),
        }
    }

    fn add_to_tar(&mut self, item: &Item, from: Option<Partial>) -> Result<()> {
        let Item { source, name, meta } = item;
        if let Some(partial) = from {
            anyhow::ensure!(
                Partial::of(meta, partial.offset) == partial,
                "{} changed",
                source.display()
            );
            return self.body(item, partial.offset);
        }
        if meta.is_file() && meta.nlink() > 1 {
            let key = (meta.dev(), meta.ino());
            if let Some(previous) = self.links.get(&key).cloned() {
                let mut header = tar::Header::new_gnu();
                header.set_metadata(meta);
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                self.tar()?.append_link(&mut header, name, previous)?;
                self.meter.bytes += meta.len();
                return Ok(());
            }
            self.links.insert(key, name.clone());
        }
        if meta.is_symlink() {
            let target = fs::read_link(source)?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            return Ok(self.tar()?.append_link(&mut header, name, target)?);
        }
        if meta.is_dir() {
            return Ok(self.tar()?.append_dir(name, source)?);
        }
        if meta.blocks() * TAR_BLOCK < meta.len() {
            self.tar()?.append_file(name, &mut open(source)?)?;
            self.meter.bytes += meta.len();
            return Ok(());
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata(meta);
        self.tar()?.append_data(&mut header, name, io::empty())?;
        self.body(item, 0)
    }

    fn body(&mut self, item: &Item, mut offset: u64) -> Result<()> {
        let mut file = open(&item.source)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = vec![0; BODY_CHUNK];
        while offset < item.meta.len() {
            if !self.meter.ctx.wait_here() {
                self.save_if_due(Some(Partial::of(&item.meta, offset)))?;
                bail!(STOPPED);
            }
            let wanted = (item.meta.len() - offset).min(BODY_CHUNK as u64) as usize;
            let read = file.read(&mut buffer[..wanted])?;
            anyhow::ensure!(
                read > 0,
                "{} changed while it was being compressed",
                item.source.display()
            );
            self.tar()?.get_mut().write_all(&buffer[..read])?;
            offset += read as u64;
            self.meter.read(read as u64, &item.source);
            if offset < item.meta.len() {
                self.save_if_due(Some(Partial::of(&item.meta, offset)))?;
            }
        }
        let over = offset % TAR_BLOCK;
        if over > 0 {
            let padding = [0; TAR_BLOCK as usize];
            let missing = (TAR_BLOCK - over) as usize;
            self.tar()?.get_mut().write_all(&padding[..missing])?;
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if self.skip.is_none() {
            self.save_if_due(None)?;
        }
        bail!(STOPPED)
    }

    fn save_if_due(&mut self, partial: Option<Partial>) -> Result<()> {
        let Some(journal) = self.journal else {
            return Ok(());
        };
        let due = self.saved.0.elapsed() >= SAVE_EVERY
            && self.meter.bytes.saturating_sub(self.saved.1) >= SAVE_BYTES;
        if !due && !self.meter.ctx.suspended() {
            return Ok(());
        }
        let length = match &mut self.output {
            Output::Tar(tar) => tar.get_mut().save()?,
            Output::Zip(..) => self.save_zip(&journal.aside())?,
        };
        let saved = Saved {
            entries: self.entries,
            names: self.digest(),
            length,
            bytes: self.meter.bytes,
            partial,
            links: self
                .links
                .iter()
                .map(|(key, path)| (*key, path.as_os_str().as_bytes().to_vec()))
                .collect(),
        };
        journal.packed(self.part, &saved)?;
        let index = index_at(&journal.aside(), length);
        if let Some(old) = self.index.replace(index.clone())
            && old != index
        {
            let _ = fs::remove_file(old);
        }
        self.saved = (Instant::now(), self.meter.bytes);
        Ok(())
    }

    fn save_zip(&mut self, folder: &Path) -> Result<u64> {
        let Output::Zip(zip, _) = &mut self.output else {
            bail!("not a zip archive");
        };
        let mut file = zip.take().context("the archive is closed")?.finish()?.file;
        let end = file.metadata()?.len();
        let start = zip::ZipArchive::new(file.try_clone()?)?.central_directory_start();
        crate::safe_fs::ensure_real_dir(folder)?;
        let mut index = File::create(index_at(folder, start))?;
        file.seek(SeekFrom::Start(start))?;
        io::copy(&mut (&file).take(end - start), &mut index)?;
        index.sync_data()?;
        file.sync_data()?;
        *zip = Some(append_at(file, start)?);
        Ok(start)
    }

    fn finish(self) -> Result<()> {
        match self.output {
            Output::Tar(mut tar) => {
                tar.finish()?;
                tar.get_mut().close()?;
            }
            Output::Zip(zip, _) => {
                zip.context("the archive is closed")?.finish()?;
            }
        }
        Ok(())
    }
}

fn zip_time(meta: &Metadata) -> zip::DateTime {
    let Ok(modified) = meta.modified() else {
        return zip::DateTime::default();
    };
    let at = chrono::DateTime::<chrono::Local>::from(modified);
    zip::DateTime::from_date_and_time(
        at.year().clamp(0, u16::MAX.into()) as u16,
        at.month() as u8,
        at.day() as u8,
        at.hour() as u8,
        at.minute() as u8,
        at.second() as u8,
    )
    .unwrap_or_default()
}

fn add_to_zip(
    zip: &mut zip::ZipWriter<Sink>,
    item: &Item,
    options: zip::write::SimpleFileOptions,
    meter: &mut Meter,
) -> Result<()> {
    let name = item.name.to_string_lossy().into_owned();
    let options = options.last_modified_time(zip_time(&item.meta));
    if item.meta.is_symlink() {
        let target = fs::read_link(&item.source)?;
        return Ok(zip.add_symlink(&name, target.to_string_lossy(), options)?);
    }
    if item.meta.is_dir() {
        let options = options.unix_permissions(item.meta.mode() & 0o777);
        return Ok(zip.add_directory(format!("{name}/"), options)?);
    }
    zip.start_file(&name, options.unix_permissions(item.meta.mode() & 0o777))?;
    let file = open(&item.source)?;
    let mut body = Metered::new(file, item.meta.len(), &item.source, meter);
    let mut buffer = vec![0u8; BODY_CHUNK];
    loop {
        let read = body.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        zip.write_all(&buffer[..read])?;
    }
    Ok(())
}
