#[path = "../../crates/tally-core/tests/own_home/mod.rs"]
mod own_home;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use tally_core::{archive, thumbnails, worker};

const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#08f"/></svg>"##;
const TEXT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="48"><text x="6" y="34" font-family="sans-serif" font-size="28" fill="#000">Hello</text></svg>"##;
const WORKER_CALLS: usize = 4;
const CONCURRENT_CALLERS: usize = 8;
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn helper() {
    worker::enable(env!("CARGO_BIN_EXE_tally"));
}

fn children() -> Vec<(i32, char)> {
    let parent = std::process::id() as i32;
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(at) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[at + 1..].split_whitespace();
        let Some(state) = fields.next().and_then(|text| text.chars().next()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|text| text.parse::<i32>().ok()) else {
            continue;
        };
        if ppid == parent {
            found.push((pid, state));
        }
    }
    found.sort_unstable();
    found
}

fn kill_children() {
    for (pid, state) in children() {
        if state != 'Z' {
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if children().iter().all(|(_, state)| *state == 'Z') {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("workers did not stop: {:?}", children());
}

fn reset_pool() {
    kill_children();
}

fn assert_no_zombies() {
    let zombies: Vec<_> = children()
        .into_iter()
        .filter(|(_, state)| *state == 'Z')
        .collect();
    assert!(zombies.is_empty(), "{zombies:?}");
}

fn png(dir: &Path, width: u32, height: u32) -> PathBuf {
    let path = dir.join(format!("{width}x{height}.png"));
    image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]))
        .save(&path)
        .unwrap();
    path
}

#[test]
fn pictures_are_decoded_by_the_helper() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let raster = worker::decode_image(&png(dir.path(), 300, 150), 100).unwrap();
    assert_eq!((raster.width, raster.height), (100, 50));
    assert_eq!(&raster.pixels[..4], &[10, 20, 30, 255]);
    let svg = dir.path().join("shape.svg");
    std::fs::write(&svg, SVG).unwrap();
    let drawn = worker::decode_image(&svg, 80).unwrap();
    assert_eq!((drawn.width, drawn.height), (80, 40));
    let text_svg = dir.path().join("text.svg");
    std::fs::write(&text_svg, TEXT_SVG).unwrap();
    let text = worker::decode_image(&text_svg, 160).unwrap();
    let inked = text.pixels.chunks(4).filter(|px| px[3] > 128).count();
    assert!(inked > 100, "{inked}");
    let padded = png(dir.path(), 30, 20);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&padded)
        .unwrap()
        .set_len(thumbnails::IMAGE_MAX_BYTES + 1024)
        .unwrap();
    assert_eq!(worker::image_size(&padded).unwrap(), (30, 20));
}

#[test]
fn broken_pictures_fail_without_harming_the_app() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken.png");
    let mut bytes = std::fs::read(png(dir.path(), 64, 64)).unwrap();
    bytes.truncate(bytes.len() / 2);
    bytes[40] ^= 0xff;
    std::fs::write(&broken, bytes).unwrap();
    assert!(worker::decode_image(&broken, 64).is_err());
    let giant = png(dir.path(), thumbnails::IMAGE_MAX_SIDE + 1, 1);
    assert!(worker::decode_image(&giant, 64).is_err());
    assert!(worker::decode_image(&png(dir.path(), 8, 8), 8).is_ok());
}

#[test]
fn archives_are_listed_by_the_helper() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bundle.tar.gz");
    let mut builder = tar::Builder::new(GzEncoder::new(
        File::create(&path).unwrap(),
        Compression::fast(),
    ));
    for name in ["notes.txt", "docs/readme.md"] {
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, &b"hello"[..])
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
    let catalog = archive::catalog(&path).unwrap();
    let mut names: Vec<&str> = catalog.members.iter().map(|m| m.path.as_str()).collect();
    names.sort();
    assert_eq!(names, ["docs/readme.md", "notes.txt"]);
    let fake = dir.path().join("fake.zip");
    std::fs::write(&fake, "not a zip").unwrap();
    assert!(archive::catalog(&fake).is_err());
}

