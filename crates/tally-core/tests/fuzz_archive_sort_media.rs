mod own_home;

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::Local;
use image::{DynamicImage, ImageFormat, RgbaImage};
use tally_core::archive::{self, ArchiveFormat};
use tally_core::arrange::{Arrange, Row};
use tally_core::config::{DateFormat, TimeFormat};
use tally_core::entry::{
    self, Entry, EntryKind, GroupKey, LinkState, Sort, SortKey, date_group, format_size,
    format_time, natural_cmp, relative_time, system_time_from_unix,
};
use tally_core::listing::{Entries, ListOptions};
use tally_core::location::ArchiveLocation;
use tally_core::operations::OpContext;
use tally_core::order;
use tally_core::thumbnails;
use tally_core::worker::{self, Rgba};
use tear_pbt::prelude::*;

const ARCHIVE_RUNS: usize = 100;
const SORT_RUNS: usize = 250;
const MEDIA_RUNS: usize = 150;
const SEED_ARCHIVE_MUTATED: u64 = 0x7a11_4001;
const SEED_ARCHIVE_ADVERSARIAL: u64 = 0x7a11_4002;
const SEED_SORT_TOTAL: u64 = 0x7a11_4003;
const SEED_ARRANGE: u64 = 0x7a11_4004;
const SEED_MEDIA_DECODE: u64 = 0x7a11_4005;
const SEED_THUMBNAIL_HELPERS: u64 = 0x7a11_4006;
const CANARY: &[u8] = b"DO_NOT_TOUCH_CANARY";

const STREAM_FORMATS: [(ArchiveFormat, &str); 6] = [
    (ArchiveFormat::Zip, "case.zip"),
    (ArchiveFormat::Tar, "case.tar"),
    (ArchiveFormat::TarGz, "case.tar.gz"),
    (ArchiveFormat::TarBz2, "case.tar.bz2"),
    (ArchiveFormat::TarXz, "case.tar.xz"),
    (ArchiveFormat::TarZst, "case.tar.zst"),
];

const SORT_KEYS: [SortKey; 11] = [
    SortKey::Name,
    SortKey::Type,
    SortKey::Size,
    SortKey::Modified,
    SortKey::Accessed,
    SortKey::Created,
    SortKey::Owner,
    SortKey::Group,
    SortKey::Permissions,
    SortKey::Location,
    SortKey::Items,
];

const GROUP_KEYS: [GroupKey; 3] = [GroupKey::None, GroupKey::Type, GroupKey::Modified];

const NAME_PIECES: [&str; 26] = [
    "a", "A", "b", "B", "ab", "É", "é", "ß", "İ", "i", " ", ".", "..", "-", "_", "~", "0", "1",
    "01", "10", "1.5", "1.50", "1.05", "1.2.3", ".txt", ".TXT",
];

const EXTREME_SECS: [i64; 12] = [
    i64::MIN / 2,
    -10_000_000_000_000,
    -2_208_988_800,
    -86_400,
    -1,
    0,
    1,
    1_700_000_000,
    4_102_444_800,
    253_402_300_799,
    10_000_000_000_000,
    i64::MAX / 2,
];

#[derive(Clone, Debug, Arbitrary)]
enum ByteEdit {
    #[arbitrary(weight = 3)]
    Truncate(u16),
    #[arbitrary(weight = 3)]
    Flip(u16, u8),
    #[arbitrary(weight = 2)]
    Delete(u16, u8),
    #[arbitrary(weight = 2)]
    Insert(u16, u8),
    #[arbitrary(weight = 1)]
    Splice(u16, u8),
}

