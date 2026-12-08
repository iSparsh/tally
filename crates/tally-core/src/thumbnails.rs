use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context, Result};
use image::ImageReader;

use crate::config::ThumbnailPolicy;
use crate::location::file_uri;

pub const NORMAL: u32 = 256;
pub const LARGE: u32 = 512;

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
    let cache_meta = cache.metadata().ok()?;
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
    let mime = crate::xdg::detect_mime(path);
    if mime.starts_with("image/") {
        return meta.len() <= max_mib.saturating_mul(1024 * 1024);
    }
    if mime.starts_with("video/") || mime == "application/pdf" {
        return meta.len() <= max_mib.saturating_mul(1024 * 1024) || mime.starts_with("video/");
    }
    false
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

fn generate_image(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let image = reader.decode().context("decoding the image")?;
    let size = if large { LARGE } else { NORMAL };
    let thumb = image.thumbnail(size, size);
    let uri = file_uri(path);
    let out = cache_path(&uri, large);
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    thumb.save(&out)?;
    Ok(Some(out))
}

fn generate_video(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let uri = file_uri(path);
    let out = cache_path(&uri, large);
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    let size = if large { LARGE } else { NORMAL };
    if let Some(tool) = crate::xdg::which("ffmpegthumbnailer") {
        let status = Command::new(tool)
            .args(["-i"])
            .arg(path)
            .args(["-o"])
            .arg(&out)
            .args(["-s", &size.to_string(), "-q", "8", "-f"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() && out.exists() {
            return Ok(Some(out));
        }
    }
    if let Some(tool) = crate::xdg::which("ffmpeg") {
        let status = Command::new(tool)
            .args(["-v", "quiet", "-ss", "00:00:01", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-vf", &format!("scale={size}:-2")])
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() && out.exists() {
            return Ok(Some(out));
        }
    }
    Ok(None)
}

fn generate_pdf(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let Some(tool) = crate::xdg::which("pdftoppm") else {
        return Ok(None);
    };
    let uri = file_uri(path);
    let out = cache_path(&uri, large);
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    let prefix = out.with_extension("");
    let size = if large { LARGE } else { NORMAL };
    let status = Command::new(tool)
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
        .arg(path)
        .arg(&prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    let generated = prefix.with_extension("png");
    if status.success() && generated.exists() {
        if generated != out {
            fs::rename(&generated, &out)?;
        }
        return Ok(Some(out));
    }
    Ok(None)
}

fn installed_thumbnailer(path: &Path, large: bool) -> Result<Option<PathBuf>> {
    let mime = crate::xdg::detect_mime(path);
    let mut dirs = vec![crate::xdg::data_home().join("thumbnailers")];
    dirs.extend(
        crate::xdg::data_dirs()
            .iter()
            .map(|d| d.join("thumbnailers")),
    );
    for dir in dirs {
        let Ok(read) = fs::read_dir(dir) else {
            continue;
        };
        for entry in read.flatten() {
            let config = entry.path();
            if config.extension().and_then(|e| e.to_str()) != Some("thumbnailer") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&config) else {
                continue;
            };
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
            if !handles {
                continue;
            }
            let Some(exec) = exec else { continue };
            let uri = file_uri(path);
            let out = cache_path(&uri, large);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            let dir = out
                .parent()
                .unwrap_or_else(|| Path::new("/tmp"))
                .to_path_buf();
            let expanded = exec
                .replace("%i", &path.to_string_lossy())
                .replace("%o", &out.to_string_lossy())
                .replace("%s", &(if large { LARGE } else { NORMAL }).to_string())
                .replace("%u", &uri);
            let Some(parts) = shlex::split(&expanded) else {
                continue;
            };
            let Some((program, args)) = parts.split_first() else {
                continue;
            };
            let status = Command::new(program)
                .args(args)
                .current_dir(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.map(|s| s.success()).unwrap_or(false) && out.exists() {
                return Ok(Some(out));
            }
        }
    }
    Ok(None)
}

pub fn read_text_preview(path: &Path, max_bytes: usize) -> Result<String> {
    let bytes = fs::read(path)?;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    Ok(String::from_utf8_lossy(slice).into_owned())
}

pub fn media_info(path: &Path) -> MediaInfo {
    let mime = crate::xdg::detect_mime(path);
    let mut info = MediaInfo {
        mime: mime.clone(),
        ..MediaInfo::default()
    };
    if mime.starts_with("image/") {
        if let Ok(reader) = ImageReader::open(path) {
            if let Ok(reader) = reader.with_guessed_format() {
                if let Ok((w, h)) = reader.into_dimensions() {
                    info.width = Some(w);
                    info.height = Some(h);
                }
            }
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
    let output = Command::new(tool)
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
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
    let output = Command::new(tool)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output();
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