#[test]
fn animations_cross_the_helper_with_their_frames() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spin.gif");
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
        let frames = [[255, 0, 0, 255], [0, 0, 255, 255]].map(|color| {
            image::Frame::from_parts(
                image::RgbaImage::from_pixel(40, 20, image::Rgba(color)),
                0,
                0,
                image::Delay::from_numer_denom_ms(50, 1),
            )
        });
        encoder.encode_frames(frames).unwrap();
    }
    let moving = worker::decode_animation(&path, 20).unwrap();
    assert_eq!((moving.width, moving.height), (20, 10));
    assert_eq!(moving.delays_ms, [50, 50]);
    assert_eq!(&moving.frame(1)[..4], &[0, 0, 255, 255]);
    assert_eq!(worker::decode_image(&path, 20).unwrap().frame_count(), 1);
}

#[test]
fn zip_times_from_the_helper_match_the_packed_file() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "alpha").unwrap();
    let path = dir.path().join("note.zip");
    archive::create(
        std::slice::from_ref(&note),
        &path,
        archive::ArchiveFormat::Zip,
        archive::Compression::Fast,
        None,
        &Default::default(),
    )
    .unwrap();
    let packed = note.metadata().unwrap().modified().unwrap();
    let listed = archive::catalog(&path).unwrap().members[0]
        .modified
        .unwrap();
    let apart = packed
        .duration_since(listed)
        .unwrap_or_else(|e| e.duration());
    assert!(apart.as_secs() <= 2, "{apart:?}");
}

#[test]
fn more_picture_formats_are_decoded_by_the_helper() {
    let _guard = serial();
    helper();
    let dir = tempfile::tempdir().unwrap();
    let red = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        64,
        48,
        image::Rgb([255, 0, 0]),
    ));
    let mut pictures = Vec::new();
    for name in ["red.tif", "red.qoi", "red.tga"] {
        let path = dir.path().join(name);
        red.save(&path).unwrap();
        pictures.push(path);
    }
    let bright = dir.path().join("red.hdr");
    image::DynamicImage::ImageRgb32F(red.to_rgb32f())
        .save(&bright)
        .unwrap();
    pictures.push(bright);
    let source = dir.path().join("source.png");
    red.save(&source).unwrap();
    for (tool, name) in [
        ("avifenc", "red.avif"),
        ("cjxl", "red.jxl"),
        ("heif-enc", "red.heic"),
        ("ffmpeg", "red.exr"),
    ] {
        if tally_core::xdg::which(tool).is_none() {
            continue;
        }
        let path = dir.path().join(name);
        let mut command = std::process::Command::new(tool);
        match tool {
            "ffmpeg" => command
                .args(["-v", "error", "-i"])
                .arg(&source)
                .args(["-vf", "setsar=1"])
                .arg(&path),
            "heif-enc" => command.arg(&source).arg("-o").arg(&path),
            _ => command.arg(&source).arg(&path),
        };
        assert!(command.output().unwrap().status.success(), "{name}");
        pictures.push(path);
    }
    for path in pictures {
        let decoded = worker::decode_image(&path, 32).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        assert_eq!((decoded.width, decoded.height), (32, 24), "{path:?}");
        let [r, g, b] = [0, 1, 2].map(|at| decoded.pixels[at]);
        assert!(r > 230 && g < 30 && b < 30, "{path:?}: {r} {g} {b}");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() / 3);
        let cut = path.with_file_name(format!(
            "cut-{}",
            path.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&cut, bytes).unwrap();
        let _ = worker::decode_image(&cut, 32);
    }
}

