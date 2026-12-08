use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::entry::{Entry, system_time_from_unix};
use crate::listing::ListOptions;
use crate::location::ArchiveLocation;
use crate::operations::{OpContext, OpReport};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    SevenZip,
    Rar,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl ArchiveFormat {
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP",
            ArchiveFormat::Tar => "TAR",
            ArchiveFormat::TarGz => "TAR.GZ",
            ArchiveFormat::TarBz2 => "TAR.BZ2",
            ArchiveFormat::TarXz => "TAR.XZ",
            ArchiveFormat::TarZst => "TAR.ZST",
            ArchiveFormat::SevenZip => "7Z",
            ArchiveFormat::Rar => "RAR",
            ArchiveFormat::Gzip => "GZ",
            ArchiveFormat::Bzip2 => "BZ2",
            ArchiveFormat::Xz => "XZ",
            ArchiveFormat::Zstd => "ZST",
        }
    }

    pub fn is_tar(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Tar
                | ArchiveFormat::TarGz
                | ArchiveFormat::TarBz2
                | ArchiveFormat::TarXz
                | ArchiveFormat::TarZst
        )
    }

    pub fn is_single_stream(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Gzip | ArchiveFormat::Bzip2 | ArchiveFormat::Xz | ArchiveFormat::Zstd
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    Fast,
    Balanced,
    Maximum,
    None,
}

#[derive(Clone, Debug)]
pub struct Member {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub encrypted: bool,
    pub index: usize,
}

#[derive(Clone, Debug)]
pub struct Catalog {
    pub source: PathBuf,
    pub format: ArchiveFormat,
    pub members: Vec<Member>,
    pub modified: Option<SystemTime>,
    pub compressed_size: u64,
    pub encrypted: bool,
}

static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Option<SystemTime>, u64, Arc<Catalog>)>>> =
    OnceLock::new();

pub fn format_for(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    Some(if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        ArchiveFormat::TarGz
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz") {
        ArchiveFormat::TarBz2
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        ArchiveFormat::TarXz
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        ArchiveFormat::TarZst
    } else if name.ends_with(".tar") {
        ArchiveFormat::Tar
    } else if name.ends_with(".zip") {
        ArchiveFormat::Zip
    } else if name.ends_with(".7z") {
        ArchiveFormat::SevenZip
    } else if name.ends_with(".rar") {
        ArchiveFormat::Rar
    } else if name.ends_with(".gz") {
        ArchiveFormat::Gzip
    } else if name.ends_with(".bz2") {
        ArchiveFormat::Bzip2
    } else if name.ends_with(".xz") {
        ArchiveFormat::Xz
    } else if name.ends_with(".zst") {
        ArchiveFormat::Zstd
    } else {
        return None;
    })
}

pub fn catalog(path: &Path) -> Result<Arc<Catalog>> {
    catalog_with_password(path, None)
}

pub fn catalog_with_password(path: &Path, password: Option<&str>) -> Result<Arc<Catalog>> {
    let modified = path.metadata().and_then(|m| m.modified()).ok();
    let len = path.metadata().map(|m| m.len()).unwrap_or(0);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((m, l, catalog)) = cache.lock().unwrap().get(path) {
        if *m == modified && *l == len {
            return Ok(catalog.clone());
        }
    }
    let catalog = Arc::new(read_catalog(path, modified, password)?);
    cache
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), (modified, len, catalog.clone()));
    Ok(catalog)
}

fn read_catalog(
    path: &Path,
    modified: Option<SystemTime>,
    password: Option<&str>,
) -> Result<Catalog> {
    let format = format_for(path).context("not an archive")?;
    let compressed_size = path.metadata().map(|m| m.len()).unwrap_or(0);
    let members = match format {
        ArchiveFormat::Zip => read_zip(path)?,
        f if f.is_tar() => read_tar(path, f)?,
        ArchiveFormat::Gzip | ArchiveFormat::Bzip2 | ArchiveFormat::Xz | ArchiveFormat::Zstd => {
            let name = name_without_suffix(path);
            vec![Member {
                path: name,
                is_dir: false,
                size: 0,
                modified,
                encrypted: false,
                index: 0,
            }]
        }
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => read_seven(path, password)?,
        _ => unreachable!(),
    };
    let encrypted = members.iter().any(|m| m.encrypted);
    Ok(Catalog {
        source: path.to_path_buf(),
        format,
        members,
        modified,
        compressed_size,
        encrypted,
    })
}

