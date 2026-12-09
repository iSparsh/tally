use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, Limits};

use crate::config::ThumbnailPolicy;
use crate::location::file_uri;
use crate::process::{self, PROBE_STDOUT_BYTES};
use crate::safe_fs;
use crate::worker::{self, Rgba};

pub const NORMAL: u32 = 256;
pub const LARGE: u32 = 512;

pub const IMAGE_MAX_SIDE: u32 = 16_384;
pub const IMAGE_MAX_PIXELS: u64 = 100_000_000;
pub const IMAGE_MAX_ALLOC: u64 = 256 << 20;
pub const IMAGE_MAX_BYTES: u64 = 256 << 20;
pub const VIDEO_MAX_BYTES: u64 = 16 << 30;
pub const THUMBNAIL_MAX_BYTES: u64 = 16 << 20;
pub const THUMBNAILER_TIMEOUT: Duration = Duration::from_secs(15);
const TOOL_STDOUT_BYTES: usize = 64 * 1024;
const THUMBNAILER_CONFIG_BYTES: usize = 64 * 1024;
const VIDEO_SEEK: &str = "00:00:01";
const PROBE_BYTES: &str = "10000000";
const JPEG_QUALITY: u8 = 90;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const SANDBOX_DIR_PREFIX: &str = ".sandbox";
const SANDBOX_INPUT: &str = "/tmp/input";
const SANDBOX_OUT_DIR: &str = "/tmp/out";
const SANDBOX_OUTPUT: &str = "/tmp/out/thumb.png";
const SANDBOX_OUTPUT_NAME: &str = "thumb.png";
const SANDBOX_PATH: &str = "/usr/bin:/bin";
const SANDBOX_READ_ONLY: &[&str] = &[
    "/lib",
    "/lib64",
    "/bin",
    "/sbin",
    "/etc/ld.so.cache",
    "/etc/fonts",
    "/etc/alternatives",
];
const INPUT_EXT_MAX: usize = 8;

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
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache"))
        .join("thumbnails")
}

pub fn cache_path(uri: &str, large: bool) -> PathBuf {
    let digest = md5::compute(uri.as_bytes());
    thumbnails_root()
        .join(if large { "large" } else { "normal" })
        .join(format!("{digest:x}.png"))
}

pub fn cached(path: &Path, large: bool) -> Option<PathBuf> {
    let uri = file_uri(path);
    let cache = cache_path(&uri, large);
    let cache_meta = fs::symlink_metadata(&cache).ok()?;
    if !cache_meta.is_file() {
        return None;
    }
    let source_meta = path.metadata().ok()?;
    let source_mtime = source_meta.modified().ok()?;
    if cache_meta.modified().ok()? < source_mtime {
        return None;
    }
    Some(cache)
}

pub fn can_thumbnail(path: &Path, policy: ThumbnailPolicy, max_mib: u64, local: bool) -> bool {
    if policy == ThumbnailPolicy::Never {
        return false;
    }
    if policy == ThumbnailPolicy::Local && !local {
        return false;
    }
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let limit = max_mib.saturating_mul(1024 * 1024);
    let mime = crate::xdg::detect_mime(path);
    if mime.starts_with("image/") {
        return meta.len() <= limit.min(IMAGE_MAX_BYTES);
    }
    if mime.starts_with("video/") {
        return meta.len() <= VIDEO_MAX_BYTES;
    }
    mime == "application/pdf" && meta.len() <= limit
}

