use std::ffi::OsString;
use std::fs;
use std::io::{BufWriter, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use gio::glib::{self, ChecksumType};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, Limits};

use crate::config::{ThumbnailPolicy, Thumbnails};
use crate::location::file_uri;
use crate::process::{self, PROBE_STDOUT_BYTES};
use crate::safe_fs;
use crate::worker::{self, Rgba};
use crate::xdg;

pub const NORMAL: u32 = 256;
pub const LARGE: u32 = 512;

pub const IMAGE_MAX_SIDE: u32 = 16_384;
pub const IMAGE_MAX_PIXELS: u64 = 100_000_000;
pub const IMAGE_MAX_ALLOC: u64 = 256 << 20;
pub const IMAGE_MAX_BYTES: u64 = 256 << 20;
pub const VIDEO_MAX_BYTES: u64 = 16 << 30;
pub const THUMBNAIL_MAX_BYTES: u64 = 16 << 20;
pub const THUMBNAILER_TIMEOUT: Duration = Duration::from_secs(15);
const WHOLE_FRAME: &str = "Tally::WholeFrame";
const WHOLE_FRAME_MARK: &str = "2";
const TOOL_STDOUT_BYTES: usize = 64 * 1024;
const THUMBNAILER_CONFIG_BYTES: usize = 64 * 1024;
const VIDEO_SEEK: &str = "00:00:01";
const PROBE_BYTES: &str = "10000000";
const JPEG_QUALITY: u8 = 90;
const FAIL_DIR: &str = "fail/tally";
const UTF16_SAMPLE: usize = 4096;
const UTF8_MARK: &[u8] = b"\xEF\xBB\xBF";
const LITTLE_UTF16_MARK: &[u8] = b"\xFF\xFE";
const BIG_UTF16_MARK: &[u8] = b"\xFE\xFF";
const WINDOWS_LETTERS_FROM: u8 = 0x80;
const WINDOWS_LETTERS: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
];
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const SANDBOX_DIR_PREFIX: &str = ".sandbox";
const SANDBOX_INPUT: &str = "/tmp/input";
const SANDBOX_OUT_DIR: &str = "/tmp/out";
const SANDBOX_OUTPUT_STEM: &str = "/tmp/out/thumb";
const SANDBOX_OUTPUT: &str = "/tmp/out/thumb.png";
const SANDBOX_OUTPUT_NAME: &str = "thumb.png";
const SANDBOX_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/run/current-system/sw/bin";
const SANDBOX_HOME: &str = "/tmp";
const SANDBOX_LOCALE: &str = "C";
const SANDBOX_READ_ONLY: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/nix/store",
    "/run/current-system",
    "/etc/ld.so.cache",
    "/etc/fonts",
    "/var/cache/fontconfig",
    "/etc/alternatives",
];
const SANDBOX_PROGRAMS: &[&str] = &["bwrap", "/usr/bin/bwrap", "/bin/bwrap"];
const INPUT_EXT_MAX: usize = 8;
const STALE_AFTER: Duration = Duration::from_secs(3600);
const AUDIO_EXT: &[&str] = &[
    "aac", "ac3", "aif", "aifc", "aiff", "amr", "ape", "au", "awb", "dsf", "dts", "eac3", "flac",
    "m4a", "m4b", "mka", "mp2", "mp3", "mp4a", "mpc", "mpga", "mpp", "oga", "ogg", "opus", "rf64",
    "snd", "spx", "tta", "voc", "wav", "weba", "wma", "wv",
];
const BUILTIN_IMAGE_MIMES: &[&str] = &[
    "image/apng",
    "image/avif",
    "image/bmp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/jpeg",
    "image/jxl",
    "image/png",
    "image/qoi",
    "image/svg+xml",
    "image/svg+xml-compressed",
    "image/tga",
    "image/tiff",
    "image/vnd.microsoft.icon",
    "image/vnd.radiance",
    "image/webp",
    "image/x-bmp",
    "image/x-exr",
    "image/x-hdr",
    "image/x-ico",
    "image/x-icon",
    "image/x-ms-bmp",
    "image/x-targa",
    "image/x-tga",
];

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub mime: String,
    pub format: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration: Option<f64>,
    pub codec: Option<String>,
    pub pages: Option<u32>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub bitrate: Option<u64>,
}

pub fn thumbnails_root() -> PathBuf {
    xdg::cache_home().join("thumbnails")
}

pub fn cache_path(uri: &str, large: bool) -> PathBuf {
    thumbnails_root()
        .join(if large { "x-large" } else { "large" })
        .join(cache_name(uri))
}

fn fail_path(uri: &str) -> PathBuf {
    thumbnails_root().join(FAIL_DIR).join(cache_name(uri))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Made,
    Rejected,
    Unavailable,
    Interrupted,
}

impl Outcome {
    fn combine(self, other: Self) -> Self {
        if self == Self::Made || other == Self::Made {
            return Self::Made;
        }
        if self == Self::Interrupted || other == Self::Interrupted {
            return Self::Interrupted;
        }
        if self == Self::Rejected || other == Self::Rejected {
            return Self::Rejected;
        }
        Self::Unavailable
    }
}

const IMAGE_DECODE_FAILURES: &[&str] = &[
    "reading the image header",
    "decoding the image",
    "the image is too large to preview",
    "the decoded image has the wrong size",
];

fn image_failure_is_permanent(error: &anyhow::Error) -> bool {
    if error.chain().any(|cause| cause.is::<image::ImageError>()) {
        return true;
    }
    let text = format!("{error:#}");
    IMAGE_DECODE_FAILURES.iter().any(|marker| {
        text == *marker
            || text.starts_with(&format!("{marker}:"))
            || text.contains(&format!(": {marker}"))
    })
}

fn image_failure_is_unsupported(error: &anyhow::Error) -> bool {
    if error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<image::ImageError>(),
            Some(image::ImageError::Unsupported(_))
        )
    }) {
        return true;
    }
    let text = format!("{error:#}");
    text.contains("Unsupported") || text.contains("format could not be determined")
}

fn write_fail_marker(source: &Source, path: &Path) -> Result<()> {
    let marker = fail_path(&source.uri);
    if let Some(parent) = marker.parent() {
        safe_fs::ensure_real_dir(parent)?;
    }
    source.write(Rgba::new(1, 1, vec![0; 4], 1)?, &marker, path)
}

fn clear_fail_marker(source: &Source) {
    let _ = fs::remove_file(fail_path(&source.uri));
}

fn cache_name(uri: &str) -> String {
    let digest =
        glib::compute_checksum_for_data(ChecksumType::Md5, uri.as_bytes()).unwrap_or_default();
    format!("{digest}.png")
}

#[derive(PartialEq)]
struct Source {
    uri: String,
    mtime: i64,
    nanos: i64,
    size: u64,
    inode: u64,
}

impl Source {
    fn read(path: &Path) -> Result<Self> {
        let meta = safe_fs::open_regular(path)?.metadata()?;
        Ok(Self {
            uri: file_uri(path),
            mtime: meta.mtime(),
            nanos: meta.mtime_nsec(),
            size: meta.len(),
            inode: meta.ino(),
        })
    }

