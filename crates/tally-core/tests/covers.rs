mod own_home;

use std::fs;
use std::path::Path;
use std::process::Command;

use tally_core::config::Thumbnails;
use tally_core::thumbnails::thumbnail_with_settings;

fn ffmpeg(args: &[&str], out: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(out)
        .status()
        .unwrap();
    assert!(status.success());
}

fn tools_missing() -> bool {
    ["bwrap", "ffmpeg"]
        .iter()
        .any(|tool| tally_core::xdg::which(tool).is_none())
}

fn cover_of(path: &Path) -> Option<std::path::PathBuf> {
    thumbnail_with_settings(path, false, &Thumbnails::default(), true).unwrap()
}

#[test]
fn music_shows_its_cover_and_a_missing_cover_is_remembered() {
    if tools_missing() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let red = dir.path().join("red.png");
    ffmpeg(
        &["-f", "lavfi", "-i", "color=red:s=64x64", "-frames:v", "1"],
        &red,
    );
    let tone = ["-f", "lavfi", "-i", "sine=duration=0.2"];
    let covered = dir.path().join("covered.mp3");
    let red_arg = red.to_str().unwrap();
    ffmpeg(
        &[
            &tone[..],
            &["-i", red_arg, "-map", "0", "-map", "1", "-c:v", "copy"],
            &["-disposition:v", "attached_pic"],
        ]
        .concat(),
        &covered,
    );
    let cover = cover_of(&covered).expect("the cover");
    let pixel = image::open(cover).unwrap().into_rgb8().get_pixel(10, 10).0;
    assert!(pixel[0] > 200 && pixel[1] < 60, "{pixel:?}");

    let bare = dir.path().join("bare.mp3");
    ffmpeg(&tone, &bare);
    assert_eq!(cover_of(&bare), None);

    let thumbnailers = tally_core::xdg::data_home().join("thumbnailers");
    fs::create_dir_all(&thumbnailers).unwrap();
    fs::write(
        thumbnailers.join("late.thumbnailer"),
        "[Thumbnailer Entry]\nExec=ffmpeg -v quiet -f lavfi -i color=blue:s=8x8 -frames:v 1 %o\nMimeType=audio/mpeg;\n",
    )
    .unwrap();
    assert_eq!(cover_of(&bare), None, "asked again about the same file");
    ffmpeg(&["-f", "lavfi", "-i", "sine=duration=0.4"], &bare);
    assert!(
        cover_of(&bare).is_some(),
        "a changed file is looked at again"
    );
}

#[test]
fn damaged_music_has_no_cover() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.mp3");
    fs::write(&path, b"ID3\x04\0\0\x7f\x7f\x7f\x7fAPIC\xff\xff\xff\xff").unwrap();
    assert_eq!(cover_of(&path), None);
}