fn name_without_suffix(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for suffix in [".gz", ".bz2", ".xz", ".zst"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    name
}

fn read_zip(path: &Path) -> Result<Vec<Member>> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name().to_string();
        if name.is_empty() {
            continue;
        }
        out.push(Member {
            is_dir: name.ends_with('/') || entry.is_dir(),
            path: normalize_member(&name),
            size: entry.size(),
            modified: None,
            encrypted: entry.encrypted(),
            index: i,
        });
    }
    Ok(out)
}

fn read_tar(path: &Path, format: ArchiveFormat) -> Result<Vec<Member>> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = match format {
        ArchiveFormat::Tar => Box::new(BufReader::new(file)),
        ArchiveFormat::TarGz => Box::new(flate2::read::GzDecoder::new(BufReader::new(file))),
        ArchiveFormat::TarBz2 => Box::new(bzip2::read::BzDecoder::new(BufReader::new(file))),
        ArchiveFormat::TarXz => Box::new(xz2::read::XzDecoder::new(BufReader::new(file))),
        ArchiveFormat::TarZst => Box::new(zstd::stream::read::Decoder::new(BufReader::new(file))?),
        _ => unreachable!(),
    };
    let mut archive = tar::Archive::new(reader);
    let mut out = Vec::new();
    for (i, entry) in archive.entries()?.enumerate() {
        let entry = entry?;
        let header = entry.header();
        let path = entry.path()?.to_string_lossy().into_owned();
        if path.is_empty() {
            continue;
        }
        let modified = header
            .mtime()
            .ok()
            .and_then(|s| system_time_from_unix(s as i64));
        out.push(Member {
            is_dir: header.entry_type().is_dir(),
            path: normalize_member(&path),
            size: header.size().unwrap_or(0),
            modified,
            encrypted: false,
            index: i,
        });
    }
    Ok(out)
}

fn read_seven(path: &Path, password: Option<&str>) -> Result<Vec<Member>> {
    let Some(seven) = super::xdg::which("7z")
        .or_else(|| super::xdg::which("7zz"))
        .or_else(|| super::xdg::which("7za"))
    else {
        bail!("7-Zip is needed to open this archive");
    };
    let mut command = std::process::Command::new(seven);
    command.arg("l").arg("-slt");
    match password {
        Some(password) => {
            command.arg(format!("-p{password}"));
        }
        None => {
            command.arg("-p");
        }
    }
    let output = command
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .context("listing the archive")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "{}",
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut members = Vec::new();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut after_separator = false;
    let mut index = 0usize;
    let flush = |fields: &mut BTreeMap<String, String>,
                 index: &mut usize,
                 after: bool,
                 out: &mut Vec<Member>| {
        if !after {
            fields.clear();
            return;
        }
        if let Some(path) = fields.get("Path").cloned() {
            let attributes = fields.get("Attributes").map(String::as_str).unwrap_or("");
            let is_dir = fields.get("Folder").is_some_and(|v| v == "+")
                || attributes.starts_with('D')
                || path.ends_with('/');
            let size = fields
                .get("Size")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let modified = fields
                .get("Modified")
                .and_then(|s| {
                    chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f")
                        .ok()
                        .or_else(|| {
                            chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S")
                                .ok()
                        })
                })
                .map(naive_to_system);
            let encrypted = fields.get("Encrypted").is_some_and(|v| v == "+");
            out.push(Member {
                path: normalize_member(&path),
                is_dir,
                size,
                modified,
                encrypted,
                index: *index,
            });
            *index += 1;
        }
        fields.clear();
    };
    for line in text.lines() {
        let line = line.trim_end();
        if line.starts_with("----------") {
            after_separator = true;
            continue;
        }
        if line.is_empty() {
            flush(&mut fields, &mut index, after_separator, &mut members);
            continue;
        }
        if let Some((key, value)) = line.split_once(" = ") {
            fields.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    flush(&mut fields, &mut index, after_separator, &mut members);
    if members.is_empty() {
        bail!("the archive is empty or unreadable");
    }
    Ok(members)
}

fn normalize_member(name: &str) -> String {
    let mut parts = Vec::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => {}
        }
    }
    parts.join("/")
}