    fn valid(&self, cache: &Path) -> bool {
        let Ok(info) = thumbnail_info(cache) else {
            return false;
        };
        let field = |key: &str| {
            info.uncompressed_latin1_text
                .iter()
                .find(|t| t.keyword == key)
                .map(|t| t.text.as_str())
        };
        field("Thumb::URI") == Some(self.uri.as_str())
            && field("Thumb::MTime").and_then(|t| t.parse().ok()) == Some(self.mtime)
            && field("Thumb::Size").is_none_or(|t| t.parse().ok() == Some(self.size))
            && field("Tally::Nsec").is_none_or(|t| t.parse().ok() == Some(self.nanos))
            && field("Tally::Inode").is_none_or(|t| t.parse().ok() == Some(self.inode))
    }

    fn write(&self, rgba: Rgba, out: &Path, path: &Path) -> Result<()> {
        let frame = rgba.into_first_frame();
        safe_fs::write_atomic(out, |file| {
            let mut encoder = png::Encoder::new(file, frame.width, frame.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            for (key, value) in [
                ("Thumb::URI", self.uri.clone()),
                ("Thumb::MTime", self.mtime.to_string()),
                ("Thumb::Size", self.size.to_string()),
                ("Tally::Nsec", self.nanos.to_string()),
                ("Tally::Inode", self.inode.to_string()),
                ("Software", "Tally".to_string()),
                (WHOLE_FRAME, WHOLE_FRAME_MARK.to_string()),
            ] {
                encoder.add_text_chunk(key.into(), value)?;
            }
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&frame.pixels)?;
            writer.finish()?;
            anyhow::ensure!(
                *self == Self::read(path)?,
                "file changed during thumbnail generation"
            );
            Ok(())
        })
    }

    fn settle(&self, temp: &Path, out: &Path, size: u32, path: &Path) -> bool {
        settle_with(temp, size, |rgba| self.write(rgba, out, path))
    }
}

fn open_cache_file(path: &Path) -> Result<fs::File> {
    anyhow::ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "invalid thumbnail"
    );
    let file = safe_fs::open_regular(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.len() <= THUMBNAIL_MAX_BYTES,
        "invalid thumbnail"
    );
    Ok(file)
}

fn thumbnail_info(path: &Path) -> Result<png::Info<'static>> {
    let decoder = png::Decoder::new(std::io::BufReader::new(open_cache_file(path)?));
    Ok(decoder.read_info()?.info().clone())
}

pub fn is_audio(path: &Path, mime: &str) -> bool {
    mime.starts_with("audio/")
        || !mime.starts_with("text/")
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    AUDIO_EXT
                        .iter()
                        .any(|known| ext.eq_ignore_ascii_case(known))
                })
}

fn has_film_strip(cache: &Path) -> bool {
    thumbnail_info(cache).is_ok_and(|info| {
        let field = |key: &str| {
            let mut texts = info.uncompressed_latin1_text.iter();
            texts.find(|t| t.keyword == key).map(|t| t.text.as_str())
        };
        field("Tally::Inode").is_some() && field(WHOLE_FRAME) != Some(WHOLE_FRAME_MARK)
    })
}

fn eligible_mime(path: &Path, settings: &Thumbnails, local: bool) -> Option<String> {
    if settings.policy == ThumbnailPolicy::Never
        || (settings.policy == ThumbnailPolicy::Local && !local)
    {
        return None;
    }
    let meta = path.metadata().ok()?;
    if !meta.is_file() || !settings.allows(meta.len()) {
        return None;
    }
    let mime = crate::xdg::detect_mime(path);
    let eligible = (mime.starts_with("image/") && meta.len() <= IMAGE_MAX_BYTES)
        || (is_audio(path, &mime) && meta.len() <= VIDEO_MAX_BYTES)
        || (settings.show_video && mime.starts_with("video/") && meta.len() <= VIDEO_MAX_BYTES)
        || (settings.show_pdf && mime == "application/pdf");
    eligible.then_some(mime)
}

pub fn can_thumbnail(path: &Path, policy: ThumbnailPolicy, max_mib: u64, local: bool) -> bool {
    eligible_mime(
        path,
        &Thumbnails {
            policy,
            max_file_mib: max_mib,
            ..Default::default()
        },
        local,
    )
    .is_some()
}

pub fn thumbnail(
    path: &Path,
    large: bool,
    policy: ThumbnailPolicy,
    max_mib: u64,
    local: bool,
) -> Result<Option<PathBuf>> {
    thumbnail_with_settings(
        path,
        large,
        &Thumbnails {
            policy,
            max_file_mib: max_mib,
            ..Default::default()
        },
        local,
    )
}

pub fn thumbnail_with_settings(
    path: &Path,
    large: bool,
    settings: &Thumbnails,
    local: bool,
) -> Result<Option<PathBuf>> {
    if path.starts_with(thumbnails_root()) {
        return Ok(None);
    }
    let Some(mime) = eligible_mime(path, settings, local) else {
        return Ok(None);
    };
    let source = Source::read(path)?;
    let hit = cache_path(&source.uri, large);
    let audio = is_audio(path, &mime);
    let video = !audio && mime.starts_with("video/");
    if source.valid(&hit) && !(video && has_film_strip(&hit)) {
        clear_fail_marker(&source);
        return Ok(Some(hit));
    }
    if source.valid(&fail_path(&source.uri)) {
        return Ok(None);
    }
    let size = if large { LARGE } else { NORMAL };
    let out = prepare_output(path, large)?;
    let sandbox = Sandbox::detect();
    let mut outcome = Outcome::Unavailable;
    if video {
        outcome = video_attempt(sandbox.as_ref(), path, size, &out, &source)?;
        if outcome == Outcome::Made {
            clear_fail_marker(&source);
            return Ok(Some(out));
        }
    }
    if mime.starts_with("image/") {
        return generate_image_or_thumbnailer(sandbox.as_ref(), path, &mime, size, &out, &source);
    }
    let tool_outcome = installed_thumbnailer_outcome(sandbox.as_ref(), path, size, &out, &source)?;
    outcome = outcome.combine(tool_outcome);
    if outcome == Outcome::Made {
        clear_fail_marker(&source);
        return Ok(Some(out));
    }
    if audio {
        let made = generate_cover(sandbox.as_ref(), path, size, &out, &source)?;
        if made || outcome == Outcome::Interrupted {
            clear_fail_marker(&source);
        }
        return Ok(made.then_some(out));
    }
    if mime == "application/pdf" {
        let pdf = pdf_attempt(sandbox.as_ref(), path, size, &out, &source)?;
        outcome = outcome.combine(pdf);
    }
    if outcome == Outcome::Made {
        clear_fail_marker(&source);
        return Ok(Some(out));
    }
    if outcome == Outcome::Rejected {
        write_fail_marker(&source, path)?;
    }
    Ok(None)
}

pub fn image_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(IMAGE_MAX_ALLOC);
    limits.max_image_width = Some(IMAGE_MAX_SIDE);
    limits.max_image_height = Some(IMAGE_MAX_SIDE);
    limits
}

fn prepare_output(path: &Path, large: bool) -> Result<PathBuf> {
    let out = cache_path(&file_uri(path), large);
    if let Some(parent) = out.parent() {
        safe_fs::ensure_real_dir(parent)?;
    }
    Ok(out)
}

pub fn write_rgba(rgba: Rgba, out: &Path) -> Result<()> {
    let jpeg = out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
    let rgba = rgba.into_first_frame();
    let image = image::RgbaImage::from_raw(rgba.width, rgba.height, rgba.pixels)
        .context("the decoded image has the wrong size")?;
    safe_fs::write_atomic(out, |file| {
        let mut writer = BufWriter::new(file);
        if jpeg {
            let rgb = DynamicImage::ImageRgba8(image).into_rgb8();
            JpegEncoder::new_with_quality(&mut writer, JPEG_QUALITY).encode_image(&rgb)?;
        } else {
            image.write_to(&mut writer, ImageFormat::Png)?;
        }
        writer.flush()?;
        Ok(())
    })
}