pub fn thumbnail(
    path: &Path,
    large: bool,
    policy: ThumbnailPolicy,
    max_mib: u64,
    local: bool,
) -> Result<Option<PathBuf>> {
    if !can_thumbnail(path, policy, max_mib, local) {
        return Ok(None);
    }
    if let Some(hit) = cached(path, large) {
        return Ok(Some(hit));
    }
    if let Some(hit) = installed_thumbnailer(path, large)? {
        return Ok(Some(hit));
    }
    let mime = crate::xdg::detect_mime(path);
    if mime.starts_with("image/") {
        generate_image(path, large)
    } else if mime == "application/pdf" {
        generate_pdf(path, large)
    } else if mime.starts_with("video/") {
        generate_video(path, large)
    } else {
        Ok(None)
    }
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
    let settled = fs::symlink_metadata(temp)
        .is_ok_and(|m| m.is_file() && m.len() <= THUMBNAIL_MAX_BYTES)
        && worker::decode_image(temp, max_px)
            .and_then(|rgba| write_rgba(rgba, out))
            .is_ok();
    let _ = fs::remove_file(temp);
    settled
}

fn generate_image(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let size = if large { LARGE } else { NORMAL };
    let rgba = worker::decode_image(path, size)?;
    let out = prepare_output(path, large)?;
    write_rgba(rgba, &out)?;
    Ok(Some(out))
}

fn generate_video(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let out = prepare_output(path, large)?;
    let size = if large { LARGE } else { NORMAL };
    let temp = safe_fs::temp_sibling(&out);
    if let Some(tool) = crate::xdg::which("ffmpegthumbnailer") {
        let mut command = Command::new(tool);
        command
            .arg("-i")
            .arg(process::path_arg(path))
            .arg("-o")
            .arg(&temp)
            .args(["-s", &size.to_string(), "-q", "8", "-f"]);
        let ran = process::run_limited(&mut command, process::TOOL_TIMEOUT, TOOL_STDOUT_BYTES);
        if ran.is_ok_and(|o| o.status.success()) && settle(&temp, &out, size) {
            return Ok(Some(out));
        }
        let _ = fs::remove_file(&temp);
    }
    if let Some(tool) = crate::xdg::which("ffmpeg") {
        let mut command = Command::new(tool);
        command
            .args([
                "-nostdin",
                "-v",
                "quiet",
                "-xerror",
                "-n",
                "-protocol_whitelist",
                "file,pipe",
                "-ss",
                VIDEO_SEEK,
                "-i",
            ])
            .arg(process::file_arg(path))
            .args(["-frames:v", "1", "-vf", &format!("scale={size}:-2")])
            .arg(&temp);
        let ran = process::run_limited(&mut command, process::TOOL_TIMEOUT, TOOL_STDOUT_BYTES);
        if ran.is_ok_and(|o| o.status.success()) && settle(&temp, &out, size) {
            return Ok(Some(out));
        }
        let _ = fs::remove_file(&temp);
    }
    Ok(None)
}

fn generate_pdf(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let Some(tool) = crate::xdg::which("pdftoppm") else {
        return Ok(None);
    };
    let out = prepare_output(path, large)?;
    let temp = safe_fs::temp_sibling(&out);
    let prefix = temp.with_extension("");
    let size = if large { LARGE } else { NORMAL };
    let mut command = Command::new(tool);
    command
        .args([
            "-f",
            "1",
            "-l",
            "1",
            "-singlefile",
            "-scale-to",
            &size.to_string(),
            "-png",
        ])
        .arg(process::path_arg(path))
        .arg(&prefix);
    let ran = process::run_limited(&mut command, process::TOOL_TIMEOUT, TOOL_STDOUT_BYTES);
    if ran.is_ok_and(|o| o.status.success()) && settle(&temp, &out, size) {
        return Ok(Some(out));
    }
    let _ = fs::remove_file(&temp);
    Ok(None)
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
    let tokens = shlex::split(exec)?;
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

pub fn sandbox_command(bwrap: &Path, argv: &[String], input: &Path, out_dir: &Path) -> Command {
    let ext = sandbox_extension(input);
    let mut command = Command::new(bwrap);
    command
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--setenv",
            "PATH",
            SANDBOX_PATH,
            "--ro-bind",
            "/usr",
            "/usr",
        ])
        .args(
            SANDBOX_READ_ONLY
                .iter()
                .flat_map(|p| ["--ro-bind-try", *p, *p]),
        )
        .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
        .arg("--ro-bind")
        .arg(process::path_arg(input))
        .arg(format!("{SANDBOX_INPUT}.{ext}"))
        .arg("--bind")
        .arg(out_dir)
        .arg(SANDBOX_OUT_DIR)
        .args(argv);
    command
}