pub fn list_folder(location: &ArchiveLocation, opts: ListOptions) -> Result<Vec<Entry>> {
    let catalog = catalog_with_password(&location.source, opts.archive_password.as_deref())?;
    let prefix = location.inner.join("/");
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    for member in &catalog.members {
        let rest = if prefix.is_empty() {
            member.path.as_str()
        } else if let Some(rest) = member.path.strip_prefix(&format!("{prefix}/")) {
            rest
        } else if member.path == prefix {
            continue;
        } else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let mut parts = rest.splitn(2, '/');
        let name = parts.next().unwrap_or(rest);
        if name.is_empty() {
            continue;
        }
        let child_is_dir = parts.next().is_some() || member.is_dir;
        if !opts.show_hidden && name.starts_with('.') {
            continue;
        }
        if !opts.show_backups && name.ends_with('~') {
            continue;
        }
        if child_is_dir {
            entries.entry(name.to_string()).or_insert_with(|| {
                Entry::from_archive(
                    &location.source,
                    &location.inner,
                    name.to_string(),
                    true,
                    0,
                    None,
                    member.index,
                )
            });
        } else {
            entries.insert(
                name.to_string(),
                Entry::from_archive(
                    &location.source,
                    &location.inner,
                    name.to_string(),
                    false,
                    member.size,
                    member.modified,
                    member.index,
                ),
            );
        }
    }
    let mut out: Vec<Entry> = entries.into_values().collect();
    out.sort_by(|a, b| {
        b.is_dir()
            .cmp(&a.is_dir())
            .then_with(|| crate::entry::natural_cmp(&a.name, &b.name))
    });
    Ok(out)
}

pub fn find_member<'a>(catalog: &'a Catalog, inner: &[String], name: &str) -> Option<&'a Member> {
    let mut full = inner.join("/");
    if !full.is_empty() {
        full.push('/');
    }
    full.push_str(name);
    catalog
        .members
        .iter()
        .find(|m| m.path == full || m.path.trim_end_matches('/') == full)
}

pub fn member_path(location: &ArchiveLocation) -> String {
    location.inner.join("/")
}

fn sanitize_extract_path(dest: &Path, name: &str) -> Result<PathBuf> {
    let mut out = dest.to_path_buf();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => bail!("the archive contains an unsafe path"),
        }
    }
    if !out.starts_with(dest) {
        bail!("the archive contains an unsafe path");
    }
    Ok(out)
}