pub fn settle(temp: &Path, out: &Path, max_px: u32) -> bool {
    settle_with(temp, max_px, |rgba| write_rgba(rgba, out))
}

fn settle_with(temp: &Path, max_px: u32, write: impl FnOnce(Rgba) -> Result<()>) -> bool {
    let settled = fs::symlink_metadata(temp)
        .is_ok_and(|m| m.is_file() && m.len() <= THUMBNAIL_MAX_BYTES)
        && worker::decode_image(temp, max_px).and_then(write).is_ok();
    let _ = fs::remove_file(temp);
    settled
}

fn is_builtin_image_mime(mime: &str) -> bool {
    BUILTIN_IMAGE_MIMES.contains(&mime)
}

fn generate_image(path: &Path, size: u32, out: &Path, source: &Source) -> Result<bool> {
    let rgba = worker::decode_image(path, size)?;
    source.write(rgba, out, path)?;
    Ok(true)
}

fn generate_image_or_thumbnailer(
    sandbox: Option<&Sandbox>,
    path: &Path,
    mime: &str,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<Option<PathBuf>> {
    if is_builtin_image_mime(mime) {
        let error = match worker::decode_image(path, size) {
            Ok(rgba) => {
                source.write(rgba, out, path)?;
                clear_fail_marker(source);
                return Ok(Some(out.to_path_buf()));
            }
            Err(error) => error,
        };
        let permanent = image_failure_is_permanent(&error);
        let unsupported = image_failure_is_unsupported(&error);
        let fallback = installed_thumbnailer_outcome(sandbox, path, size, out, source)?;
        if fallback == Outcome::Made {
            clear_fail_marker(source);
            return Ok(Some(out.to_path_buf()));
        }
        if permanent
            && fallback != Outcome::Interrupted
            && !(unsupported && fallback == Outcome::Unavailable)
        {
            write_fail_marker(source, path)?;
        }
        return Err(error);
    }
    let fallback = installed_thumbnailer_outcome(sandbox, path, size, out, source)?;
    if fallback == Outcome::Made {
        clear_fail_marker(source);
        return Ok(Some(out.to_path_buf()));
    }
    let error = match generate_image(path, size, out, source) {
        Ok(true) => {
            clear_fail_marker(source);
            return Ok(Some(out.to_path_buf()));
        }
        Ok(false) => return Ok(None),
        Err(error) => error,
    };
    if image_failure_is_permanent(&error)
        && fallback != Outcome::Unavailable
        && fallback != Outcome::Interrupted
    {
        write_fail_marker(source, path)?;
    }
    Err(error)
}

fn video_attempt(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<Outcome> {
    let Some(sandbox) = sandbox else {
        return Ok(Outcome::Unavailable);
    };
    let input = sandbox_input(path);
    let mut attempts = Vec::new();
    if let Some(tool) = crate::xdg::which("ffmpegthumbnailer") {
        attempts.push(vec![
            tool.to_string_lossy().into_owned(),
            "-i".into(),
            input.clone(),
            "-o".into(),
            SANDBOX_OUTPUT.into(),
            "-s".into(),
            size.to_string(),
            "-q".into(),
            "8".into(),
        ]);
    }
    if let Some(tool) = crate::xdg::which("ffmpeg") {
        for seek in [VIDEO_SEEK, "0"] {
            attempts.push(ffmpeg_frame_argv(&tool, &input, size, Some(seek)));
        }
    }
    run_generator(sandbox, out, path, attempts, size, source)
}

#[cfg(test)]
fn generate_video(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<bool> {
    let outcome = video_attempt(sandbox, path, size, out, source)?;
    if outcome == Outcome::Rejected {
        write_fail_marker(source, path)?;
    }
    Ok(outcome == Outcome::Made)
}

fn ffmpeg_frame_argv(tool: &Path, input: &str, size: u32, seek: Option<&str>) -> Vec<String> {
    let mut argv = vec![tool.to_string_lossy().into_owned()];
    argv.extend(
        [
            "-nostdin",
            "-v",
            "quiet",
            "-xerror",
            "-n",
            "-protocol_whitelist",
            "file,pipe",
        ]
        .map(String::from),
    );
    if let Some(seek) = seek {
        argv.extend(["-ss".into(), seek.into()]);
    }
    argv.extend(["-i".into(), format!("file:{input}")]);
    if seek.is_none() {
        argv.extend(["-map".into(), "0:v:0".into()]);
    }
    argv.extend([
        "-frames:v".into(),
        "1".into(),
        "-vf".into(),
        format!("scale={size}:{size}:force_original_aspect_ratio=decrease"),
        SANDBOX_OUTPUT.into(),
    ]);
    argv
}

fn generate_cover(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<bool> {
    let (Some(sandbox), Some(tool)) = (sandbox, crate::xdg::which("ffmpeg")) else {
        return Ok(false);
    };
    let argv = ffmpeg_frame_argv(&tool, &sandbox_input(path), size, None);
    let work = sandbox_work(out)?;
    let ran = sandbox.run(&argv, path, &work);
    let published = matches!(&ran, Ok(Some(file)) if source.settle(file, out, size, path));
    let _ = fs::remove_dir_all(&work);
    if !published && ran.is_ok() {
        write_fail_marker(source, path)?;
    }
    Ok(published)
}

fn pdf_attempt(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<Outcome> {
    let Some(sandbox) = sandbox else {
        return Ok(Outcome::Unavailable);
    };
    let Some(tool) = crate::xdg::which("pdftoppm") else {
        return Ok(Outcome::Unavailable);
    };
    let argv = vec![
        tool.to_string_lossy().into_owned(),
        "-f".into(),
        "1".into(),
        "-l".into(),
        "1".into(),
        "-singlefile".into(),
        "-scale-to".into(),
        size.to_string(),
        "-png".into(),
        sandbox_input(path),
        SANDBOX_OUTPUT_STEM.into(),
    ];
    run_generator(sandbox, out, path, vec![argv], size, source)
}

#[cfg(test)]
fn generate_pdf(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<bool> {
    let outcome = pdf_attempt(sandbox, path, size, out, source)?;
    if outcome == Outcome::Rejected {
        write_fail_marker(source, path)?;
    }
    Ok(outcome == Outcome::Made)
}

fn expand_token(token: &str, input: &str, output: &str, uri: &str, size: u32) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('i') => out.push_str(input),
            Some('o') => out.push_str(output),
            Some('u') => out.push_str(uri),
            Some('s') => out.push_str(&size.to_string()),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

pub fn thumbnailer_argv(
    exec: &str,
    input: &str,
    output: &str,
    uri: &str,
    size: u32,
) -> Option<Vec<String>> {
    let tokens = xdg::command_words(exec)?;
    let argv: Vec<String> = tokens
        .iter()
        .map(|token| expand_token(token, input, output, uri, size))
        .collect();
    let program = argv.first()?;
    if program.is_empty() || program.starts_with('-') || argv.iter().any(|a| a.contains('\0')) {
        return None;
    }
    Some(argv)
}

fn sandbox_extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .filter(|e| e.len() <= INPUT_EXT_MAX && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "bin".into())
}

fn sandbox_input(path: &Path) -> String {
    format!("{SANDBOX_INPUT}.{}", sandbox_extension(path))
}

struct Sandbox {
    program: PathBuf,
}

impl Sandbox {
    fn detect() -> Option<Sandbox> {
        SANDBOX_PROGRAMS
            .iter()
            .find_map(|name| crate::xdg::which(name))
            .map(|program| Sandbox { program })
    }

    fn run(&self, argv: &[String], input: &Path, work: &Path) -> Result<Option<PathBuf>> {
        let produced = work.join(SANDBOX_OUTPUT_NAME);
        let _ = fs::remove_file(&produced);
        let mut command = sandbox_command(&self.program, argv, input, work);
        let ran = process::run_limited(&mut command, THUMBNAILER_TIMEOUT, TOOL_STDOUT_BYTES)?;
        if !ran.status.success() {
            if String::from_utf8_lossy(&ran.stderr)
                .lines()
                .any(|line| line.starts_with("bwrap:"))
            {
                anyhow::bail!("the sandbox could not run the tool");
            }
            return Ok(None);
        }
        let magic = safe_fs::read_prefix(&produced, PNG_SIGNATURE.len()).unwrap_or_default();
        Ok((magic == PNG_SIGNATURE).then_some(produced))
    }

    fn probe(&self, argv: &[String], input: &Path) -> Result<Output> {
        let mut command = sandbox_probe_command(&self.program, argv, input);
        process::run_limited(&mut command, THUMBNAILER_TIMEOUT, PROBE_STDOUT_BYTES)
    }
}

fn sandbox_base(bwrap: &Path, input: &Path) -> Command {
    let mut command = Command::new(bwrap);
    command
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--setenv",
            "PATH",
            SANDBOX_PATH,
            "--setenv",
            "HOME",
            SANDBOX_HOME,
            "--setenv",
            "TMPDIR",
            SANDBOX_HOME,
            "--setenv",
            "LANG",
            SANDBOX_LOCALE,
        ])
        .args(
            SANDBOX_READ_ONLY
                .iter()
                .flat_map(|p| ["--ro-bind-try", *p, *p]),
        )
        .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
        .arg("--ro-bind")
        .arg(process::path_arg(input))
        .arg(sandbox_input(input));
    command
}

pub fn sandbox_command(bwrap: &Path, argv: &[String], input: &Path, out_dir: &Path) -> Command {
    let mut command = sandbox_base(bwrap, input);
    command
        .arg("--bind")
        .arg(out_dir)
        .arg(SANDBOX_OUT_DIR)
        .args(argv);
    command
}

fn sandbox_probe_command(bwrap: &Path, argv: &[String], input: &Path) -> Command {
    let mut command = sandbox_base(bwrap, input);
    command.args(argv);
    command
}

fn run_thumbnailer_in(
    sandbox: &Sandbox,
    exec: &str,
    input: &Path,
    size: u32,
    work: &Path,
) -> Result<Option<PathBuf>> {
    let input_arg = sandbox_input(input);
    let uri = format!("file://{input_arg}");
    let Some(argv) = thumbnailer_argv(exec, &input_arg, SANDBOX_OUTPUT, &uri, size) else {
        return Ok(None);
    };
    sandbox.run(&argv, input, work)
}

pub fn run_thumbnailer(
    bwrap: &Path,
    exec: &str,
    input: &Path,
    size: u32,
    out_dir: &Path,
) -> Result<Option<PathBuf>> {
    let sandbox = Sandbox {
        program: bwrap.to_path_buf(),
    };
    run_thumbnailer_in(&sandbox, exec, input, size, out_dir)
}

fn sandbox_work(out: &Path) -> Result<PathBuf> {
    let root = out
        .parent()
        .and_then(Path::parent)
        .context("the thumbnail cache has no root folder")?;
    safe_fs::create_private_dir(root, SANDBOX_DIR_PREFIX)
        .context("the sandbox folder could not be created")
}

fn run_generator(
    sandbox: &Sandbox,
    out: &Path,
    input: &Path,
    attempts: Vec<Vec<String>>,
    size: u32,
    source: &Source,
) -> Result<Outcome> {
    if attempts.is_empty() {
        return Ok(Outcome::Unavailable);
    }
    let work = sandbox_work(out)?;
    let mut produced = None;
    let mut outcome = Outcome::Unavailable;
    for argv in attempts {
        match sandbox.run(&argv, input, &work) {
            Ok(Some(file)) => {
                produced = Some(file);
                break;
            }
            Ok(None) => outcome = outcome.combine(Outcome::Rejected),
            Err(_) => {
                outcome = outcome.combine(Outcome::Interrupted);
                break;
            }
        }
    }
    let had_output = produced.is_some();
    let published = produced.is_some_and(|file| source.settle(&file, out, size, input));
    let _ = fs::remove_dir_all(&work);
    if published {
        Ok(Outcome::Made)
    } else if had_output {
        Ok(outcome.combine(Outcome::Interrupted))
    } else {
        Ok(outcome)
    }
}

fn thumbnailer_exec(text: &str, mime: &str) -> Option<String> {
    let mut exec = None;
    let mut try_exec = None;
    let mut hidden = false;
    let mut handles = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Exec=") {
            exec = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("TryExec=") {
            try_exec = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Hidden=") {
            hidden |= value.trim().eq_ignore_ascii_case("true");
        } else if let Some(value) = line.strip_prefix("MimeType=") {
            handles |= value.split(';').any(|m| m.trim() == mime);
        }
    }
    if hidden || !handles {
        return None;
    }
    if let Some(try_exec) = try_exec.filter(|name| !name.is_empty())
        && crate::xdg::which(&try_exec).is_none()
    {
        return None;
    }
    exec.filter(|exec| !exec.is_empty())
}

fn thumbnailer_program(exec: &str) -> Option<String> {
    let words = xdg::command_words(exec)?;
    let program = words.first()?;
    (!program.is_empty() && !program.starts_with('-')).then(|| program.clone())
}

fn installed_thumbnailer_outcome(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<Outcome> {
    let Some(sandbox) = sandbox else {
        return Ok(Outcome::Unavailable);
    };
    let mime = crate::xdg::detect_mime(path);
    let mut outcome = Outcome::Unavailable;
    for config in thumbnailer_configs().iter() {
        let Some(exec) = thumbnailer_exec(config, &mime) else {
            continue;
        };
        let Some(program) = thumbnailer_program(&exec) else {
            continue;
        };
        if crate::xdg::which(&program).is_none() {
            continue;
        }
        let work = sandbox_work(out)?;
        let produced = run_thumbnailer_in(sandbox, &exec, path, size, &work);
        let current = match &produced {
            Err(_) => Outcome::Interrupted,
            Ok(None) => Outcome::Rejected,
            Ok(Some(file)) => {
                if source.settle(file, out, size, path) {
                    Outcome::Made
                } else if Source::read(path).ok().as_ref() != Some(source) {
                    Outcome::Interrupted
                } else {
                    Outcome::Rejected
                }
            }
        };
        let _ = fs::remove_dir_all(&work);
        outcome = outcome.combine(current);
        if outcome == Outcome::Made {
            return Ok(Outcome::Made);
        }
    }
    Ok(outcome)
}

#[cfg(test)]
fn installed_thumbnailer(
    sandbox: Option<&Sandbox>,
    path: &Path,
    size: u32,
    out: &Path,
    source: &Source,
) -> Result<Option<PathBuf>> {
    let outcome = installed_thumbnailer_outcome(sandbox, path, size, out, source)?;
    Ok((outcome == Outcome::Made).then(|| out.to_path_buf()))
}

type Stamps = Vec<(PathBuf, Option<SystemTime>)>;

fn thumbnailer_configs() -> Arc<[String]> {
    static READ: Mutex<Option<(Stamps, Arc<[String]>)>> = Mutex::new(None);
    let stamps: Stamps = std::iter::once(crate::xdg::data_home())
        .chain(crate::xdg::data_dirs().iter().cloned())
        .map(|dir| dir.join("thumbnailers"))
        .map(|dir| {
            let modified = fs::metadata(&dir).and_then(|m| m.modified()).ok();
            (dir, modified)
        })
        .collect();
    let mut read = READ.lock().unwrap_or_else(|held| held.into_inner());
    if let Some((seen, configs)) = &*read
        && *seen == stamps
    {
        return configs.clone();
    }
    let configs: Arc<[String]> = read_thumbnailers(&stamps).into();
    *read = Some((stamps, configs.clone()));
    configs
}

fn read_thumbnailers(dirs: &Stamps) -> Vec<String> {
    let mut seen: Vec<OsString> = Vec::new();
    let mut texts = Vec::new();
    for (dir, _) in dirs {
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        let mut configs: Vec<PathBuf> = read
            .flatten()
            .map(|entry| entry.path())
            .filter(|config| config.extension().and_then(|e| e.to_str()) == Some("thumbnailer"))
            .collect();
        configs.sort();
        for config in configs {
            let name = config.file_name().unwrap_or_default().to_owned();
            if seen.contains(&name) {
                continue;
            }
            seen.push(name);
            if let Ok(bytes) = safe_fs::read_prefix(&config, THUMBNAILER_CONFIG_BYTES) {
                texts.push(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }
    texts
}

pub struct TextPreview {
    pub text: String,
    pub cut: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Unicode {
    Eight,
    LittleSixteen,
    BigSixteen,
}

impl Unicode {
    fn marked(bytes: &[u8]) -> Option<(Self, usize)> {
        [
            (Self::Eight, UTF8_MARK),
            (Self::LittleSixteen, LITTLE_UTF16_MARK),
            (Self::BigSixteen, BIG_UTF16_MARK),
        ]
        .into_iter()
        .find(|(_, mark)| bytes.starts_with(mark))
        .map(|(unicode, mark)| (unicode, mark.len()))
    }
}

fn windows_letter(byte: u8) -> char {
    byte.checked_sub(WINDOWS_LETTERS_FROM)
        .and_then(|at| WINDOWS_LETTERS.get(usize::from(at)))
        .copied()
        .unwrap_or(char::from(byte))
}

fn unmarked_utf16(bytes: &[u8]) -> Option<Unicode> {
    let sample = &bytes[..bytes.len().min(UTF16_SAMPLE) & !1];
    let pairs = sample.len() / 2;
    let zeros = |at: usize| {
        sample
            .iter()
            .skip(at)
            .step_by(2)
            .filter(|b| **b == 0)
            .count()
    };
    let (first, second) = (zeros(0), zeros(1));
    let mostly = |count: usize| pairs > 0 && count * 3 > pairs;
    let rare = |count: usize| count * 50 < pairs;
    if mostly(second) && rare(first) {
        Some(Unicode::LittleSixteen)
    } else if mostly(first) && rare(second) {
        Some(Unicode::BigSixteen)
    } else {
        None
    }
}

pub fn decode_text_prefix(mut bytes: Vec<u8>, cut: bool) -> String {
    let marked = Unicode::marked(&bytes);
    let encoding = marked
        .map(|(encoding, _)| encoding)
        .or_else(|| unmarked_utf16(&bytes));
    let start = marked.map_or(0, |(_, length)| length);
    if let Some(encoding) = encoding.filter(|encoding| *encoding != Unicode::Eight) {
        let mut body = &bytes[start..];
        if cut {
            body = &body[..body.len() & !1];
        }
        return match encoding {
            Unicode::BigSixteen => String::from_utf16be_lossy(body),
            _ => String::from_utf16le_lossy(body),
        };
    }
    bytes.drain(..start);
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if cut && error.utf8_error().error_len().is_none() => {
            let whole = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(whole);
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Err(error) if marked.is_some() || error.as_bytes().contains(&0) => {
            String::from_utf8_lossy(error.as_bytes()).into_owned()
        }
        Err(error) => error
            .as_bytes()
            .iter()
            .copied()
            .map(windows_letter)
            .collect(),
    }
}

pub fn read_text_preview(path: &Path, max_bytes: usize) -> Result<TextPreview> {
    let mut bytes = safe_fs::read_prefix(path, max_bytes.saturating_add(1))?;
    let cut = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Ok(TextPreview {
        text: decode_text_prefix(bytes, cut),
        cut,
    })
}

pub fn media_info(path: &Path) -> MediaInfo {
    let mime = crate::xdg::detect_mime(path);
    let mut info = MediaInfo {
        mime: mime.clone(),
        ..MediaInfo::default()
    };
    if !fs::metadata(path).is_ok_and(|found| found.is_file()) {
        return info;
    }
    if mime.starts_with("image/") {
        if let Ok((w, h)) = worker::image_size(path) {
            info.width = Some(w);
            info.height = Some(h);
        }
        info.format = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_uppercase());
    } else if mime == "application/pdf" {
        info.pages = pdf_pages(Sandbox::detect().as_ref(), path);
        info.format = Some("PDF".into());
    } else if mime.starts_with("video/") || is_audio(path, &mime) {
        ffprobe(Sandbox::detect().as_ref(), path, &mut info);
    }
    info
}

fn pdf_pages(sandbox: Option<&Sandbox>, path: &Path) -> Option<u32> {
    let sandbox = sandbox?;
    let tool = crate::xdg::which("pdfinfo")?;
    let argv = vec![tool.to_string_lossy().into_owned(), sandbox_input(path)];
    let output = sandbox.probe(&argv, path).ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("Pages:") {
            return value.trim().parse().ok();
        }
    }
    None
}

fn ffprobe(sandbox: Option<&Sandbox>, path: &Path, info: &mut MediaInfo) {
    let Some(sandbox) = sandbox else {
        return;
    };
    let Some(tool) = crate::xdg::which("ffprobe") else {
        return;
    };
    let argv = vec![
        tool.to_string_lossy().into_owned(),
        "-v".into(),
        "quiet".into(),
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        "-probesize".into(),
        PROBE_BYTES.into(),
        "-analyzeduration".into(),
        PROBE_BYTES.into(),
        "-print_format".into(),
        "json".into(),
        "-show_format".into(),
        "-show_streams".into(),
        "-i".into(),
        format!("file:{}", sandbox_input(path)),
    ];
    let Ok(output) = sandbox.probe(&argv, path) else {
        return;
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return;
    };
    if let Some(format) = json.get("format") {
        info.format = format
            .get("format_long_name")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        info.duration = format
            .get("duration")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok());
        info.bitrate = format
            .get("bit_rate")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok());
        info.title = format
            .get("tags")
            .and_then(|t| t.get("title"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        info.artist = format
            .get("tags")
            .and_then(|t| t.get("artist"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
    }
    if let Some(streams) = json.get("streams").and_then(|v| v.as_array()) {
        for stream in streams {
            let kind = stream
                .get("codec_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if kind == "video" && info.width.is_none() {
                info.width = stream
                    .get("width")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                info.height = stream
                    .get("height")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                info.codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
            } else if kind == "audio" && info.codec.is_none() {
                info.codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
            }
        }
    }
}

fn own_thumbnail(entry: &fs::DirEntry) -> bool {
    entry.path().extension().is_some_and(|e| e == "png")
        && thumbnail_info(&entry.path()).is_ok_and(|i| {
            i.uncompressed_latin1_text
                .iter()
                .any(|t| t.keyword == "Software" && t.text == "Tally")
        })
}

fn leftover(entry: &fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if name.starts_with(SANDBOX_DIR_PREFIX) {
        return true;
    }
    name.starts_with('.') && name.ends_with(".png")
}

fn prune_leftovers(dir: &Path) -> usize {
    let Ok(read) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in read.flatten().filter(leftover) {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age >= STALE_AFTER);
        if !stale {
            continue;
        }
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        let gone = if is_dir {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if gone.is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn clear_cache() -> Result<usize> {
    let root = thumbnails_root();
    let mut removed = 0;
    for dir in [
        root.clone(),
        root.join("large"),
        root.join("x-large"),
        root.join(FAIL_DIR),
    ] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten().filter(own_thumbnail) {
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        removed += prune_leftovers(&dir);
    }
    Ok(removed)
}

pub fn cache_size() -> u64 {
    let root = thumbnails_root();
    let mut total = 0;
    for dir in [root.join("large"), root.join("x-large")] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten().filter(own_thumbnail) {
            if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

pub fn is_recent(modified: Option<SystemTime>, days: u64) -> bool {
    modified.is_some_and(|t| {
        SystemTime::now()
            .duration_since(t)
            .map(|d| d.as_secs() < days * 86_400)
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(path: &Path, width: u32, height: u32) {
        image::RgbImage::new(width, height).save(path).unwrap();
    }

    #[test]
    fn thumbnail_freshness_uses_source_metadata_and_uri() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x #ü");
        let out = dir.path().join("thumb.png");
        fs::write(&path, b"before").unwrap();
        let source = Source::read(&path).unwrap();
        let pixel = || Rgba::new(1, 1, vec![0; 4], 1).unwrap();
        source.write(pixel(), &out, &path).unwrap();
        assert!(source.valid(&out));
        fs::write(&path, b"after").unwrap();
        assert!(!Source::read(&path).unwrap().valid(&out));
        assert!(source.write(pixel(), &out, &path).is_err());
        assert!(source.valid(&out));
    }

    #[test]
    fn sound_files_report_their_length_and_codec() {
        let tools = ["bwrap", "ffprobe"].map(crate::xdg::which);
        if tools.iter().any(Option::is_none) {
            return;
        }
        let rate = 8000u32;
        let samples = vec![128u8; rate as usize * 2];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        wav.extend_from_slice(&samples);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        fs::write(&path, wav).unwrap();
        let info = media_info(&path);
        assert_eq!(info.duration, Some(2.0), "{info:?}");
        assert!(info.format.is_some());
    }

    #[test]
    fn filenames_never_become_extra_arguments() {
        let hostile = "a b; rm -rf ~ $(id) '--evil'.png";
        let argv = thumbnailer_argv(
            "thumb --size %s -i %i -o %o --uri=%u",
            hostile,
            "/o.png",
            hostile,
            256,
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "thumb",
                "--size",
                "256",
                "-i",
                hostile,
                "-o",
                "/o.png",
                &format!("--uri={hostile}")
            ]
        );
    }

    #[test]
    fn programs_cannot_be_options_or_empty() {
        assert!(thumbnailer_argv("-x %i", "/i", "/o", "u", 1).is_none());
        assert!(thumbnailer_argv("", "/i", "/o", "u", 1).is_none());
        assert!(thumbnailer_argv("'unterminated", "/i", "/o", "u", 1).is_none());
    }

    #[test]
    fn text_cut_mid_character_stays_text() {
        let text = "héllo wörld";
        for cut in 0..text.len() {
            let decoded = decode_text_prefix(text.as_bytes()[..cut].to_vec(), true);
            assert!(text.starts_with(&decoded), "{decoded:?}");
            assert!(!decoded.contains('\u{fffd}'));
        }
    }

    #[test]
    fn text_in_older_encodings_reads_correctly() {
        let words = "café – “déjà”";
        let wide = |mark: &[u8], bytes: fn(u16) -> [u8; 2]| {
            let mut out = mark.to_vec();
            out.extend(words.encode_utf16().flat_map(bytes));
            out
        };
        let western = b"caf\xe9 \x96 \x93d\xe9j\xe0\x94".to_vec();
        for (name, file) in [
            ("utf-8", [&b"\xef\xbb\xbf"[..], words.as_bytes()].concat()),
            ("utf-16 le", wide(b"\xff\xfe", u16::to_le_bytes)),
            ("utf-16 be", wide(b"\xfe\xff", u16::to_be_bytes)),
            ("western", western),
        ] {
            assert_eq!(decode_text_prefix(file, false), words, "{name}");
        }
        let unmarked: Vec<u8> = "plain words"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_text_prefix(unmarked, false), "plain words");
    }

    #[test]
    fn text_previews_read_only_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        fs::write(&file, "é".repeat(100_000)).unwrap();
        let preview = read_text_preview(&file, 1001).unwrap();
        assert_eq!(preview.text.chars().count(), 500);
        assert!(preview.cut);
        assert!(!read_text_preview(&file, 200_000).unwrap().cut);
    }

    #[test]
    fn text_previews_refuse_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.txt");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_text_preview(&fifo, 1024).is_err());
    }

    #[test]
    fn oversized_images_are_rejected_from_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let wide = dir.path().join("wide.png");
        write_png(&wide, IMAGE_MAX_SIDE + 1, 1);
        assert!(worker::decode_image(&wide, LARGE).is_err());
    }

    #[test]
    fn tool_output_is_redrawn_before_it_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(".temp.png");
        write_png(&temp, 1024, 512);
        let out = dir.path().join("thumb.png");
        assert!(settle(&temp, &out, NORMAL));
        assert!(!temp.exists());
        assert_eq!(image::image_dimensions(&out).unwrap(), (256, 128));
        fs::write(&temp, "not an image").unwrap();
        let rejected = dir.path().join("rejected.jpg");
        assert!(!settle(&temp, &rejected, NORMAL));
        assert!(!rejected.exists() && !temp.exists());
    }

    fn sandbox() -> Option<Sandbox> {
        let sandbox = Sandbox::detect()?;
        let dir = tempfile::tempdir().ok()?;
        let input = dir.path().join("probe.txt");
        fs::write(&input, "x").ok()?;
        let tool = ["/usr/bin/true", "/bin/true"]
            .into_iter()
            .find(|path| Path::new(path).is_file())?;
        let argv = vec![tool.to_string()];
        matches!(sandbox.run(&argv, &input, dir.path()), Ok(None)).then_some(sandbox)
    }

    fn sandbox_output(sandbox: &Sandbox, argv: &[String], input: &Path, work: &Path) -> Output {
        let mut command = sandbox_command(&sandbox.program, argv, input, work);
        process::run_limited(&mut command, THUMBNAILER_TIMEOUT, TOOL_STDOUT_BYTES).unwrap()
    }

    fn cache_out(dir: &Path) -> PathBuf {
        let sub = dir.join("large");
        fs::create_dir_all(&sub).unwrap();
        sub.join("thumb.png")
    }

    fn assert_no_leftovers(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(SANDBOX_DIR_PREFIX), "leftover {name}");
            assert!(!name.starts_with('.'), "leftover {name}");
        }
    }

    fn minimal_pdf() -> Vec<u8> {
        let content = b"0 0 1 rg\n0 0 100 100 re\nf\n";
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << >> >>"
                .to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", content.len()).into_bytes(),
                content.to_vec(),
                b"endstream".to_vec(),
            ]
            .concat(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            pdf.extend_from_slice(object);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let start = pdf.len();
        pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n").as_bytes(),
        );
        pdf
    }

    fn set_times(path: &Path, secs: i64, nanos: i64) {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: nanos as libc::c_long,
            },
        ];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) },
            0
        );
    }

    #[test]
    fn replaced_files_with_restored_timestamps_are_still_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same.bin");
        fs::write(&path, b"aaaa").unwrap();
        let out = dir.path().join("thumb.png");
        let source = Source::read(&path).unwrap();
        source
            .write(Rgba::new(1, 1, vec![0; 4], 1).unwrap(), &out, &path)
            .unwrap();
        assert!(source.valid(&out));
        let replacement = dir.path().join("replacement.bin");
        fs::write(&replacement, b"bbbb").unwrap();
        set_times(&replacement, source.mtime, source.nanos);
        fs::rename(&replacement, &path).unwrap();
        let replaced = Source::read(&path).unwrap();
        assert_eq!(replaced.mtime, source.mtime);
        assert_eq!(replaced.nanos, source.nanos);
        assert_eq!(replaced.size, source.size);
        assert_ne!(replaced.inode, source.inode);
        assert!(!replaced.valid(&out));
    }

    #[test]
    fn cache_hits_are_rejected_when_the_cache_is_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.bin");
        fs::write(&path, b"x").unwrap();
        let real = dir.path().join("real.png");
        let link = dir.path().join("link.png");
        let source = Source::read(&path).unwrap();
        source
            .write(Rgba::new(1, 1, vec![0; 4], 1).unwrap(), &real, &path)
            .unwrap();
        assert!(source.valid(&real));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(!source.valid(&link));
    }

    #[test]
    fn thumbnailer_entries_can_be_disabled_or_unavailable() {
        let entry = "Exec=/usr/bin/cp %i %o\nMimeType=image/png;\n";
        assert_eq!(
            thumbnailer_exec(entry, "image/png").as_deref(),
            Some("/usr/bin/cp %i %o")
        );
        assert!(thumbnailer_exec(entry, "image/jpeg").is_none());
        let hidden = "Exec=/usr/bin/cp %i %o\nHidden=true\nMimeType=image/png;\n";
        assert!(thumbnailer_exec(hidden, "image/png").is_none());
        let absent = "Exec=/usr/bin/cp %i %o\nTryExec=tally-missing-tool\nMimeType=image/png;\n";
        assert!(thumbnailer_exec(absent, "image/png").is_none());
        let present = "Exec=/usr/bin/cp %i %o\nTryExec=cp\nMimeType=image/png;image/jpeg;\n";
        assert_eq!(
            thumbnailer_exec(present, "image/jpeg").as_deref(),
            Some("/usr/bin/cp %i %o")
        );
    }

    #[test]
    fn video_and_pdf_switches_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("file.pdf");
        let video = dir.path().join("clip.mp4");
        fs::write(&pdf, minimal_pdf()).unwrap();
        fs::write(&video, b"\0\0\0\x18ftypmp42").unwrap();
        let mut options = Thumbnails {
            show_pdf: false,
            ..Default::default()
        };
        assert!(eligible_mime(&video, &options, true).is_some());
        assert!(
            thumbnail_with_settings(&pdf, false, &options, true)
                .unwrap()
                .is_none()
        );
        options.show_video = false;
        options.show_pdf = true;
        assert!(eligible_mime(&pdf, &options, true).is_some());
        assert!(
            thumbnail_with_settings(&video, false, &options, true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_disable_policy_stops_every_generator() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("page.pdf");
        fs::write(&pdf, minimal_pdf()).unwrap();
        assert!(!can_thumbnail(&pdf, ThumbnailPolicy::Never, 64, true));
        assert_eq!(
            thumbnail(&pdf, false, ThumbnailPolicy::Never, 64, true).unwrap(),
            None
        );
        assert!(!cache_path(&file_uri(&pdf), false).exists());
        let image = dir.path().join("picture.png");
        write_png(&image, 8, 8);
        assert!(!can_thumbnail(&image, ThumbnailPolicy::Local, 64, false));
        assert!(!can_thumbnail(&pdf, ThumbnailPolicy::Local, 64, false));
        assert!(can_thumbnail(&image, ThumbnailPolicy::All, 64, false));
        assert!(can_thumbnail(&image, ThumbnailPolicy::Local, 64, true));
        assert!(can_thumbnail(&pdf, ThumbnailPolicy::Local, 64, true));
    }

    #[test]
    fn generators_refuse_to_run_without_a_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("page.pdf");
        fs::write(&pdf, minimal_pdf()).unwrap();
        let clip = dir.path().join("clip.avi");
        fs::write(&clip, b"not a real clip").unwrap();
        let out = cache_out(dir.path());
        let source = Source::read(&pdf).unwrap();
        assert!(!generate_pdf(None, &pdf, NORMAL, &out, &source).unwrap());
        let source = Source::read(&clip).unwrap();
        assert!(!generate_video(None, &clip, NORMAL, &out, &source).unwrap());
        assert!(
            installed_thumbnailer(None, &pdf, NORMAL, &out, &source)
                .unwrap()
                .is_none()
        );
        assert!(!out.exists());
        assert_eq!(fs::read_dir(out.parent().unwrap()).unwrap().count(), 0);
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn sandbox_hides_the_users_files() {
        let Some(sandbox) = sandbox() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.txt");
        fs::write(&input, "x").unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let env = ["/usr/bin/env", "/bin/env"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .unwrap();
        let output = sandbox_output(&sandbox, &[env.to_string()], &input, &work);
        assert!(output.status.success());
        let environment = String::from_utf8_lossy(&output.stdout);
        assert!(environment.lines().any(|line| line == "HOME=/tmp"));
        assert!(!environment.contains(dir.path().to_str().unwrap()));
        if let Some(home) = std::env::var_os("HOME").filter(|home| home != "/") {
            assert!(!environment.contains(home.to_string_lossy().as_ref()));
        }
        let test = ["/usr/bin/test", "/bin/test"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .unwrap();
        let cat = ["/usr/bin/cat", "/bin/cat"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .unwrap();
        let net = sandbox_output(
            &sandbox,
            &[cat.to_string(), "/proc/net/dev".into()],
            &input,
            &work,
        );
        assert!(net.status.success());
        let net = String::from_utf8_lossy(&net.stdout).into_owned();
        for name in ["eth", "wlan", "enp", "enx", "docker"] {
            assert!(!net.contains(name), "{net}");
        }
        let visible = sandbox_output(
            &sandbox,
            &[test.to_string(), "-e".into(), sandbox_input(&input)],
            &input,
            &work,
        );
        assert!(visible.status.success());
        for hidden in [
            dir.path().to_string_lossy().into_owned(),
            input.to_string_lossy().into_owned(),
        ] {
            let probe = sandbox_output(
                &sandbox,
                &[test.to_string(), "-e".into(), hidden],
                &input,
                &work,
            );
            assert!(!probe.status.success());
        }
    }

    #[test]
    fn installed_thumbnailers_run_inside_the_sandbox() {
        let Some(sandbox) = sandbox() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in put; $(x).png");
        write_png(&input, 8, 8);
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let copied =
            run_thumbnailer(&sandbox.program, "/usr/bin/cp %i %o", &input, NORMAL, &work).unwrap();
        assert_eq!(copied, Some(work.join("thumb.png")));
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, "secret").unwrap();
        let stolen = dir.path().join("stolen.txt");
        let exec = format!("/usr/bin/cp {} {}", secret.display(), stolen.display());
        let _ = run_thumbnailer(&sandbox.program, &exec, &input, NORMAL, &work);
        assert!(!stolen.exists());
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn thumbnailers_that_write_other_files_are_ignored() {
        let Some(sandbox) = sandbox() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.txt");
        fs::write(&input, "not a png").unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let result = run_thumbnailer(&sandbox.program, "/usr/bin/cp %i %o", &input, NORMAL, &work);
        assert!(!matches!(result, Ok(Some(_))));
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn pdf_thumbnails_are_rendered_inside_the_sandbox() {
        let Some(sandbox) = sandbox() else { return };
        if crate::xdg::which("pdftoppm").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.pdf");
        fs::write(&path, minimal_pdf()).unwrap();
        let source = Source::read(&path).unwrap();
        let out = cache_out(dir.path());
        assert!(generate_pdf(Some(&sandbox), &path, NORMAL, &out, &source).unwrap());
        assert_eq!(image::image_dimensions(&out).unwrap(), (NORMAL, NORMAL));
        assert!(source.valid(&out));
        assert_eq!(pdf_pages(Some(&sandbox), &path), Some(1));
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn sandbox_binds_fontconfig_cache_optionally() {
        let command = sandbox_command(
            Path::new("/usr/bin/bwrap"),
            &["/usr/bin/true".into()],
            Path::new("/tmp/in.pdf"),
            Path::new("/tmp/out"),
        );
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        let bound = args.windows(3).any(|w| {
            w[0] == "--ro-bind-try"
                && w[1] == "/var/cache/fontconfig"
                && w[2] == "/var/cache/fontconfig"
        });
        assert!(bound, "missing fontconfig cache bind in {args:?}");
    }

    #[test]
    fn video_thumbnails_stay_inside_the_box_and_the_sandbox() {
        let Some(sandbox) = sandbox() else { return };
        let Some(ffmpeg) = crate::xdg::which("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("portrait.avi");
        let made = Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=240x320:d=2",
                "-c:v",
                "mpeg4",
                "-f",
                "avi",
            ])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(made.success());
        let source = Source::read(&clip).unwrap();
        let out = cache_out(dir.path());
        assert!(generate_video(Some(&sandbox), &clip, NORMAL, &out, &source).unwrap());
        let (width, height) = image::image_dimensions(&out).unwrap();
        assert_eq!(width.max(height), NORMAL);
        assert!(height > width);
        assert!(source.valid(&out) && !has_film_strip(&out));
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn broken_media_leaves_no_temporary_files() {
        let Some(sandbox) = sandbox() else { return };
        if crate::xdg::which("ffmpeg").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.mp4");
        fs::write(&path, b"definitely not a video").unwrap();
        let source = Source::read(&path).unwrap();
        let out = cache_out(dir.path());
        assert!(!generate_video(Some(&sandbox), &path, NORMAL, &out, &source).unwrap());
        assert!(!out.exists());
        assert_no_leftovers(dir.path());
    }

    fn marker_for(path: &Path) -> PathBuf {
        fail_path(&Source::read(path).unwrap().uri)
    }

    #[test]
    fn broken_image_failure_is_marked_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.png");
        fs::write(&path, b"\x89PNG\r\n\x1a\nnot-a-valid-png").unwrap();
        let first = thumbnail_with_settings(&path, false, &Thumbnails::default(), true);
        assert!(first.is_err());
        let marker = marker_for(&path);
        assert!(marker.exists());
        assert!(Source::read(&path).unwrap().valid(&marker));
        let second = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert_eq!(second, None);
        write_png(&path, 8, 8);
        assert!(!Source::read(&path).unwrap().valid(&marker));
        let fixed = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert!(fixed.is_some());
        assert!(!marker.exists());
    }

    #[test]
    fn broken_pdf_failure_is_marked_until_the_file_changes() {
        if sandbox().is_none() || crate::xdg::which("pdftoppm").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.pdf");
        fs::write(&path, b"%PDF-1.4\nnot a real pdf\n").unwrap();
        let first = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert_eq!(first, None);
        let marker = marker_for(&path);
        assert!(marker.exists());
        assert!(Source::read(&path).unwrap().valid(&marker));
        let second = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert_eq!(second, None);
        fs::write(&path, minimal_pdf()).unwrap();
        assert!(!Source::read(&path).unwrap().valid(&marker));
        let fixed = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert!(fixed.is_some());
        assert!(!marker.exists());
    }

    #[test]
    fn broken_video_failure_is_marked() {
        if sandbox().is_none()
            || (crate::xdg::which("ffmpeg").is_none()
                && crate::xdg::which("ffmpegthumbnailer").is_none())
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.mp4");
        fs::write(&path, b"definitely not a video").unwrap();
        let first = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert_eq!(first, None);
        let marker = marker_for(&path);
        assert!(marker.exists());
        assert!(Source::read(&path).unwrap().valid(&marker));
        let second = thumbnail_with_settings(&path, false, &Thumbnails::default(), true).unwrap();
        assert_eq!(second, None);
    }

    #[test]
    fn missing_tools_and_unstartable_sandboxes_leave_no_failure_marker() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("page.pdf");
        fs::write(&pdf, b"%PDF-1.4\nnot a real pdf\n").unwrap();
        let source = Source::read(&pdf).unwrap();
        let out = cache_out(dir.path());
        assert!(!generate_pdf(None, &pdf, NORMAL, &out, &source).unwrap());
        let missing = Sandbox {
            program: dir.path().join("no-such-bwrap"),
        };
        assert!(!generate_pdf(Some(&missing), &pdf, NORMAL, &out, &source).unwrap());
        assert!(!fail_path(&source.uri).exists());
        let clip = dir.path().join("broken.mp4");
        fs::write(&clip, b"definitely not a video").unwrap();
        let source = Source::read(&clip).unwrap();
        assert!(!generate_video(None, &clip, NORMAL, &out, &source).unwrap());
        assert!(!fail_path(&source.uri).exists());
    }

    #[test]
    fn timed_out_tools_leave_no_failure_marker() {
        if crate::xdg::which("pdftoppm").is_none() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow-bwrap");
        fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o700)).unwrap();
        let sandbox = Sandbox { program: slow };
        let pdf = dir.path().join("page.pdf");
        fs::write(&pdf, b"%PDF-1.4\nnot a real pdf\n").unwrap();
        let source = Source::read(&pdf).unwrap();
        let out = cache_out(dir.path());
        assert!(!generate_pdf(Some(&sandbox), &pdf, NORMAL, &out, &source).unwrap());
        assert!(!fail_path(&source.uri).exists());
    }

    #[test]
    fn unreadable_files_leave_no_failure_marker() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.png");
        write_png(&path, 8, 8);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let result = thumbnail_with_settings(&path, false, &Thumbnails::default(), true);
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        assert!(result.is_err());
        assert!(!fail_path(&file_uri(&path)).exists());
    }
}
