mod own_home;

use std::path::{Path, PathBuf};
use tally_core::xdg::{open_terminal, run_program};

#[test]
fn launched_programs_use_the_requested_working_directory() {
    terminals_that_take_a_folder_ignore_the_launcher_directory();
    terminals_that_run_in_place_use_the_folder();
    running_a_program_uses_its_folder();
}

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn terminal(dir: &Path, name: &str, record: &Path) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\npwd -P > \"{}\"\n", record.display()),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn recorded(record: &Path) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(record)
            && text.ends_with('\n')
        {
            return PathBuf::from(text.trim());
        }
        assert!(Instant::now() < deadline, "the launcher did not run");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn terminals_that_take_a_folder_ignore_the_launcher_directory() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let record = dir.path().join("cwd");
    let program = terminal(dir.path(), "kitty", &record);
    open_terminal(&folder, program.to_str().unwrap()).unwrap();
    assert_eq!(recorded(&record), Path::new("/"));
}

fn terminals_that_run_in_place_use_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let record = dir.path().join("cwd");
    let program = terminal(dir.path(), "foot", &record);
    open_terminal(&folder, program.to_str().unwrap()).unwrap();
    assert_eq!(recorded(&record), folder.canonicalize().unwrap());
}

fn running_a_program_uses_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("cwd");
    let program = terminal(dir.path(), "program", &record);
    run_program(&program).unwrap();
    assert_eq!(recorded(&record), dir.path().canonicalize().unwrap());
}
