use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const NETWORK_FSTYPES: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "9p",
    "afs",
    "ceph",
    "glusterfs",
    "lustre",
    "davfs",
];

#[derive(Clone, Debug)]
pub struct Drive {
    pub device: PathBuf,
    pub name: String,
    pub mountpoint: Option<PathBuf>,
    pub fstype: String,
    pub size: u64,
    pub removable: bool,
    pub protected: bool,
    pub read_only: bool,
    pub luks: bool,
    pub unlocked: bool,
    pub parent_device: Option<PathBuf>,
    pub used: Option<u64>,
    pub free: Option<u64>,
}

impl Drive {
    pub fn subtitle(&self) -> String {
        self.parent_device
            .as_ref()
            .filter(|_| self.luks)
            .unwrap_or(&self.device)
            .display()
            .to_string()
    }

    pub fn can_unmount(&self) -> bool {
        self.mountpoint.is_some() && !self.protected
    }

    pub fn can_eject(&self) -> bool {
        self.removable && !self.protected
    }

    pub fn capacity_ratio(&self) -> Option<f32> {
        let (used, free) = (self.used?, self.free?);
        if used + free == 0 {
            None
        } else {
            Some(used as f32 / (used + free) as f32)
        }
    }
}

pub fn drives() -> Vec<Drive> {
    let mut out = lsblk_drives();
    if out.is_empty() {
        out = mount_table_drives();
    }
    let unlocked: std::collections::HashSet<PathBuf> = out
        .iter()
        .filter(|drive| drive.unlocked)
        .filter_map(|drive| drive.parent_device.clone())
        .collect();
    out.retain(|drive| {
        !(drive.luks && drive.mountpoint.is_none() && unlocked.contains(&drive.device))
    });
    out.sort_by(|a, b| match (a.removable, b.removable) {
        (false, true) => std::cmp::Ordering::Less,
        (true, false) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });
    out
}

#[derive(Deserialize)]
struct Lsblk {
    blockdevices: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    path: Option<String>,
    label: Option<String>,
    fstype: Option<String>,
    size: Option<u64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    mountpoints: Option<Vec<Option<String>>>,
    rm: Option<bool>,
    ro: Option<bool>,
    model: Option<String>,
    hotplug: Option<bool>,
    children: Option<Vec<Block>>,
}

fn lsblk_drives() -> Vec<Drive> {
    let output = Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,PATH,LABEL,UUID,FSTYPE,SIZE,TYPE,MOUNTPOINTS,RM,RO,MODEL,HOTPLUG",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let Ok(lsblk) = serde_json::from_slice::<Lsblk>(&output.stdout) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for disk in lsblk.blockdevices {
        walk_block(disk, None, &mut out);
    }
    out
}