pub fn extract_member_to_temp(
    location: &ArchiveLocation,
    name: &str,
    password: Option<&str>,
) -> Result<PathBuf> {
    let catalog = catalog_with_password(&location.source, password)?;
    let member =
        find_member(&catalog, &location.inner, name).context("the archive member is missing")?;
    if member.is_dir {
        bail!("that member is a folder");
    }
    let dir = std::env::temp_dir().join(format!("tally-extract-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let dest = dir.join(sanitize_filename(&member.path));
    if dest.exists() {
        return Ok(dest);
    }
    extract_into(
        &catalog,
        Some(&[member.path.clone()]),
        &dir,
        password,
        &OpContext::default(),
    )?;
    if dest.exists() {
        Ok(dest)
    } else {
        let candidate = dir.join(&member.path);
        if candidate.exists() {
            Ok(candidate)
        } else {
            bail!("the archive member could not be extracted")
        }
    }
}

fn sanitize_filename(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_string()
}

pub fn read_member_text(
    location: &ArchiveLocation,
    name: &str,
    password: Option<&str>,
    max: usize,
) -> Result<String> {
    let catalog = catalog_with_password(&location.source, password)?;
    let member =
        find_member(&catalog, &location.inner, name).context("the archive member is missing")?;
    match catalog.format {
        ArchiveFormat::Zip => {
            let file = File::open(&catalog.source)?;
            let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
            let mut entry = archive.by_index(member.index)?;
            let mut buf = Vec::new();
            entry.by_ref().take(max as u64).read_to_end(&mut buf)?;
            Ok(String::from_utf8_lossy(&buf).into_owned())
        }
        f if f.is_tar() => {
            let file = File::open(&catalog.source)?;
            let reader: Box<dyn Read> = match f {
                ArchiveFormat::Tar => Box::new(BufReader::new(file)),
                ArchiveFormat::TarGz => {
                    Box::new(flate2::read::GzDecoder::new(BufReader::new(file)))
                }
                ArchiveFormat::TarBz2 => {
                    Box::new(bzip2::read::BzDecoder::new(BufReader::new(file)))
                }
                ArchiveFormat::TarXz => Box::new(xz2::read::XzDecoder::new(BufReader::new(file))),
                ArchiveFormat::TarZst => {
                    Box::new(zstd::stream::read::Decoder::new(BufReader::new(file))?)
                }
                _ => unreachable!(),
            };
            let mut archive = tar::Archive::new(reader);
            for (i, entry) in archive.entries()?.enumerate() {
                if i == member.index {
                    let mut entry = entry?;
                    let mut buf = Vec::new();
                    entry.by_ref().take(max as u64).read_to_end(&mut buf)?;
                    return Ok(String::from_utf8_lossy(&buf).into_owned());
                }
            }
            bail!("the archive member is missing")
        }
        _ => {
            let temp = extract_member_to_temp(location, name, password)?;
            let bytes = fs::read(temp)?;
            Ok(String::from_utf8_lossy(&bytes[..bytes.len().min(max)]).into_owned())
        }
    }
}

pub fn extract(
    path: &Path,
    members: Option<&[String]>,
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let catalog = catalog_with_password(path, password)?;
    extract_into(&catalog, members, dest, password, ctx)
}

fn extract_into(
    catalog: &Catalog,
    members: Option<&[String]>,
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    fs::create_dir_all(dest)?;
    let members = members
        .map(|m| m.to_vec())
        .unwrap_or_else(|| catalog.members.iter().map(|m| m.path.clone()).collect());
    let selected: std::collections::HashSet<&str> = members.iter().map(String::as_str).collect();
    let mut report = OpReport {
        operation: "Extract".into(),
        ..OpReport::default()
    };
    let start = Instant::now();
    match catalog.format {
        ArchiveFormat::Zip => {
            let file = File::open(&catalog.source)?;
            let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
            for i in 0..archive.len() {
                if !ctx.wait_here() {
                    report.cancelled = true;
                    break;
                }
                let mut entry = match archive.by_index(i) {
                    Ok(entry) => entry,
                    Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                        bail!("this archive is encrypted; 7-Zip is needed")
                    }
                    Err(e) => return Err(e.into()),
                };
                let name = entry.name().to_string();
                if !selected.contains(name.trim_end_matches('/'))
                    && !selected.contains(name.as_str())
                {
                    continue;
                }
                let out = sanitize_extract_path(dest, &name)?;
                if entry.is_dir() {
                    fs::create_dir_all(&out)?;
                    continue;
                }
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut file = File::create(&out)?;
                io::copy(&mut entry, &mut file)?;
                report.bytes += entry.size();
                report.items += 1;
                report.created.push(out.clone());
                ctx.report(crate::operations::Progress {
                    operation: "Extract".into(),
                    current: out,
                    done_items: report.items,
                    total_items: selected.len() as u64,
                    done_bytes: report.bytes,
                    total_bytes: catalog
                        .members
                        .iter()
                        .filter(|m| !m.is_dir)
                        .map(|m| m.size)
                        .sum(),
                    paused: false,
                });
            }
        }
        f if f.is_tar() => {
            let file = File::open(&catalog.source)?;
            let reader: Box<dyn Read> = match f {
                ArchiveFormat::Tar => Box::new(BufReader::new(file)),
                ArchiveFormat::TarGz => {
                    Box::new(flate2::read::GzDecoder::new(BufReader::new(file)))
                }
                ArchiveFormat::TarBz2 => {
                    Box::new(bzip2::read::BzDecoder::new(BufReader::new(file)))
                }
                ArchiveFormat::TarXz => Box::new(xz2::read::XzDecoder::new(BufReader::new(file))),
                ArchiveFormat::TarZst => {
                    Box::new(zstd::stream::read::Decoder::new(BufReader::new(file))?)
                }
                _ => unreachable!(),
            };
            let mut archive = tar::Archive::new(reader);
            for entry in archive.entries()? {
                if !ctx.wait_here() {
                    report.cancelled = true;
                    break;
                }
                let mut entry = entry?;
                let path = entry.path()?.to_string_lossy().into_owned();
                let normalized = normalize_member(&path);
                if !selected.contains(normalized.as_str()) {
                    continue;
                }
                if entry.header().entry_type().is_dir() {
                    fs::create_dir_all(sanitize_extract_path(dest, &normalized)?)?;
                    continue;
                }
                let out = sanitize_extract_path(dest, &normalized)?;
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)?;
                }
                entry.unpack(&out)?;
                report.items += 1;
                report.bytes += entry.size();
                report.created.push(out);
            }
        }
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => {
            let seven = super::xdg::which("7z")
                .or_else(|| super::xdg::which("7zz"))
                .or_else(|| super::xdg::which("7za"))
                .context("7-Zip is needed for this archive")?;
            let mut command = std::process::Command::new(seven);
            command
                .arg("x")
                .arg("-y")
                .arg(format!("-o{}", dest.display()))
                .arg("-spf");
            if let Some(password) = password {
                command.arg(format!("-p{password}"));
            } else {
                command.arg("-p");
            }
            command
                .arg("--")
                .arg(&catalog.source)
                .args(&members)
                .stdin(std::process::Stdio::null());
            let mut child = command.spawn()?;
            loop {
                if !ctx.wait_here() {
                    let _ = child.kill();
                    report.cancelled = true;
                    break;
                }
                if child.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let status = child.wait()?;
            if !status.success() && !report.cancelled {
                bail!("7-Zip could not extract the archive");
            }
            report.items = members.len() as u64;
        }
        ArchiveFormat::Gzip | ArchiveFormat::Bzip2 | ArchiveFormat::Xz | ArchiveFormat::Zstd => {
            let file = File::open(&catalog.source)?;
            let mut reader: Box<dyn Read> = match catalog.format {
                ArchiveFormat::Gzip => Box::new(flate2::read::GzDecoder::new(BufReader::new(file))),
                ArchiveFormat::Bzip2 => Box::new(bzip2::read::BzDecoder::new(BufReader::new(file))),
                ArchiveFormat::Xz => Box::new(xz2::read::XzDecoder::new(BufReader::new(file))),
                ArchiveFormat::Zstd => {
                    Box::new(zstd::stream::read::Decoder::new(BufReader::new(file))?)
                }
                _ => unreachable!(),
            };
            let name = members
                .first()
                .cloned()
                .unwrap_or_else(|| name_without_suffix(&catalog.source));
            let out = sanitize_extract_path(dest, &name)?;
            let mut file = File::create(&out)?;
            io::copy(&mut reader, &mut file)?;
            report.items = 1;
            report.created.push(out);
        }
        _ => unreachable!(),
    }
    report.succeeded = report.items as usize;
    report.elapsed = start.elapsed();
    Ok(report)
}

