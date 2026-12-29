mod own_home;

use std::fs;
use std::path::Path;

use tally_core::config::Thumbnails;
use tally_core::thumbnails::thumbnail_with_settings;

fn tools_missing() -> bool {
    ["bwrap", "ffmpeg"]
        .iter()
        .any(|tool| tally_core::xdg::which(tool).is_none())
}

fn thumbnail_of(path: &Path) -> Option<std::path::PathBuf> {
    thumbnail_with_settings(path, false, &Thumbnails::default(), true).unwrap()
}

fn sample_pixel(path: &Path) -> [u8; 3] {
    image::open(path).unwrap().into_rgb8().get_pixel(4, 4).0
}

#[test]
fn builtin_image_decoder_precedes_and_falls_back_to_installed_thumbnailers() {
    if tools_missing() {
        return;
    }
    let thumbnailers = tally_core::xdg::data_home().join("thumbnailers");
    fs::create_dir_all(&thumbnailers).unwrap();
    fs::write(
        thumbnailers.join("override.thumbnailer"),
        "[Thumbnailer Entry]\nExec=ffmpeg -v quiet -f lavfi -i color=red:s=16x16 -frames:v 1 %o\nMimeType=image/png;image/svg+xml;\n",
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let green = dir.path().join("green.png");
    image::RgbImage::from_pixel(16, 16, image::Rgb([0, 220, 0]))
        .save(&green)
        .unwrap();
    let built = thumbnail_of(&green).expect("builtin thumbnail");
    let px = sample_pixel(&built);
    assert!(px[1] > 180 && px[0] < 60, "{px:?}");

    let corrupt = dir.path().join("corrupt.png");
    fs::write(&corrupt, b"\x89PNG\r\n\x1a\nnot-a-valid-png").unwrap();
    let fallback_corrupt = thumbnail_of(&corrupt).expect("fallback thumbnail for corrupt png");
    let px = sample_pixel(&fallback_corrupt);
    assert!(px[0] > 180 && px[1] < 60, "{px:?}");

    let svg = dir.path().join("shape.svg");
    fs::write(
        &svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="#00ff00"/></svg>"##,
    )
    .unwrap();
    let fallback_svg = thumbnail_of(&svg).expect("fallback thumbnail for unsupported svg");
    let px = sample_pixel(&fallback_svg);
    assert!(px[0] > 180 && px[1] < 60, "{px:?}");
}

#[test]
fn unreadable_image_returns_an_error() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret.png");
    image::RgbImage::from_pixel(8, 8, image::Rgb([0, 0, 255]))
        .save(&path)
        .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let result = thumbnail_with_settings(&path, false, &Thumbnails::default(), true);
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    assert!(result.is_err());
}
