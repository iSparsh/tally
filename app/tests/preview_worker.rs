#[path = "../../crates/tally-core/tests/own_home/mod.rs"]
mod own_home;

use std::fs::File;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use tally_core::{archive, thumbnails, worker};

const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#08f"/></svg>"##;
const TEXT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="48"><text x="6" y="34" font-family="sans-serif" font-size="28" fill="#000">Hello</text></svg>"##;

fn helper() {
    worker::enable(env!("CARGO_BIN_EXE_tally"));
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
