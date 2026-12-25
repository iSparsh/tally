const ISOLATED: &str = "TALLY_ISOLATED_TEST";
const FORWARDED: [&str; 9] = [
    "TALLY_TEST_LAG",
    "PBT_REPLAY",
    "PBT_SEED",
    "PBT_MAX_RUNS",
    "PBT_STATS",
    "PBT_FAILURE_DIR",
    "PBT_PROFILE",
    "TALLY_RENDER_DIR",
    "TALLY_NEARBY_SHOTS_DIR",
];

pub fn run(name: &str, test: impl FnOnce()) {
    if let Some(target) = std::env::var_os(ISOLATED) {
        assert_eq!(target, name);
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(home, std::env::temp_dir().join("home"));
        assert_eq!(tally_core::trash::home_trash(), home.join("trash"));
        test();
        std::fs::write(home.join("passed"), name).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let trash = home.join("trash");
    for sub in ["config", "data", "cache", "state", "runtime"] {
        std::fs::create_dir_all(home.join(sub)).unwrap();
    }
    std::fs::create_dir_all(&trash).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            name,
            "--include-ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env(ISOLATED, name)
        .env(crate::own_home::OWN_HOME, dir.path())
        .env("HOME", &home)
        .env("TMPDIR", dir.path())
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("TALLY_TRASH_DIR", &trash)
        .env("TALLY_TAILSCALE_SOCK", home.join("no-tailscale"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .env("GIO_USE_VFS", "local");
    for name in FORWARDED {
        if let Some(value) = std::env::var_os(name) {
            child.env(name, value);
        }
    }
    let output = child.output().unwrap();
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "isolated test failed: {name}");
    assert_eq!(std::fs::read_dir(&trash).unwrap().count(), 0);
    assert_eq!(std::fs::read_to_string(home.join("passed")).unwrap(), name);
}