pub fn create(
    sources: &[PathBuf],
    destination: &Path,
    format: ArchiveFormat,
    compression: Compression,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let start = Instant::now();
    let mut report = OpReport {
        operation: "Compress".into(),
        ..OpReport::default()
    };
    if sources.is_empty() {
        bail!("nothing to compress");
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    match format {
        ArchiveFormat::Zip => create_zip(sources, destination, compression, &mut report, ctx)?,
        f if f.is_tar() => create_tar(sources, destination, f, compression, &mut report, ctx)?,
        ArchiveFormat::SevenZip => {
            let seven = super::xdg::which("7z")
                .or_else(|| super::xdg::which("7zz"))
                .context("7-Zip is needed to create 7z archives")?;
            let mut command = std::process::Command::new(seven);
            command.arg("a").arg("-y");
            match compression {
                Compression::Fast => {
                    command.arg("-mx=1");
                }
                Compression::Balanced => {
                    command.arg("-mx=5");
                }
                Compression::Maximum => {
                    command.arg("-mx=9");
                }
                Compression::None => {
                    command.arg("-mx=0");
                }
            }
            if let Some(password) = password {
                command.arg(format!("-p{password}")).arg("-mhe=on");
            }
            command.arg(destination);
            for source in sources {
                command.arg(source);
            }
            let status = command.stdin(std::process::Stdio::null()).status()?;
            if !status.success() {
                bail!("7-Zip could not create the archive");
            }
            report.items = sources.len() as u64;
        }
        _ => bail!("this archive format cannot be created"),
    }
    report.succeeded = report.items as usize;
    report.created.push(destination.to_path_buf());
    report.elapsed = start.elapsed();
    Ok(report)
}

fn create_zip(
    sources: &[PathBuf],
    destination: &Path,
    compression: Compression,
    report: &mut OpReport,
    ctx: &OpContext,
) -> Result<()> {
    let file = File::create(destination)?;
    let mut zip = zip::ZipWriter::new(file);
    let level = match compression {
        Compression::Fast => zip::CompressionMethod::Deflated,
        Compression::Balanced => zip::CompressionMethod::Deflated,
        Compression::Maximum => zip::CompressionMethod::Deflated,
        Compression::None => zip::CompressionMethod::Stored,
    };
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(level)
        .large_file(true);
    for source in sources {
        add_zip_path(
            &mut zip,
            source,
            source.file_name().context("source has no name")?,
            &options,
            report,
            ctx,
        )?;
    }
    zip.finish()?;
    Ok(())
}

fn add_zip_path(
    zip: &mut zip::ZipWriter<File>,
    path: &Path,
    name: &std::ffi::OsStr,
    options: &zip::write::SimpleFileOptions,
    report: &mut OpReport,
    ctx: &OpContext,
) -> Result<()> {
    if !ctx.wait_here() {
        bail!("cancelled");
    }
    let name = name.to_string_lossy().replace('\\', "/");
    let meta = path.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(path)?;
            let opts = options.unix_permissions(0o120777);
            zip.start_file(&name, opts)?;
            zip.write_all(target.to_string_lossy().as_bytes())?;
        }
        report.items += 1;
        return Ok(());
    }
    if meta.is_dir() {
        zip.add_directory(format!("{name}/"), *options)?;
        for child in fs::read_dir(path)?.flatten() {
            let child_name = child.file_name();
            let full = format!("{name}/{}", child_name.to_string_lossy());
            add_zip_path(
                zip,
                &child.path(),
                std::ffi::OsStr::new(&full),
                options,
                report,
                ctx,
            )?;
        }
        return Ok(());
    }
    zip.start_file(&name, *options)?;
    let mut file = File::open(path)?;
    io::copy(&mut file, zip)?;
    report.items += 1;
    report.bytes += meta.len();
    Ok(())
}

