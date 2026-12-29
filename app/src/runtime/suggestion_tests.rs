use std::os::unix::fs::{PermissionsExt, symlink};

use super::path_suggestions;

fn names(out: &[String]) -> Vec<String> {
    out.iter()
        .map(|path| {
            std::path::Path::new(path)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn symlinks_to_folders_are_suggested_and_broken_links_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Alpha")).unwrap();
    std::fs::create_dir(dir.path().join("target")).unwrap();
    std::fs::write(dir.path().join("plain.txt"), "x").unwrap();
    symlink(dir.path().join("target"), dir.path().join("link")).unwrap();
    symlink(dir.path().join("missing"), dir.path().join("broken")).unwrap();
    let (out, first) = path_suggestions(&format!("{}/", dir.path().display()));
    assert_eq!(names(&out), ["Alpha", "link", "target"]);
    assert_eq!(first, out.first().cloned());
    let (prefixed, _) = path_suggestions(&format!("{}/alp", dir.path().display()));
    assert_eq!(names(&prefixed), ["Alpha"]);
}

#[test]
fn hidden_folders_only_appear_when_the_prefix_is_hidden() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("visible")).unwrap();
    std::fs::create_dir(dir.path().join(".secret")).unwrap();
    std::fs::create_dir(dir.path().join(".hidden-other")).unwrap();
    std::fs::write(dir.path().join(".hidden-file"), "x").unwrap();
    let (plain, _) = path_suggestions(&format!("{}/", dir.path().display()));
    assert_eq!(names(&plain), ["visible"]);
    let (hidden, _) = path_suggestions(&format!("{}/.h", dir.path().display()));
    assert_eq!(names(&hidden), [".hidden-other"]);
    let (secret, _) = path_suggestions(&format!("{}/.s", dir.path().display()));
    assert_eq!(names(&secret), [".secret"]);
}

#[test]
fn unreadable_folders_are_skipped_without_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::create_dir(locked.join("inside")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let root = rustix::process::geteuid().as_raw() == 0;
    let (from_parent, _) = path_suggestions(&format!("{}/", dir.path().display()));
    assert_eq!(names(&from_parent), ["locked"]);
    let (inside, first) = path_suggestions(&format!("{}/", locked.display()));
    if root {
        assert_eq!(names(&inside), ["inside"]);
    } else {
        assert!(inside.is_empty());
        assert_eq!(first, None);
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
}