pub fn run_thumbnailer(
    bwrap: &Path,
    exec: &str,
    input: &Path,
    size: u32,
    out_dir: &Path,
) -> Result<Option<PathBuf>> {
    let ext = sandbox_extension(input);
    let sandbox_input = format!("{SANDBOX_INPUT}.{ext}");
    let uri = format!("file://{sandbox_input}");
    let Some(argv) = thumbnailer_argv(exec, &sandbox_input, SANDBOX_OUTPUT, &uri, size) else {
        return Ok(None);
    };
    let mut command = sandbox_command(bwrap, &argv, input, out_dir);
    let output = process::run_limited(&mut command, THUMBNAILER_TIMEOUT, TOOL_STDOUT_BYTES)?;
    if !output.status.success() {
        return Ok(None);
    }
    let produced = out_dir.join(SANDBOX_OUTPUT_NAME);
    let head = safe_fs::read_prefix(&produced, PNG_SIGNATURE.len())?;
    Ok((head == PNG_SIGNATURE).then_some(produced))
}

fn installed_thumbnailer(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let Some(bwrap) = crate::xdg::which("bwrap") else {
        return Ok(None);
    };
    let mime = crate::xdg::detect_mime(path);
    let mut dirs = vec![crate::xdg::data_home().join("thumbnailers")];
    dirs.extend(
        crate::xdg::data_dirs()
            .iter()
            .map(|d| d.join("thumbnailers")),
    );
    let size = if large { LARGE } else { NORMAL };
    for dir in dirs {
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
            let config = entry.path();
            if config.extension().and_then(|e| e.to_str()) != Some("thumbnailer") {
                continue;
            }
            let Ok(bytes) = safe_fs::read_prefix(&config, THUMBNAILER_CONFIG_BYTES) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let mut exec = None;
            let mut handles = false;
            for line in text.lines() {
                let line = line.trim();
                if let Some(value) = line.strip_prefix("Exec=") {
                    exec = Some(value.to_string());
                } else if let Some(value) = line.strip_prefix("MimeType=") {
                    handles = value.split(';').any(|m| m == mime);
                }
            }
            let Some(exec) = exec.filter(|_| handles) else {
                continue;
            };
            let out = prepare_output(path, large)?;
            let Some(root) = out.parent().and_then(Path::parent) else {
                continue;
            };
            let work = safe_fs::create_private_dir(root, SANDBOX_DIR_PREFIX)?;
            let produced = run_thumbnailer(&bwrap, &exec, path, size, &work);
            let published = matches!(&produced, Ok(Some(file)) if settle(file, &out, size));
            let _ = fs::remove_dir_all(&work);
            if published {
                return Ok(Some(out));
            }
        }
    }
    Ok(None)
}

pub fn decode_text_prefix(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let cut = error.utf8_error().valid_up_to();
            let truncated = error.utf8_error().error_len().is_none();
            let mut bytes = error.into_bytes();
            if truncated {
                bytes.truncate(cut);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }
}

pub fn read_text_preview(path: &Path, max_bytes: usize) -> Result<String> {
    Ok(decode_text_prefix(safe_fs::read_prefix(path, max_bytes)?))
}

pub fn media_info(path: &Path) -> MediaInfo {
    let mime = crate::xdg::detect_mime(path);
    let mut info = MediaInfo {
        mime: mime.clone(),
        ..MediaInfo::default()
    };
    if mime.starts_with("image/") {
        if let Ok((w, h)) = worker::image_size(path) {
            info.width = Some(w);
            info.height = Some(h);
        }
        info.format = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_uppercase());
    } else if mime == "application/pdf" {
        info.pages = pdf_pages(path);
        info.format = Some("PDF".into());
    } else if mime.starts_with("video/") || mime.starts_with("audio/") {
        ffprobe(path, &mut info);
    }
    info
}