fn create_tar(
    sources: &[PathBuf],
    destination: &Path,
    format: ArchiveFormat,
    compression: Compression,
    report: &mut OpReport,
    ctx: &OpContext,
) -> Result<()> {
    let file = File::create(destination)?;
    let writer: Box<dyn Write> = match format {
        ArchiveFormat::Tar => Box::new(file),
        ArchiveFormat::TarGz => {
            let level = match compression {
                Compression::Fast => flate2::Compression::fast(),
                Compression::Balanced => flate2::Compression::default(),
                Compression::Maximum => flate2::Compression::best(),
                Compression::None => flate2::Compression::none(),
            };
            Box::new(flate2::write::GzEncoder::new(file, level))
        }
        ArchiveFormat::TarBz2 => {
            let level = match compression {
                Compression::Fast => bzip2::Compression::fast(),
                Compression::Balanced => bzip2::Compression::default(),
                Compression::Maximum => bzip2::Compression::best(),
                Compression::None => bzip2::Compression::fast(),
            };
            Box::new(bzip2::write::BzEncoder::new(file, level))
        }
        ArchiveFormat::TarXz => Box::new(xz2::write::XzEncoder::new(
            file,
            match compression {
                Compression::Fast => 2,
                Compression::Balanced => 6,
                Compression::Maximum => 9,
                Compression::None => 0,
            },
        )),
        ArchiveFormat::TarZst => Box::new(
            zstd::stream::write::Encoder::new(
                file,
                match compression {
                    Compression::Fast => 1,
                    Compression::Balanced => 7,
                    Compression::Maximum => 19,
                    Compression::None => 0,
                },
            )?
            .auto_finish(),
        ),
        _ => bail!("not a tar format"),
    };
    let mut tar = tar::Builder::new(writer);
    for source in sources {
        if !ctx.wait_here() {
            bail!("cancelled");
        }
        let name = source.file_name().context("source has no name")?;
        append_tar_path(&mut tar, source, Path::new(name), &mut report.items, ctx)?;
    }
    tar.finish()?;
    Ok(())
}