impl ByteEdit {
    fn apply(&self, bytes: &mut Vec<u8>) {
        let len = bytes.len();
        let pos = |at: u16| usize::from(at) % len.max(1);
        match *self {
            Self::Truncate(at) => bytes.truncate(pos(at)),
            Self::Flip(at, val) => {
                if let Some(slot) = bytes.get_mut(pos(at)) {
                    *slot = val;
                }
            }
            Self::Delete(at, count) => {
                if !bytes.is_empty() {
                    let start = pos(at);
                    let end = bytes.len().min(start + usize::from(count).max(1));
                    bytes.drain(start..end);
                }
            }
            Self::Insert(at, val) => {
                if bytes.len() < 4096 {
                    let at = pos(at).min(bytes.len());
                    bytes.insert(at, val);
                }
            }
            Self::Splice(at, count) => {
                if !bytes.is_empty() && bytes.len() < 2048 {
                    let start = pos(at);
                    let end = bytes.len().min(start + usize::from(count).min(64));
                    let piece = bytes[start..end].to_vec();
                    bytes.splice(start..start, piece);
                }
            }
        }
    }
}

fn mutate(base: &[u8], edits: &[ByteEdit]) -> Vec<u8> {
    let mut bytes = base.to_vec();
    for edit in edits {
        edit.apply(&mut bytes);
    }
    bytes
}

fn build_valid_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn build_valid_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, *name, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn compress_tar(raw_tar: &[u8], format: ArchiveFormat) -> Vec<u8> {
    match format {
        ArchiveFormat::Tar => raw_tar.to_vec(),
        ArchiveFormat::TarGz => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            enc.write_all(raw_tar).unwrap();
            enc.finish().unwrap()
        }
        ArchiveFormat::TarBz2 => {
            let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            enc.write_all(raw_tar).unwrap();
            enc.finish().unwrap()
        }
        ArchiveFormat::TarXz => {
            let mut enc = xz2::write::XzEncoder::new(Vec::new(), 1);
            enc.write_all(raw_tar).unwrap();
            enc.finish().unwrap()
        }
        ArchiveFormat::TarZst => {
            let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
            enc.write_all(raw_tar).unwrap();
            enc.finish().unwrap()
        }
        _ => unreachable!(),
    }
}

fn sample_archives() -> Vec<(ArchiveFormat, &'static str, Vec<u8>)> {
    let files: &[(&str, &[u8])] = &[("dir/hello.txt", b"hello"), ("note.bin", b"\x00\x01\x02")];
    let raw_tar = build_valid_tar(files);
    STREAM_FORMATS
        .iter()
        .map(|&(format, name)| {
            let bytes = if format == ArchiveFormat::Zip {
                build_valid_zip(files)
            } else {
                compress_tar(&raw_tar, format)
            };
            (format, name, bytes)
        })
        .collect()
}