fn pdf_pages(path: &Path) -> Option<u32> {
    let tool = crate::xdg::which("pdfinfo")?;
    let mut command = Command::new(tool);
    command.arg(process::path_arg(path));
    let output =
        process::run_limited(&mut command, process::TOOL_TIMEOUT, PROBE_STDOUT_BYTES).ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("Pages:") {
            return value.trim().parse().ok();
        }
    }
    None
}

fn ffprobe(path: &Path, info: &mut MediaInfo) {
    let Some(tool) = crate::xdg::which("ffprobe") else {
        return;
    };
    let mut command = Command::new(tool);
    command
        .args([
            "-v",
            "quiet",
            "-nostdin",
            "-protocol_whitelist",
            "file,pipe",
            "-probesize",
            PROBE_BYTES,
            "-analyzeduration",
            PROBE_BYTES,
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-i",
        ])
        .arg(process::file_arg(path));
    let output = process::run_limited(&mut command, process::TOOL_TIMEOUT, PROBE_STDOUT_BYTES);
    let Ok(output) = output else { return };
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

pub fn clear_cache() -> Result<usize> {
    let root = thumbnails_root();
    let mut removed = 0;
    for dir in [root.join("normal"), root.join("large")] {
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

pub fn cache_size() -> u64 {
    let root = thumbnails_root();
    let mut total = 0;
    for dir in [root.join("normal"), root.join("large")] {
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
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
            let decoded = decode_text_prefix(text.as_bytes()[..cut].to_vec());
            assert!(text.starts_with(&decoded), "{decoded:?}");
            assert!(!decoded.contains('\u{fffd}'));
        }
        assert!(decode_text_prefix(vec![0xff, b'a']).contains('\u{fffd}'));
    }

    #[test]
    fn text_previews_read_only_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        fs::write(&file, "é".repeat(100_000)).unwrap();
        let preview = read_text_preview(&file, 1001).unwrap();
        assert_eq!(preview.chars().count(), 500);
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

    fn bwrap_usable() -> Option<PathBuf> {
        let bwrap = crate::xdg::which("bwrap")?;
        let dir = tempfile::tempdir().ok()?;
        let input = dir.path().join("probe.txt");
        fs::write(&input, "x").ok()?;
        let mut probe = sandbox_command(&bwrap, &["/usr/bin/true".into()], &input, dir.path());
        process::run_limited(&mut probe, Duration::from_secs(10), 1024)
            .ok()
            .filter(|o| o.status.success())
            .map(|_| bwrap)
    }

    #[test]
    fn installed_thumbnailers_run_inside_the_sandbox() {
        let Some(bwrap) = bwrap_usable() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in put; $(x).png");
        write_png(&input, 8, 8);
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let copied = run_thumbnailer(&bwrap, "/usr/bin/cp %i %o", &input, NORMAL, &work).unwrap();
        assert_eq!(copied, Some(work.join("thumb.png")));
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, "secret").unwrap();
        let stolen = dir.path().join("stolen.txt");
        let exec = format!("/usr/bin/cp {} {}", secret.display(), stolen.display());
        let _ = run_thumbnailer(&bwrap, &exec, &input, NORMAL, &work);
        assert!(!stolen.exists());
    }

    #[test]
    fn thumbnailers_that_write_other_files_are_ignored() {
        let Some(bwrap) = bwrap_usable() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.txt");
        fs::write(&input, "not a png").unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let result = run_thumbnailer(&bwrap, "/usr/bin/cp %i %o", &input, NORMAL, &work);
        assert!(!matches!(result, Ok(Some(_))));
    }
}