fn append_tar_path<W: Write>(
    tar: &mut tar::Builder<W>,
    source: &Path,
    name: &Path,
    items: &mut u64,
    ctx: &OpContext,
) -> Result<()> {
    if !ctx.wait_here() {
        bail!("cancelled");
    }
    let meta = source.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_cksum();
        tar.append_link(&mut header, name, target)?;
        *items += 1;
        return Ok(());
    }
    if meta.is_dir() {
        tar.append_dir(name, source)?;
        for child in fs::read_dir(source)?.flatten() {
            let child_name = name.join(child.file_name());
            append_tar_path(tar, &child.path(), &child_name, items, ctx)?;
        }
        return Ok(());
    }
    let mut file = File::open(source)?;
    tar.append_file(name, &mut file)?;
    *items += 1;
    Ok(())
}

pub fn suggested_name(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        let name = paths[0]
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Archive".into());
        return format!("{name}.zip");
    }
    "Archive.zip".into()
}

fn naive_to_system(dt: chrono::NaiveDateTime) -> SystemTime {
    let secs = dt.and_utc().timestamp();
    system_time_from_unix(secs).unwrap_or(SystemTime::UNIX_EPOCH)
}

pub fn is_password_error(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("password") || text.contains("encrypted") || text.contains("wrong passphrase")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trip_and_browse() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("sub/b.txt"), "beta").unwrap();
        let zip_path = dir.path().join("test.zip");
        let report = create(
            &[src.clone()],
            &zip_path,
            ArchiveFormat::Zip,
            Compression::Fast,
            None,
            &OpContext::default(),
        )
        .unwrap();
        assert!(report.ok());
        let catalog = catalog(&zip_path).unwrap();
        assert!(catalog.members.iter().any(|m| m.path == "src/a.txt"));
        let out = dir.path().join("out");
        extract(&zip_path, None, &out, None, &OpContext::default()).unwrap();
        assert_eq!(fs::read_to_string(out.join("src/a.txt")).unwrap(), "alpha");
    }
}

#[cfg(test)]
mod seven_tests {
    use super::*;
    #[test]
    fn seven_zip_marks_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        std::fs::write(dir.path().join("src/a.txt"), "a").unwrap();
        if crate::xdg::which("7z").is_none() {
            return;
        }
        let archive = dir.path().join("test.7z");
        let status = std::process::Command::new("7z")
            .arg("a")
            .arg(&archive)
            .arg(dir.path().join("src"))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let catalog = catalog(&archive).unwrap();
        assert!(catalog.members.iter().any(|m| m.path == "src" && m.is_dir));
    }

    #[test]
    fn encrypted_seven_zip_opens_with_password() {
        if crate::xdg::which("7z").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.txt"), "alpha").unwrap();
        let archive = dir.path().join("secret.7z");
        let status = std::process::Command::new("7z")
            .args(["a", "-psecret", "-mhe=on"])
            .arg(&archive)
            .arg(dir.path().join("src"))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(catalog(&archive).is_err());
        let catalog = catalog_with_password(&archive, Some("secret")).unwrap();
        assert!(catalog.members.iter().any(|m| m.path == "src/a.txt"));
        let out = dir.path().join("out");
        extract(&archive, None, &out, Some("secret"), &OpContext::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("src/a.txt")).unwrap(),
            "alpha"
        );
    }
}