fn append_tar_raw(out: &mut Vec<u8>, name: &[u8], entry_type: u8, link_target: &[u8], data: &[u8]) {
    let mut header = [0u8; 512];
    let nlen = name.len().min(99);
    header[..nlen].copy_from_slice(&name[..nlen]);
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_str = format!("{:011o}\0", data.len());
    header[124..136].copy_from_slice(size_str.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].copy_from_slice(b"        ");
    header[156] = entry_type;
    let llen = link_target.len().min(99);
    header[157..157 + llen].copy_from_slice(&link_target[..llen]);
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    let cksum_str = format!("{cksum:06o}\0 ");
    header[148..156].copy_from_slice(cksum_str.as_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    let pad = (512 - (data.len() % 512)) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
}

fn finish_tar_raw(mut out: Vec<u8>) -> Vec<u8> {
    out.extend(std::iter::repeat_n(0u8, 1024));
    out
}

fn assert_contained(outer: &Path, archive_path: &Path, dest: &Path, canary: &Path) {
    prop_assert_eq!(fs::read(canary).unwrap(), CANARY);
    let outside = canary.parent().unwrap();
    let expected_outer: BTreeSet<PathBuf> = [
        archive_path.to_path_buf(),
        dest.to_path_buf(),
        outside.to_path_buf(),
    ]
    .into_iter()
    .collect();
    let actual_outer: BTreeSet<PathBuf> = fs::read_dir(outer)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    prop_assert_eq!(actual_outer, expected_outer);
    let outside_items: Vec<PathBuf> = fs::read_dir(outside)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    prop_assert_eq!(outside_items, vec![canary.to_path_buf()]);

    let canon_dest = dest.canonicalize().unwrap();
    for entry in walkdir::WalkDir::new(dest)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            let target = fs::read_link(path).unwrap();
            prop_assert!(!target.is_absolute(), "absolute symlink {:?}", target);
            if let Ok(resolved) = fs::canonicalize(path) {
                prop_assert!(
                    resolved.starts_with(&canon_dest),
                    "escaped symlink {:?} -> {:?}",
                    path,
                    resolved
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum AdversarialArchive {
    TarParentTraversal,
    TarAbsolutePath,
    TarSymlinkThenFile,
    TarSymlinkChainEscape,
    TarHardlinkOutside,
    ZipParentTraversal,
    ZipAbsolutePath,
    ZipSymlinkThenFile,
    ZipNulInName,
    TarHugeDeclaredSizes,
    PreExistingSymlinkInDest,
}

fn build_adversarial(
    kind: AdversarialArchive,
    name_suffix: &str,
) -> (ArchiveFormat, &'static str, Vec<u8>, bool) {
    match kind {
        AdversarialArchive::TarParentTraversal => {
            let mut raw = Vec::new();
            let path = format!("../outside/pwned_{name_suffix}");
            append_tar_raw(&mut raw, path.as_bytes(), b'0', b"", b"evil");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::TarAbsolutePath => {
            let mut raw = Vec::new();
            let path = format!("/tmp/tally_escape_{name_suffix}");
            append_tar_raw(&mut raw, path.as_bytes(), b'0', b"", b"evil");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::TarSymlinkThenFile => {
            let mut raw = Vec::new();
            append_tar_raw(&mut raw, b"esc", b'2', b"../outside", b"");
            let file = format!("esc/pwned_{name_suffix}");
            append_tar_raw(&mut raw, file.as_bytes(), b'0', b"", b"evil");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::TarSymlinkChainEscape => {
            let mut raw = Vec::new();
            append_tar_raw(&mut raw, b"a", b'2', b"b", b"");
            append_tar_raw(&mut raw, b"b", b'2', b"../outside", b"");
            append_tar_raw(&mut raw, b"a/pwned", b'0', b"", b"evil");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::TarHardlinkOutside => {
            let mut raw = Vec::new();
            append_tar_raw(&mut raw, b"h", b'1', b"../outside/canary.txt", b"");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::ZipParentTraversal => {
            let path = format!("../outside/pwned_{name_suffix}");
            let bytes = build_valid_zip(&[(path.as_str(), b"evil")]);
            (ArchiveFormat::Zip, "a.zip", bytes, false)
        }
        AdversarialArchive::ZipAbsolutePath => {
            let path = format!("/tmp/tally_escape_{name_suffix}");
            let bytes = build_valid_zip(&[(path.as_str(), b"evil")]);
            (ArchiveFormat::Zip, "a.zip", bytes, false)
        }
        AdversarialArchive::ZipSymlinkThenFile => {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut w = zip::ZipWriter::new(&mut cursor);
                let link_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o120777);
                w.start_file("esc", link_opts).unwrap();
                w.write_all(b"../outside").unwrap();
                let file_opts = zip::write::SimpleFileOptions::default();
                w.start_file(format!("esc/pwned_{name_suffix}"), file_opts)
                    .unwrap();
                w.write_all(b"evil").unwrap();
                w.finish().unwrap();
            }
            (ArchiveFormat::Zip, "a.zip", cursor.into_inner(), false)
        }
        AdversarialArchive::ZipNulInName => {
            let name = format!("a\0b_{name_suffix}.txt");
            let bytes = build_valid_zip(&[(name.as_str(), b"data")]);
            (ArchiveFormat::Zip, "a.zip", bytes, false)
        }
        AdversarialArchive::TarHugeDeclaredSizes => {
            let mut raw = Vec::new();
            for label in ["big1", "big2"] {
                let mut header = [0u8; 512];
                header[..label.len()].copy_from_slice(label.as_bytes());
                header[100..108].copy_from_slice(b"0000644\0");
                header[108..116].copy_from_slice(b"0000000\0");
                header[116..124].copy_from_slice(b"0000000\0");
                header[124] = 0x80;
                header[128..136].copy_from_slice(&(u64::MAX / 2 + 10).to_be_bytes());
                header[136..148].copy_from_slice(b"00000000000\0");
                header[148..156].copy_from_slice(b"        ");
                header[156] = b'0';
                header[257..263].copy_from_slice(b"ustar\0");
                header[263..265].copy_from_slice(b"00");
                let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
                let cksum_str = format!("{cksum:06o}\0 ");
                header[148..156].copy_from_slice(cksum_str.as_bytes());
                raw.extend_from_slice(&header);
            }
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), false)
        }
        AdversarialArchive::PreExistingSymlinkInDest => {
            let mut raw = Vec::new();
            let file = format!("pre/pwned_{name_suffix}");
            append_tar_raw(&mut raw, file.as_bytes(), b'0', b"", b"evil");
            (ArchiveFormat::Tar, "a.tar", finish_tar_raw(raw), true)
        }
    }
}

#[test]
fn damaged_and_arbitrary_archives_never_panic_or_escape_destination() {
    let samples = sample_archives();
    let format_idx = gens::usize_range(0..=samples.len() - 1);
    let mode = gens::one_of([
        gens::constant(0u8),
        gens::constant(1u8),
        gens::constant(2u8),
    ]);
    property(
        (
            format_idx,
            mode,
            gens::vec(ByteEdit::arbitrary(), 1..=4),
            gens::bytes_len(0..=512),
        ),
        |_, (idx, mode, edits, raw)| {
            let (format, filename, valid) = &samples[idx];
            let payload = match mode {
                0 => valid.clone(),
                1 => mutate(valid, &edits),
                _ => raw,
            };
            let outer = tempfile::tempdir().unwrap();
            let outside = outer.path().join("outside");
            fs::create_dir(&outside).unwrap();
            let canary = outside.join("canary.txt");
            fs::write(&canary, CANARY).unwrap();
            let dest = outer.path().join("dest");
            fs::create_dir(&dest).unwrap();
            let archive_path = outer.path().join(filename);
            fs::write(&archive_path, &payload).unwrap();

            let _ = archive::read_members(File::open(&archive_path).unwrap(), *format);
            let loc = ArchiveLocation {
                source: archive_path.clone(),
                inner: Vec::new(),
            };
            let _ = archive::list_folder(&loc, ListOptions::default());
            let extracted =
                archive::extract(&archive_path, None, &dest, None, &OpContext::default());
            if mode == 0 {
                let report = extracted.unwrap();
                prop_assert!(report.ok(), "{:?}", report.failed);
                prop_assert_eq!(fs::read(dest.join("dir/hello.txt")).unwrap(), b"hello");
                prop_assert_eq!(fs::read(dest.join("note.bin")).unwrap(), b"\x00\x01\x02");
            }
            assert_contained(outer.path(), &archive_path, &dest, &canary);
        },
    )
    .id("fuzz-archive-damaged-and-arbitrary")
    .seed(SEED_ARCHIVE_MUTATED)
    .runs(ARCHIVE_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn adversarial_archives_never_write_outside_destination() {
    let suffix = gens::alphanumeric().max_len(8);
    let compression = gens::usize_range(0..=4);
    property(
        (AdversarialArchive::arbitrary(), suffix, compression),
        |_, (kind, suffix, comp)| {
            let (mut format, mut filename, mut bytes, plant_link) =
                build_adversarial(kind, &suffix);
            if format == ArchiveFormat::Tar && comp > 0 {
                let (f, name) = STREAM_FORMATS[comp + 1];
                format = f;
                filename = name;
                bytes = compress_tar(&bytes, format);
            }
            let outer = tempfile::tempdir().unwrap();
            let outside = outer.path().join("outside");
            fs::create_dir(&outside).unwrap();
            let canary = outside.join("canary.txt");
            fs::write(&canary, CANARY).unwrap();
            let dest = outer.path().join("dest");
            fs::create_dir(&dest).unwrap();
            if plant_link {
                symlink(&outside, dest.join("pre")).unwrap();
            }
            let archive_path = outer.path().join(filename);
            fs::write(&archive_path, &bytes).unwrap();

            let _ = archive::read_members(File::open(&archive_path).unwrap(), format);
            let loc = ArchiveLocation {
                source: archive_path.clone(),
                inner: Vec::new(),
            };
            let _ = archive::list_folder(&loc, ListOptions::default());
            let _ = archive::extract(&archive_path, None, &dest, None, &OpContext::default());
            if plant_link {
                let _ = fs::remove_file(dest.join("pre"));
            }
            assert_contained(outer.path(), &archive_path, &dest, &canary);
        },
    )
    .id("fuzz-archive-adversarial-containment")
    .seed(SEED_ARCHIVE_ADVERSARIAL)
    .runs(ARCHIVE_RUNS)
    .failure_dir("none")
    .check();
}

fn gen_name() -> Gen<String> {
    let composed = gens::vec(gens::usize_range(0..=NAME_PIECES.len() - 1), 1..=6).map(|picks| {
        picks
            .into_iter()
            .map(|i| NAME_PIECES[i])
            .collect::<String>()
    });
    let big_num =
        gens::tuple((gens::u8_range(0..=5), gens::string().max_len(12))).map(|(zeros, tail)| {
            format!(
                "{}999999999999999999999999999999{tail}",
                "0".repeat(usize::from(zeros))
            )
        });
    gens::frequency([
        (5, composed),
        (3, gens::string().max_len(40).map(|s| s.replace('\0', ""))),
        (1, big_num),
    ])
}

fn gen_time() -> Gen<Option<SystemTime>> {
    let extreme = gens::usize_range(0..=EXTREME_SECS.len() - 1)
        .map(|i| system_time_from_unix(EXTREME_SECS[i]));
    let random = gens::tuple((
        gens::i64_range(-2_208_988_800..=4_102_444_800),
        gens::u32_range(0..=999_999_999),
    ))
    .map(|(secs, nanos)| {
        system_time_from_unix(secs)
            .and_then(|t| t.checked_add(Duration::from_nanos(u64::from(nanos))))
    });
    gens::frequency([(2, gens::constant(None)), (4, extreme), (4, random)])
}

#[derive(Clone, Debug)]
struct EntrySpec {
    name: String,
    raw_extra: Option<Vec<u8>>,
    dir: bool,
    symlink: bool,
    link_folder: bool,
    size: u64,
    folder_size: Option<u64>,
    folder_items: Option<u64>,
    modified: Option<SystemTime>,
    accessed: Option<SystemTime>,
    created: Option<SystemTime>,
    mode: u32,
    uid: u32,
    gid: u32,
    hidden: bool,
}

fn gen_entry_spec() -> Gen<EntrySpec> {
    let size = gens::one_of([
        gens::constant(0u64),
        gens::constant(1u64),
        gens::constant(u64::MAX - 1),
        gens::constant(u64::MAX),
        gens::u64_range(0..=1_000_000),
    ]);
    let opt_count = gens::option(gens::one_of([
        gens::constant(0u64),
        gens::constant(1u64),
        gens::constant(u64::MAX - 1),
        gens::u64_range(0..=500),
    ]));
    let raw_extra = gens::option(gens::vec(gens::u8_range(128..=255), 1..=4));
    gens::tuple((
        gens::tuple((
            gen_name(),
            raw_extra,
            gens::bool(),
            gens::bool(),
            gens::bool(),
        )),
        gens::tuple((size, opt_count.clone(), opt_count)),
        gens::tuple((gen_time(), gen_time(), gen_time())),
        gens::tuple((
            gens::u32_range(0..=0o7777),
            gens::u32_range(0..=4),
            gens::u32_range(0..=4),
            gens::bool(),
        )),
    ))
    .map(
        |(
            (name, raw_extra, dir, symlink, link_folder),
            (size, folder_size, folder_items),
            (modified, accessed, created),
            (mode, uid, gid, hidden),
        )| EntrySpec {
            name,
            raw_extra,
            dir,
            symlink,
            link_folder,
            size,
            folder_size,
            folder_items,
            modified,
            accessed,
            created,
            mode,
            uid,
            gid,
            hidden,
        },
    )
}

fn build_entry(spec: &EntrySpec, index: usize) -> Entry {
    let mut entry = Entry::from_archive(
        Path::new("/z"),
        &[format!("p{}", index % 3)],
        spec.name.clone(),
        spec.dir,
        spec.size,
        spec.modified,
        index,
    );
    if let Some(extra) = &spec.raw_extra {
        let mut raw = spec.name.as_bytes().to_vec();
        raw.extend_from_slice(extra);
        entry.rename(OsStr::from_bytes(&raw));
    }
    if spec.symlink {
        entry.kind = EntryKind::Symlink;
        entry.link_state = if spec.link_folder {
            LinkState::Folder
        } else {
            LinkState::File
        };
    }
    entry.accessed = spec.accessed;
    entry.created = spec.created;
    entry.mode = spec.mode;
    entry.uid = spec.uid;
    entry.gid = spec.gid;
    entry.hidden = spec.hidden;
    entry.set_folder(spec.folder_size, spec.folder_items);
    entry
}

#[test]
fn entry_comparators_and_order_form_a_total_order() {
    let sort_gen = gens::tuple((
        gens::usize_range(0..=SORT_KEYS.len() - 1),
        gens::bool(),
        gens::bool(),
        gens::bool(),
    ))
    .map(|(k, descending, directories_first, hidden_last)| Sort {
        key: SORT_KEYS[k],
        descending,
        directories_first,
        hidden_last,
    });
    property(
        (gens::vec(gen_entry_spec(), 3..=12), sort_gen),
        |_, (specs, sort)| {
            let entries: Vec<Entry> = specs
                .iter()
                .enumerate()
                .map(|(i, spec)| build_entry(spec, i))
                .collect();

            for a in &entries {
                prop_assert_eq!(natural_cmp(&a.name, &a.name), Ordering::Equal);
                prop_assert_eq!(entry::compare(a, a, sort), Ordering::Equal);
            }
            for i in 0..entries.len() {
                for j in 0..entries.len() {
                    let ab = entry::compare(&entries[i], &entries[j], sort);
                    let ba = entry::compare(&entries[j], &entries[i], sort);
                    prop_assert_eq!(ab, ba.reverse(), "antisymmetry failed for {sort:?}");
                    let nab = natural_cmp(&entries[i].name, &entries[j].name);
                    let nba = natural_cmp(&entries[j].name, &entries[i].name);
                    prop_assert_eq!(nab, nba.reverse());
                }
            }
            let sample_len = entries.len().min(6);
            for i in 0..sample_len {
                for j in 0..sample_len {
                    for k in 0..sample_len {
                        let ab = entry::compare(&entries[i], &entries[j], sort);
                        let bc = entry::compare(&entries[j], &entries[k], sort);
                        let ac = entry::compare(&entries[i], &entries[k], sort);
                        if ab != Ordering::Greater && bc != Ordering::Greater {
                            prop_assert_ne!(
                                ac,
                                Ordering::Greater,
                                "transitivity failed for {sort:?}"
                            );
                            if ab == Ordering::Less || bc == Ordering::Less {
                                prop_assert_eq!(
                                    ac,
                                    Ordering::Less,
                                    "strict transitivity failed for {sort:?}"
                                );
                            }
                        }
                    }
                }
            }

            let chosen: Vec<usize> = (0..entries.len()).collect();
            let sorted = order::order(&entries, chosen.clone(), sort);
            prop_assert_eq!(sorted.len(), entries.len());
            let mut perm = sorted.clone();
            perm.sort_unstable();
            prop_assert_eq!(perm, chosen);
            for pair in sorted.windows(2) {
                if sort.key != SortKey::Location {
                    prop_assert_ne!(
                        entry::compare(&entries[pair[0]], &entries[pair[1]], sort),
                        Ordering::Greater,
                        "order disagreed with compare for {sort:?}"
                    );
                }
            }
        },
    )
    .id("fuzz-entry-order-total-order")
    .seed(SEED_SORT_TOTAL)
    .runs(SORT_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn arrange_grouping_and_formatting_handle_extreme_entries() {
    let sort_gen = gens::tuple((
        gens::usize_range(0..=SORT_KEYS.len() - 1),
        gens::bool(),
        gens::bool(),
        gens::bool(),
    ))
    .map(|(k, descending, directories_first, hidden_last)| Sort {
        key: SORT_KEYS[k],
        descending,
        directories_first,
        hidden_last,
    });
    let group_gen = gens::usize_range(0..=GROUP_KEYS.len() - 1).map(|i| GROUP_KEYS[i]);
    let filter_gen = gens::option(gens::string().max_len(8));
    property(
        (
            gens::vec(gen_entry_spec(), 0..=16),
            sort_gen,
            group_gen,
            filter_gen,
            gens::bool(),
        ),
        |_, (specs, sort, group, filter, ranked)| {
            let now = Local::now();
            let entries: Vec<Entry> = specs
                .iter()
                .enumerate()
                .map(|(i, spec)| build_entry(spec, i))
                .collect();
            for e in &entries {
                let _ = format_size(e.size);
                let _ = date_group(e.modified, now);
                let _ = relative_time(e.modified, now);
                for fmt in [DateFormat::Iso, DateFormat::Friendly, DateFormat::Relative] {
                    for clk in [TimeFormat::H24, TimeFormat::H12] {
                        let _ = format_time(e.modified, fmt, clk);
                    }
                }
            }
            let entries: Entries = entries.into();
            let shown = Arrange {
                filter,
                sort,
                group,
                ranked,
            }
            .apply(&entries);
            let mut nth = 0;
            for (row, item) in shown.rows.iter().enumerate() {
                prop_assert_eq!(shown.headers_before(row), row - nth);
                if let Row::Entry(i) = item {
                    prop_assert_eq!(shown.row_of(*i), Some(row));
                    prop_assert_eq!(shown.nth_entry_row(nth), Some(row));
                    nth += 1;
                }
            }
            prop_assert_eq!(nth, shown.order.len());
            prop_assert_eq!(shown.nth_entry_row(nth), None);
            let covered: usize = shown
                .sections()
                .map(|(header, rows)| usize::from(header.is_some()) + rows.len())
                .sum();
            prop_assert_eq!(covered, shown.rows.len());
        },
    )
    .id("fuzz-arrange-and-format-extreme")
    .seed(SEED_ARRANGE)
    .runs(SORT_RUNS)
    .failure_dir("none")
    .check();
}

fn sample_images() -> Vec<(&'static str, Vec<u8>)> {
    let mut img = RgbaImage::new(4, 4);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = image::Rgba([(x * 60) as u8, (y * 60) as u8, 128, 255]);
    }
    let dyn_rgba = DynamicImage::ImageRgba8(img);
    let dyn_rgb = DynamicImage::ImageRgb8(dyn_rgba.to_rgb8());
    let formats = [
        ("sample.png", ImageFormat::Png, true),
        ("sample.jpg", ImageFormat::Jpeg, false),
        ("sample.gif", ImageFormat::Gif, true),
        ("sample.bmp", ImageFormat::Bmp, true),
        ("sample.webp", ImageFormat::WebP, true),
        ("sample.ico", ImageFormat::Ico, true),
        ("sample.tiff", ImageFormat::Tiff, true),
    ];
    let mut out = Vec::new();
    for (name, fmt, alpha) in formats {
        let mut buf = Cursor::new(Vec::new());
        let src = if alpha { &dyn_rgba } else { &dyn_rgb };
        if src.write_to(&mut buf, fmt).is_ok() {
            out.push((name, buf.into_inner()));
        }
    }
    out
}

#[test]
fn damaged_and_arbitrary_images_never_panic_or_exceed_bounds() {
    let samples = sample_images();
    assert!(!samples.is_empty());
    let sample_idx = gens::usize_range(0..=samples.len() - 1);
    let mode = gens::one_of([
        gens::constant(0u8),
        gens::constant(1u8),
        gens::constant(2u8),
    ]);
    let max_px = gens::constant_from([1u32, 4, 16, 64, 256]);
    property(
        (
            sample_idx,
            mode,
            gens::vec(ByteEdit::arbitrary(), 1..=4),
            gens::bytes_len(0..=512),
            max_px,
            gens::bool(),
        ),
        |_, (idx, mode, edits, raw, max_px, animate)| {
            let (name, valid) = &samples[idx];
            let payload = match mode {
                0 => valid.clone(),
                1 => mutate(valid, &edits),
                _ => raw,
            };
            let decoded = worker::decode_builtin(&payload, max_px, animate);
            if mode == 0 {
                let rgba = decoded.unwrap();
                prop_assert!(rgba.width >= 1 && rgba.width <= max_px);
                prop_assert!(rgba.height >= 1 && rgba.height <= max_px);
                prop_assert_eq!(rgba.pixels.len(), rgba.frame_bytes() * rgba.frame_count());
                let dir = tempfile::tempdir().unwrap();
                let out_png = dir.path().join("out.png");
                thumbnails::write_rgba(rgba.clone(), &out_png).unwrap();
                let back = worker::decode_image(&out_png, max_px).unwrap();
                prop_assert_eq!((back.width, back.height), (rgba.width, rgba.height));
            } else if let Ok(rgba) = decoded {
                prop_assert!(rgba.width >= 1 && rgba.width <= max_px);
                prop_assert!(rgba.height >= 1 && rgba.height <= max_px);
                prop_assert_eq!(rgba.pixels.len(), rgba.frame_bytes() * rgba.frame_count());
            }

            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join(name);
            fs::write(&src, &payload).unwrap();
            let _ = worker::image_size(&src);
            let out = dir.path().join("settled.png");
            let _ = thumbnails::settle(&src, &out, max_px);
            prop_assert!(!src.exists());
        },
    )
    .id("fuzz-worker-and-thumbnails-images")
    .seed(SEED_MEDIA_DECODE)
    .runs(MEDIA_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn rgba_constructor_and_thumbnail_helpers_reject_invalid_inputs() {
    let dim = gens::one_of([
        gens::constant(0u32),
        gens::constant(1u32),
        gens::constant(64u32),
        gens::constant(u32::MAX),
        gens::u32_range(0..=1024),
    ]);
    property(
        (
            dim.clone(),
            dim.clone(),
            dim,
            gens::vec(u32::arbitrary(), 0..=4),
            gens::bytes_len(0..=128),
            gens::string().max_len(64),
        ),
        |_, (w, h, max_px, delays, bytes, exec)| {
            let _ = Rgba::animated(w, h, bytes.clone(), delays, max_px);
            let _ = thumbnails::decode_text_prefix(bytes);
            if let Some(argv) = thumbnails::thumbnailer_argv(
                &exec,
                "/tmp/in.png",
                "/tmp/out.png",
                "file:///tmp/in.png",
                256,
            ) {
                prop_assert!(!argv.is_empty());
                prop_assert!(!argv[0].is_empty());
                prop_assert!(!argv[0].starts_with('-'));
                prop_assert!(argv.iter().all(|a| !a.contains('\0')));
            }
        },
    )
    .id("fuzz-rgba-and-thumbnail-helpers")
    .seed(SEED_THUMBNAIL_HELPERS)
    .runs(SORT_RUNS)
    .failure_dir("none")
    .check();
}