#[test]
fn corrupt_pictures_do_not_poison_the_worker_pool() {
    let _guard = serial();
    helper();
    reset_pool();
    let dir = tempfile::tempdir().unwrap();
    let good = png(dir.path(), 16, 16);
    let truncated = dir.path().join("truncated.png");
    let mut bytes = std::fs::read(&good).unwrap();
    bytes.truncate(bytes.len() / 2);
    bytes[40] ^= 0xff;
    std::fs::write(&truncated, bytes).unwrap();
    let garbage = dir.path().join("garbage.png");
    std::fs::write(&garbage, b"not an image").unwrap();
    for bad in [&truncated, &garbage] {
        assert!(worker::decode_image(bad, 64).is_err());
        assert!(children().is_empty());
        assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
        let rgba = worker::decode_image(&good, 8).unwrap();
        assert_eq!((rgba.width, rgba.height), (8, 8));
    }
    assert_no_zombies();
}

#[test]
fn killed_workers_are_replaced_without_poisoning_the_pool() {
    let _guard = serial();
    helper();
    reset_pool();
    let dir = tempfile::tempdir().unwrap();
    let good = png(dir.path(), 24, 24);
    assert_eq!(worker::image_size(&good).unwrap(), (24, 24));
    let before = children();
    if !worker::landlock_available() {
        assert!(before.is_empty(), "{before:?}");
        return;
    }
    assert_eq!(before.len(), 1, "{before:?}");
    kill_children();
    assert!(children().iter().all(|(_, state)| *state == 'Z'));
    assert_eq!(worker::image_size(&good).unwrap(), (24, 24));
    let after = children();
    assert_eq!(after.len(), 1, "{after:?}");
    assert_ne!(after[0].0, before[0].0);
    assert_ne!(after[0].1, 'Z');
    assert_no_zombies();
}

#[test]
fn workers_recycle_after_the_job_limit_without_zombies() {
    let _guard = serial();
    helper();
    reset_pool();
    let dir = tempfile::tempdir().unwrap();
    let good = png(dir.path(), 16, 16);
    assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
    let first = children();
    if !worker::landlock_available() {
        assert!(first.is_empty(), "{first:?}");
        assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
        assert!(children().is_empty());
        return;
    }
    assert_eq!(first.len(), 1, "{first:?}");
    let fd_counts = || {
        [std::process::id() as i32, first[0].0].map(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .unwrap()
                .count()
        })
    };
    let initial = fd_counts();
    for _ in 1..worker::MAX_JOBS_PER_WORKER - 1 {
        assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
    }
    assert_eq!(fd_counts(), initial);
    assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
    let after_limit = children();
    assert!(after_limit.is_empty(), "{after_limit:?}");
    assert_no_zombies();
    assert_eq!(worker::image_size(&good).unwrap(), (16, 16));
    let respawned = children();
    assert_eq!(respawned.len(), 1, "{respawned:?}");
    assert_ne!(respawned[0].0, first[0].0);
    assert_ne!(respawned[0].1, 'Z');
    assert_no_zombies();
}

#[test]
fn concurrent_callers_share_the_worker_pool_without_deadlock() {
    let _guard = serial();
    helper();
    reset_pool();
    let dir = tempfile::tempdir().unwrap();
    let good = png(dir.path(), 64, 64);
    let barrier = Arc::new(Barrier::new(CONCURRENT_CALLERS));
    let mut threads = Vec::new();
    for index in 0..CONCURRENT_CALLERS {
        let good = good.clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            for round in 0..WORKER_CALLS {
                if (index + round) % 2 == 0 {
                    assert_eq!(worker::image_size(&good).unwrap(), (64, 64));
                } else {
                    let rgba = worker::decode_image(&good, 32).unwrap();
                    assert_eq!((rgba.width, rgba.height), (32, 32));
                }
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    assert!(children().len() <= worker::MAX_IDLE_WORKERS);
    assert_no_zombies();
    assert_eq!(worker::image_size(&good).unwrap(), (64, 64));
    assert_no_zombies();
}