fn walk_block(block: Block, parent: Option<PathBuf>, out: &mut Vec<Drive>) {
    let path = block.path.clone().map(PathBuf::from);
    let kind = block.kind.clone().unwrap_or_default();
    let mounts: Vec<PathBuf> = block
        .mountpoints
        .as_ref()
        .map(|m| {
            m.iter()
                .flatten()
                .filter(|p| !p.starts_with('['))
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let mountpoint = if mounts.iter().any(|p| p == Path::new("/")) {
        Some(PathBuf::from("/"))
    } else {
        mounts.iter().find(|p| !system_mount(p)).cloned()
    };
    let fstype = block.fstype.clone().unwrap_or_default();
    let luks = kind == "crypt" || fstype == "crypto_LUKS";
    let size = block.size.unwrap_or(0);
    let only_system = !mounts.is_empty() && mountpoint.is_none();
    let removable = block.rm.unwrap_or(false) || block.hotplug.unwrap_or(false);
    let show = !only_system
        && matches!(kind.as_str(), "part" | "disk" | "loop" | "crypt")
        && (mountpoint.is_some() || luks || (removable && !fstype.is_empty()));
    if show && let Some(device) = &path {
        let name = block
            .label
            .clone()
            .filter(|l| !l.is_empty())
            .or_else(|| mountpoint.as_ref().map(|p| p.display().to_string()))
            .or_else(|| block.model.clone().filter(|m| !m.trim().is_empty()))
            .unwrap_or_else(|| {
                device
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let (used, free) = mountpoint.as_deref().map(capacity).unwrap_or((None, None));
        out.push(Drive {
            device: device.clone(),
            name,
            mountpoint: mountpoint.clone(),
            fstype,
            size,
            removable,
            protected: mounts.iter().any(|p| protected_mount(p)),
            read_only: block.ro.unwrap_or(false)
                || mountpoint.as_deref().is_some_and(read_only_mount),
            luks,
            unlocked: luks && mountpoint.is_some(),
            parent_device: parent.clone(),
            used,
            free,
        });
    }
    for child in block.children.unwrap_or_default() {
        walk_block(child, path.clone(), out);
    }
}

const SYSTEM_ROOTS: [&str; 7] = ["boot", "efi", "usr", "var", "snap", "srv", "root"];
const PROTECTED_ROOTS: [&str; 13] = [
    "home", "root", "boot", "efi", "usr", "var", "etc", "bin", "sbin", "lib", "lib32", "lib64",
    "opt",
];

fn first_component(path: &Path) -> Option<&str> {
    path.components()
        .nth(1)
        .and_then(|c| c.as_os_str().to_str())
}

fn system_mount(path: &Path) -> bool {
    first_component(path).is_some_and(|c| SYSTEM_ROOTS.contains(&c))
}

fn protected_mount(path: &Path) -> bool {
    path == Path::new("/") || first_component(path).is_some_and(|c| PROTECTED_ROOTS.contains(&c))
}

fn mount_table_drives() -> Vec<Drive> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
        return out;
    };
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(device) = parts.next() else { continue };
        let Some(mount) = parts.next() else { continue };
        let Some(fstype) = parts.next() else { continue };
        let mount = mount.replace("\\040", " ");
        if !device.starts_with("/dev/") || !seen.insert(device.to_string()) {
            continue;
        }
        let mountpoint = PathBuf::from(&mount);
        let (used, free) = capacity(&mountpoint);
        out.push(Drive {
            device: PathBuf::from(device),
            name: mount.clone(),
            mountpoint: Some(mountpoint),
            fstype: fstype.to_string(),
            size: used.unwrap_or(0) + free.unwrap_or(0),
            removable: mount.starts_with("/media/") || mount.starts_with("/run/media/"),
            protected: protected_mount(Path::new(&mount)),
            read_only: false,
            luks: false,
            unlocked: false,
            parent_device: None,
            used,
            free,
        });
    }
    out
}

fn read_only_mount(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return meta.mode() & 0o222 == 0;
        }
    }
    false
}

pub fn writable(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|cpath| unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 })
}

pub fn capacity(path: &Path) -> (Option<u64>, Option<u64>) {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
            unsafe {
                let mut stat: libc::statvfs = std::mem::zeroed();
                if libc::statvfs(cpath.as_ptr(), &mut stat) == 0 {
                    let bsize = stat.f_frsize as u64;
                    let free = stat.f_bavail as u64 * bsize;
                    let total = stat.f_blocks as u64 * bsize;
                    return (Some(total.saturating_sub(free)), Some(free));
                }
            }
        }
    }
    (None, None)
}

pub fn mount(drive: &Drive) -> Result<PathBuf> {
    if let Some(mountpoint) = &drive.mountpoint {
        return Ok(mountpoint.clone());
    }
    let output = Command::new("udisksctl")
        .arg("mount")
        .arg("-b")
        .arg(&drive.device)
        .stdin(Stdio::null())
        .output()
        .context("udisksctl is not installed")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if let Some(pos) = text.find(" at ") {
        let path = text[pos + 4..].trim().trim_end_matches('.').to_string();
        return Ok(PathBuf::from(path));
    }
    bail!("{}", text.trim())
}

pub fn unlock(drive: &Drive, passphrase: &str) -> Result<PathBuf> {
    let mut child = Command::new("udisksctl")
        .arg("unlock")
        .arg("-b")
        .arg(&drive.device)
        .arg("--no-user-interaction")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("udisksctl is not installed")?;
    {
        use std::io::Write;
        if let Some(stdin) = child.stdin.as_mut() {
            writeln!(stdin, "{passphrase}")?;
        }
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if let Some(pos) = text.find(" at ") {
        return Ok(PathBuf::from(
            text[pos + 4..].trim().trim_end_matches('.').to_string(),
        ));
    }
    Ok(PathBuf::from("/dev/mapper"))
}

pub fn unmount(drive: &Drive, force: bool) -> Result<()> {
    let mut cmd = Command::new("udisksctl");
    cmd.arg("unmount").arg("-b").arg(&drive.device);
    if force {
        cmd.arg("--force");
    }
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .context("udisksctl is not installed")?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("not mounted") {
        return Ok(());
    }
    if let Some(mountpoint) = &drive.mountpoint {
        let status = Command::new("umount").arg(mountpoint).status();
        if status.map(|s| s.success()).unwrap_or(false) {
            return Ok(());
        }
    }
    bail!("{}", stderr.trim())
}

pub fn power_off(drive: &Drive) -> Result<()> {
    let output = Command::new("udisksctl")
        .arg("power-off")
        .arg("-b")
        .arg(&drive.device)
        .stdin(Stdio::null())
        .output()
        .context("udisksctl is not installed")?;
    if output.status.success() {
        Ok(())
    } else {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim())
    }
}

