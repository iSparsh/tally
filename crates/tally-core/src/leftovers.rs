use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use rustix::fs::{FlockOperation, flock};

use crate::journal;
use crate::safe_fs::{self, ensure_real_dir};
use crate::worker;

const SCRIPT: &str = include_str!("leftovers.sh");
const SCRIPT_NAME: &str = "leftovers.sh";
const UNIT: &str = "tally-leftovers";
const BOOTED: &str = "/run/systemd/system";

pub fn watch() -> Result<()> {
    let ours = worker::program().is_some() && std::env::var_os("TALLY_STATE_DIR").is_none();
    if !ours || !Path::new(BOOTED).is_dir() {
        return Ok(());
    }
    let units = dirs::data_dir()
        .context("no data folder")?
        .join("systemd/user");
    let records = journal::folder();
    ensure_real_dir(&records)?;
    let held = fs::File::open(&records)?;
    flock(&held, FlockOperation::LockExclusive)?;
    if !place(&units, &records)? {
        return Ok(());
    }
    let started = systemctl(&["daemon-reload"])
        .and_then(|()| systemctl(&["enable", "--now", &format!("{UNIT}.timer")]));
    if started.is_err() {
        let _ = fs::remove_file(timer(&units));
    }
    started
}

fn timer(units: &Path) -> PathBuf {
    units.join(format!("{UNIT}.timer"))
}

fn place(units: &Path, records: &Path) -> Result<bool> {
    let script = records
        .parent()
        .context("no state folder")?
        .join(SCRIPT_NAME);
    let minutes = journal::RECORD_KEPT.as_secs() / 60;
    let service = format!(
        "[Unit]\nDescription=Remove abandoned partial files\n\n\
         [Service]\nType=oneshot\nIOSchedulingClass=idle\n\
         ExecStart=/usr/bin/env bash {} {minutes} {UNIT} {}\n",
        quoted(&script)?,
        quoted(units)?
    );
    let schedule = "[Unit]\nDescription=Remove abandoned partial files\n\n\
         [Timer]\nOnCalendar=daily\nPersistent=true\n\n\
         [Install]\nWantedBy=timers.target\n";
    let files = [
        (script, SCRIPT.to_owned()),
        (units.join(format!("{UNIT}.service")), service),
        (timer(units), schedule.to_owned()),
    ];
    let mut written = false;
    for (path, contents) in files {
        if fs::read(&path).is_ok_and(|found| found == contents.as_bytes()) {
            continue;
        }
        safe_fs::save(&path, contents.as_bytes())?;
        written = true;
    }
    Ok(written)
}

fn quoted(path: &Path) -> Result<String> {
    let text = path.to_str().context("the path is not readable text")?;
    ensure!(!text.contains(char::is_control), "the path is not plain");
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    Ok(format!("\"{escaped}\""))
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(status.success(), "systemctl {} failed", args.join(" "));
    Ok(())
}
