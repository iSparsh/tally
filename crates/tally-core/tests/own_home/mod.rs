use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const OWN_HOME: &str = "TALLY_TEST_HOME";
const OTHER_DRIVE: &str = "/dev/shm";
const PREFIX: &str = "tally-test-home-";
const FOLDERS: [(&str, &str); 12] = [
    ("HOME", "home"),
    ("TMPDIR", "temp"),
    ("XDG_CONFIG_HOME", "home/.config"),
    ("XDG_DATA_HOME", "home/.local/share"),
    ("XDG_CACHE_HOME", "home/.cache"),
    ("XDG_STATE_HOME", "home/.local/state"),
    ("TALLY_CONFIG_DIR", "home/.config/tally"),
    ("TALLY_DATA_DIR", "home/.local/share/tally"),
    ("TALLY_CACHE_DIR", "home/.cache/tally"),
    ("TALLY_STATE_DIR", "home/.local/state/tally"),
    ("TALLY_RUNTIME_DIR", "run"),
    ("TALLY_TRASH_DIR", "home/.local/share/Trash"),
];

static MADE: OnceLock<(u32, PathBuf)> = OnceLock::new();

#[used]
#[unsafe(link_section = ".init_array")]
static BEFORE_MAIN: extern "C" fn() = move_in;

#[allow(dead_code)]
pub fn other_drive() -> PathBuf {
    let own = PathBuf::from(std::env::var_os(OWN_HOME).unwrap());
    Path::new(OTHER_DRIVE).join(own.file_name().unwrap())
}

extern "C" fn move_in() {
    if std::env::var_os(OWN_HOME).is_some() {
        return;
    }
    let temp = std::env::temp_dir();
    remove_abandoned(&temp);
    remove_abandoned(Path::new(OTHER_DRIVE));
    let id = std::process::id();
    let own = temp.join(format!("{PREFIX}{id}"));
    for (name, folder) in FOLDERS {
        let folder = own.join(folder);
        fs::create_dir_all(&folder).unwrap();
        unsafe { std::env::set_var(name, folder) };
    }
    let _ = fs::create_dir_all(Path::new(OTHER_DRIVE).join(own.file_name().unwrap()));
    unsafe { std::env::set_var(OWN_HOME, &own) };
    let _ = MADE.set((id, own));
    unsafe { libc::atexit(move_out) };
}

extern "C" fn move_out() {
    if let Some((id, own)) = MADE.get()
        && *id == std::process::id()
    {
        remove(own);
        remove(&Path::new(OTHER_DRIVE).join(own.file_name().unwrap()));
    }
}

fn remove_abandoned(temp: &Path) {
    for entry in fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name.to_str().and_then(|name| name.strip_prefix(PREFIX));
        if owner.is_some_and(|id| !Path::new("/proc").join(id).exists()) {
            remove(&entry.path());
        }
    }
}

fn remove(own: &Path) {
    unlock(own);
    let _ = fs::remove_dir_all(own);
    empty_drive_trash(own);
}

fn empty_drive_trash(own: &Path) {
    let (Some(drive), Some(name)) = (own.parent(), own.file_name().and_then(|name| name.to_str()))
    else {
        return;
    };
    let trash = drive.join(format!(".Trash-{}", unsafe { libc::getuid() }));
    let (files, info) = (trash.join("files"), trash.join("info"));
    let ours = format!("\nPath={name}/");
    for record in fs::read_dir(&info).into_iter().flatten().flatten() {
        let record = record.path();
        if fs::read_to_string(&record).is_ok_and(|text| text.contains(&ours)) {
            let item = files.join(record.file_stem().unwrap());
            unlock(&item);
            let _ = fs::remove_dir_all(&item).or_else(|_| fs::remove_file(&item));
            let _ = fs::remove_file(&record);
        }
    }
    let last = !fs::read_dir(drive)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(PREFIX));
    if last && fs::remove_dir(files).is_ok() && fs::remove_dir(info).is_ok() {
        let _ = fs::remove_file(trash.join("directorysizes"));
        let _ = fs::remove_dir(trash);
    }
}

fn unlock(folder: &Path) {
    if !fs::symlink_metadata(folder).is_ok_and(|found| found.is_dir()) {
        return;
    }
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        unlock(&entry.path());
    }
}