pub fn eject(drive: &Drive) -> Result<()> {
    if let Some(mount) = &drive.mountpoint
        && protected_mount(mount)
    {
        bail!("this volume holds the running system");
    }
    if drive.mountpoint.is_some() {
        unmount(drive, false)?;
    }
    power_off(drive)
}

pub fn is_local(path: &Path) -> bool {
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
        return canonical.starts_with("/home") || canonical.starts_with("/tmp");
    };
    mount_fstype(&text, &canonical).is_some_and(local_fstype)
}

fn mount_fstype<'a>(mounts: &'a str, path: &Path) -> Option<&'a str> {
    let mut best: Option<(usize, &str)> = None;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace().skip(1);
        let (Some(mount), Some(fstype)) = (parts.next(), parts.next()) else {
            continue;
        };
        let mount = mount.replace("\\040", " ");
        if path.starts_with(&mount) && best.is_none_or(|(len, _)| mount.len() >= len) {
            best = Some((mount.len(), fstype));
        }
    }
    best.map(|(_, fstype)| fstype)
}

fn local_fstype(fstype: &str) -> bool {
    !NETWORK_FSTYPES.contains(&fstype) && fstype != "fuse" && !fstype.starts_with("fuse.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsblk_parses() {
        let json = r#"{"blockdevices":[{"name":"sda1","path":"/dev/sda1","label":"USB","uuid":null,"fstype":"vfat","size":1000,"type":"part","mountpoints":["/media/u/USB"],"rm":true,"ro":false,"model":null}]}"#;
        let parsed: Lsblk = serde_json::from_str(json).unwrap();
        let mut out = Vec::new();
        for b in parsed.blockdevices {
            walk_block(b, None, &mut out);
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "USB");
        assert!(out[0].removable);
    }

    #[test]
    fn root_luks_is_shown_and_boot_is_hidden() {
        let json = r#"{"blockdevices":[{"path":"/dev/nvme0n1","type":"disk","mountpoints":[],"children":[
            {"path":"/dev/nvme0n1p1","type":"part","fstype":"vfat","size":10,"mountpoints":["/boot"]},
            {"path":"/dev/nvme0n1p2","type":"part","fstype":"crypto_LUKS","size":10,"mountpoints":[],"children":[
              {"path":"/dev/mapper/luks-x","type":"crypt","fstype":"btrfs","size":10,"mountpoints":["/root","/home","/"]}]}]}]}"#;
        let parsed: Lsblk = serde_json::from_str(json).unwrap();
        let mut out = Vec::new();
        for b in parsed.blockdevices {
            walk_block(b, None, &mut out);
        }
        let root = out.iter().find(|d| d.name == "/").unwrap();
        assert_eq!(root.subtitle(), "/dev/nvme0n1p2");
        assert!(!root.can_unmount());
        assert!(!out.iter().any(|d| d.device == Path::new("/dev/nvme0n1p1")));
    }

    #[test]
    fn memory_and_pool_filesystems_count_as_local() {
        let mounts = "/dev/nvme0n1p2 / btrfs rw 0 0\n\
                      tmpfs /tmp tmpfs rw 0 0\n\
                      tank/data /tank zfs rw 0 0\n\
                      /dev/sdb1 /mnt/win fuseblk rw 0 0\n\
                      host:/share /mnt/nfs nfs4 rw 0 0\n\
                      me@box:/ /mnt/ssh fuse.sshfs rw 0 0\n";
        let local = |path: &str| mount_fstype(mounts, Path::new(path)).is_some_and(local_fstype);
        assert!(local("/home/me/a.png"));
        assert!(local("/tmp/x/a.png"));
        assert!(local("/tank/a.png"));
        assert!(local("/mnt/win/a.png"));
        assert!(!local("/mnt/nfs/a.png"));
        assert!(!local("/mnt/ssh/a.png"));
    }
}
