use gio::prelude::*;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedValue;
use zbus::zvariant::{OwnedObjectPath, Value};

mod mountinfo;
mod safety;

pub use safety::{
    Busy, BusyRoot, Holder, HolderReport, Reason, Removal, RemovalPlan, RootKind, holders, plan,
};

const MOUNT_TABLE: &str = "/proc/self/mountinfo";
const UDISKS: &str = "org.freedesktop.UDisks2";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";
const SWAPSPACE: &str = "org.freedesktop.UDisks2.Swapspace";
type Options = HashMap<&'static str, Value<'static>>;

const WINDOWS_NAME_FSTYPES: &[&str] = &["vfat", "msdos", "exfat", "ntfs", "ntfs3", "fuseblk"];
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

const NETWORK_FUSE_FSTYPES: &[&str] = &[
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.s3fs",
    "fuse.gcsfuse",
    "fuse.protondrive",
    "fuse.davfs2",
    "fuse.curlftpfs",
    "fuse.smbnetfs",
    "fuse.ceph-fuse",
    "fuse.glusterfs",
    "fuse.juicefs",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkMount {
    pub label: String,
    pub mountpoint: PathBuf,
    pub fstype: String,
    pub source: String,
    pub is_fuse: bool,
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub device: PathBuf,
    uuid: String,
    physical: OwnedObjectPath,
    ejectable: bool,
    pub name: String,
    pub mountpoint: Option<PathBuf>,
    mounted_record: Option<std::sync::Arc<mountinfo::MountRecord>>,
    pub fstype: String,
    pub size: u64,
    pub removable: bool,
    pub protected: bool,
    pub read_only: bool,
    pub writable: bool,
    pub luks: bool,
    pub unlocked: bool,
    pub parent_device: Option<PathBuf>,
    pub used: Option<u64>,
    pub free: Option<u64>,
    root: Option<String>,
    portable_mounted: bool,
    unmountable: bool,
    number: u64,
    block_id: String,
    drive_id: String,
    drive_time: u64,
}

impl Drive {
    pub fn subtitle(&self) -> String {
        if let Some(root) = &self.root {
            return if is_camera(root) {
                "Camera".into()
            } else {
                "Portable device".into()
            };
        }
        self.parent_device
            .as_ref()
            .filter(|_| self.luks)
            .unwrap_or(&self.device)
            .display()
            .to_string()
    }

    pub fn locked(&self) -> bool {
        self.luks && !self.unlocked
    }

    pub fn mounted(&self) -> bool {
        self.mountpoint.is_some() || self.portable_mounted
    }

    pub fn root_uri(&self) -> Option<&str> {
        self.root.as_deref()
    }

    fn same_mount(&self, table: &mountinfo::MountTable) -> bool {
        match self.mountpoint.as_deref() {
            None => self.mounted_record.is_none(),
            Some(path) => self
                .mounted_record
                .as_deref()
                .is_some_and(|record| table.unique_at(path) == Some(record)),
        }
    }

    pub fn can_unmount(&self) -> bool {
        self.mountpoint.is_some() && !self.protected
    }

    pub fn can_eject(&self) -> bool {
        self.ejectable && !self.protected
    }

    pub fn can_disconnect(&self) -> bool {
        self.portable_mounted && self.unmountable && !self.protected
    }

    pub fn capacity_ratio(&self) -> Option<f32> {
        let (used, free) = (self.used?, self.free?);
        if used + free == 0 {
            None
        } else {
            Some(used as f32 / (used + free) as f32)
        }
    }

    pub fn plan(&self, removal: Removal) -> Result<RemovalPlan, Busy> {
        safety::plan(self, removal)
    }
}

#[derive(Default, PartialEq, Eq)]
pub struct MountSnapshot {
    partitions: Vec<u8>,
    table: mountinfo::MountTable,
}

impl MountSnapshot {
    pub fn read() -> std::io::Result<Self> {
        let mounts = std::fs::read(MOUNT_TABLE)?;
        Ok(Self {
            partitions: std::fs::read("/proc/partitions").unwrap_or_default(),
            table: mountinfo::MountTable::parse(&mounts),
        })
    }

    pub(crate) fn contains_mount(&self, folder: &Path) -> bool {
        self.table.contains_mount(folder)
    }

    pub fn removed(&self, current: &Self) -> Vec<PathBuf> {
        self.table.removed(&current.table)
    }

    pub fn network_mounts(&self) -> Vec<NetworkMount> {
        extract_network_mounts(self.table.records())
    }
}

pub fn network_folders_below(root: &Path) -> Vec<PathBuf> {
    let Ok(snapshot) = MountSnapshot::read() else {
        return Vec::new();
    };
    snapshot
        .network_mounts()
        .into_iter()
        .map(|mount| mount.mountpoint)
        .filter(|point| point != root && point.starts_with(root))
        .collect()
}

fn extract_network_mounts(records: &[mountinfo::MountRecord]) -> Vec<NetworkMount> {
    let mut by_point: HashMap<&Path, &mountinfo::MountRecord> = HashMap::new();
    for rec in records {
        let is_fuse = NETWORK_FUSE_FSTYPES.contains(&rec.fstype.as_str());
        let is_net = NETWORK_FSTYPES.contains(&rec.fstype.as_str());
        if !is_fuse && !is_net {
            continue;
        }
        if is_ignored_network_mountpoint(&rec.mountpoint) {
            continue;
        }
        match by_point.get(rec.mountpoint.as_path()) {
            Some(prev) if prev.id >= rec.id => {}
            _ => {
                by_point.insert(rec.mountpoint.as_path(), rec);
            }
        }
    }
    let deduped: Vec<&mountinfo::MountRecord> = by_point.into_values().collect();
    let mut out = Vec::new();
    for rec in &deduped {
        let is_child_automount = matches!(rec.fstype.as_str(), "cifs" | "smb3" | "smbfs")
            && deduped.iter().any(|other| {
                other.mountpoint != rec.mountpoint
                    && other.fstype == rec.fstype
                    && rec.mountpoint.starts_with(&other.mountpoint)
            });
        if is_child_automount {
            continue;
        }
        let source = rec.source.display().to_string();
        let label = rec
            .mountpoint
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| source.clone());
        let is_fuse = NETWORK_FUSE_FSTYPES.contains(&rec.fstype.as_str());
        out.push(NetworkMount {
            label,
            mountpoint: rec.mountpoint.clone(),
            fstype: rec.fstype.clone(),
            source,
            is_fuse,
        });
    }
    out.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.mountpoint.cmp(&b.mountpoint))
    });
    out
}

fn is_ignored_network_mountpoint(path: &Path) -> bool {
    if path == Path::new("/") {
        return true;
    }
    for prefix in ["/proc", "/sys", "/dev"] {
        if path.starts_with(prefix) {
            return true;
        }
    }
    let text = path.to_string_lossy();
    text.contains("/gvfs")
}

pub fn unmount_fuse(path: &Path) -> Result<()> {
    let bin = crate::nearby::find_program("fusermount3")
        .or_else(|| crate::nearby::find_program("fusermount"))
        .ok_or_else(|| {
            anyhow::anyhow!("fusermount3 is not installed. Cannot disconnect FUSE mount.")
        })?;
    let output = std::process::Command::new(bin)
        .arg("-u")
        .arg(path)
        .output()
        .with_context(|| format!("failed to disconnect {}", path.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if detail.is_empty() {
            bail!("Could not disconnect {}", path.display());
        }
        bail!("{detail}");
    }
    Ok(())
}

pub fn follow(changed: impl Fn()) -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};

    let table = std::fs::File::open(MOUNT_TABLE)?;
    loop {
        let mut watched = [PollFd::new(&table, PollFlags::PRI)];
        match poll(&mut watched, None) {
            Ok(_) => changed(),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

pub(crate) fn decode_mount(mut value: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(value.len());
    while let Some((&head, rest)) = value.split_first() {
        if head == b'\\'
            && let [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = rest
        {
            bytes.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
            value = tail;
        } else {
            bytes.push(head);
            value = rest;
        }
    }
    std::ffi::OsString::from_vec(bytes).into()
}

pub(crate) fn check_unmounted(path: &Path) -> std::io::Result<()> {
    if MountSnapshot::read()?.contains_mount(&path.canonicalize()?) {
        return Err(std::io::Error::other(
            "unmount the volumes in this folder first",
        ));
    }
    Ok(())
}

const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const DISK: &str = "org.freedesktop.UDisks2.Drive";
type Properties = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Properties>>;

fn objects(bus: &Connection) -> Result<Objects> {
    let proxy = Proxy::new(
        bus,
        UDISKS,
        "/org/freedesktop/UDisks2",
        "org.freedesktop.DBus.ObjectManager",
    )?;
    Ok(proxy.call("GetManagedObjects", &())?)
}

fn property<T: TryFrom<OwnedValue>>(properties: &Properties, name: &str) -> Option<T> {
    properties.get(name)?.try_clone().ok()?.try_into().ok()
}

fn device_path(block: &Properties) -> Option<PathBuf> {
    let mut bytes = property::<Vec<u8>>(block, "Device")?;
    if bytes.pop()? != 0 || !bytes.starts_with(b"/dev/") {
        return None;
    }
    Some(std::ffi::OsString::from_vec(bytes).into())
}

fn mountpoints(fs: &Properties) -> Option<Vec<PathBuf>> {
    property::<Vec<Vec<u8>>>(fs, "MountPoints")?
        .into_iter()
        .map(|mut bytes| {
            if bytes.pop()? != 0 || !bytes.starts_with(b"/") {
                return None;
            }
            Some(std::ffi::OsString::from_vec(bytes).into())
        })
        .collect()
}

fn volume(
    objects: &Objects,
    interfaces: &HashMap<String, Properties>,
    names: &HashMap<PathBuf, String>,
    table: &mountinfo::MountTable,
) -> Option<Drive> {
    let block = interfaces.get(BLOCK)?;
    let device = device_path(block)?;
    let backing = property::<OwnedObjectPath>(block, "CryptoBackingDevice")?;
    let parent = objects.get(&backing).and_then(|obj| obj.get(BLOCK));
    let parent_device = parent.and_then(device_path);
    let physical_block = parent.unwrap_or(block);
    if property::<bool>(block, "HintIgnore")? || property::<bool>(physical_block, "HintIgnore")? {
        return None;
    }
    let physical = property::<OwnedObjectPath>(physical_block, "Drive")?;
    let disk = objects.get(&physical).and_then(|obj| obj.get(DISK));
    let capability = |key| disk.and_then(|d| property::<bool>(d, key)).unwrap_or(false);
    let removable = capability("Removable") || capability("MediaRemovable");
    let unlocked = parent.is_some();
    let encrypted = interfaces.get(ENCRYPTED);
    if let Some(e) = encrypted
        && property::<OwnedObjectPath>(e, "CleartextDevice")?.as_str() != "/"
    {
        return None;
    }
    let mounts = match interfaces.get(FILESYSTEM) {
        Some(fs) => mountpoints(fs)?,
        None if encrypted.is_some() => vec![],
        None => return None,
    };
    let mountpoint = mounts
        .iter()
        .find(|p| p.as_path() == Path::new("/"))
        .or_else(|| mounts.iter().find(|p| !system_mount(p)))
        .cloned();
    let desktop_name = names
        .get(&device)
        .or_else(|| parent_device.as_ref().and_then(|p| names.get(p)));
    if mountpoint.is_none()
        && (!mounts.is_empty() || desktop_name.is_none() && !removable && encrypted.is_none())
    {
        return None;
    }
    let name = desktop_name
        .cloned()
        .or_else(|| property::<String>(block, "IdLabel").filter(|v| !v.is_empty()))
        .or_else(|| mountpoint.as_ref().map(|p| p.display().to_string()))
        .unwrap_or_else(|| device.display().to_string());
    let (used, free) = mountpoint.as_deref().map(capacity).unwrap_or_default();
    let protected = property::<bool>(physical_block, "HintSystem").unwrap_or(false)
        || property::<bool>(block, "HintSystem").unwrap_or(false)
        || mounts.iter().any(|p| protected_mount(p));
    Some(Drive {
        uuid: property(block, "IdUUID")?,
        physical,
        device,
        name,
        fstype: property(block, "IdType")?,
        size: property(block, "Size")?,
        removable,
        ejectable: removable && (capability("Ejectable") || capability("CanPowerOff")),
        protected,
        writable: mountpoint.as_deref().is_some_and(writable),
        read_only: property::<bool>(block, "ReadOnly")?
            || mountpoint.as_deref().is_some_and(read_only_mount),
        mounted_record: mountpoint
            .as_deref()
            .and_then(|path| table.unique_at(path))
            .cloned()
            .map(std::sync::Arc::new),
        mountpoint,
        luks: unlocked || encrypted.is_some(),
        unlocked,
        parent_device,
        used,
        free,
        root: None,
        portable_mounted: false,
        unmountable: false,
        number: property(block, "DeviceNumber").unwrap_or(0),
        block_id: property(block, "Id").unwrap_or_default(),
        drive_id: disk
            .and_then(|d| property::<String>(d, "Id"))
            .unwrap_or_default(),
        drive_time: disk
            .and_then(|d| property::<u64>(d, "TimeDetected"))
            .unwrap_or(0),
    })
}

pub struct Volumes(gio::VolumeMonitor, std::rc::Rc<std::cell::Cell<bool>>);

#[derive(Default, Clone)]
pub struct DesktopVolumes {
    names: HashMap<PathBuf, String>,
    pub remote: Vec<(String, String)>,
    portable: Vec<Portable>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Portable {
    name: String,
    root: String,
    mounted: bool,
    unmountable: bool,
}

#[derive(Default)]
struct PortableSet(HashMap<String, Portable>);

impl PortableSet {
    fn volume(&mut self, name: &str, activation_root: &str) {
        if !is_portable_uri(activation_root) {
            return;
        }
        self.0.entry(root_key(activation_root)).or_insert(Portable {
            name: name.to_owned(),
            root: activation_root.to_owned(),
            mounted: false,
            unmountable: false,
        });
    }

    fn mount(&mut self, name: &str, root: &str, unmountable: bool) {
        if !is_portable_uri(root) {
            return;
        }
        self.0.insert(
            root_key(root),
            Portable {
                name: name.to_owned(),
                root: root.to_owned(),
                mounted: true,
                unmountable,
            },
        );
    }

    fn finish(self) -> Vec<Portable> {
        let mut portable: Vec<_> = self.0.into_values().collect();
        portable.sort_by_cached_key(|p| (p.name.to_lowercase(), p.root.clone()));
        portable
    }
}

fn is_camera(root: &str) -> bool {
    root.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("gphoto2"))
}

pub fn is_portable_uri(uri: &str) -> bool {
    uri.split_once("://").is_some_and(|(scheme, _)| {
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "mtp" | "gphoto2" | "afc"
        )
    })
}

fn root_key(uri: &str) -> String {
    let (scheme, rest) = uri.split_once("://").unwrap_or_default();
    format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        rest.trim_end_matches('/')
    )
}

pub fn same_root(a: &str, b: &str) -> bool {
    root_covers(a, b) && root_covers(b, a)
}

pub fn root_covers(root: &str, uri: &str) -> bool {
    let (Some((root_scheme, root_rest)), Some((scheme, rest))) =
        (root.split_once("://"), uri.split_once("://"))
    else {
        return false;
    };
    if !root_scheme.eq_ignore_ascii_case(scheme) {
        return false;
    }
    let root_rest = root_rest.trim_end_matches('/');
    let rest = rest.trim_end_matches('/');
    rest == root_rest
        || rest
            .strip_prefix(root_rest)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn portable_drive(portable: &Portable) -> Drive {
    Drive {
        device: PathBuf::from(&portable.root),
        uuid: portable.root.clone(),
        physical: OwnedObjectPath::default(),
        ejectable: false,
        name: portable.name.clone(),
        mountpoint: None,
        mounted_record: None,
        fstype: String::new(),
        size: 0,
        removable: true,
        protected: false,
        read_only: false,
        writable: false,
        luks: false,
        unlocked: false,
        parent_device: None,
        used: None,
        free: None,
        root: Some(portable.root.clone()),
        portable_mounted: portable.mounted,
        unmountable: portable.unmountable,
        number: 0,
        block_id: String::new(),
        drive_id: String::new(),
        drive_time: 0,
    }
}

impl Volumes {
    pub fn watch() -> Self {
        let dirty = std::rc::Rc::new(std::cell::Cell::new(true));
        let monitor = gio::VolumeMonitor::get();
        for signal in [
            "volume-added",
            "volume-removed",
            "volume-changed",
            "mount-added",
            "mount-removed",
            "mount-changed",
            "drive-connected",
            "drive-disconnected",
            "drive-changed",
        ] {
            let flag = dirty.clone();
            monitor.connect_local(signal, false, move |_| {
                flag.set(true);
                None
            });
        }
        Self(monitor, dirty)
    }

    pub fn snapshot(&self) -> DesktopVolumes {
        let mut names = HashMap::new();
        let mut portable = PortableSet::default();
        for volume in self.0.volumes() {
            if let Some(device) = volume.identifier("unix-device") {
                names.insert(PathBuf::from(device.as_str()), volume.name().to_string());
            }
            if volume.get_mount().is_none()
                && let Some(root) = volume.activation_root()
            {
                portable.volume(&volume.name(), &root.uri());
            }
        }
        let mut remote = Vec::new();
        for mount in self.0.mounts() {
            let root = mount.root();
            if mount.is_shadowed() || root.is_native() {
                continue;
            }
            let uri = root.uri();
            if is_portable_uri(&uri) {
                portable.mount(&mount.name(), &uri, mount.can_unmount());
            } else {
                remote.push((mount.name().to_string(), uri.to_string()));
            }
        }
        DesktopVolumes {
            names,
            remote,
            portable: portable.finish(),
        }
    }

    pub fn follow(changed: impl Fn(DesktopVolumes)) -> ! {
        let volumes = Self::watch();
        let ctx = gio::glib::MainContext::default();
        loop {
            while ctx.iteration(false) {}
            if volumes.1.replace(false) {
                changed(volumes.snapshot());
            }
            ctx.iteration(true);
        }
    }
}

impl DesktopVolumes {
    pub fn drives(&self) -> Result<Vec<Drive>> {
        let objects = objects(&Connection::system()?)?;
        let table = mountinfo::MountTable::read()?;
        let mut drives: Vec<_> = objects
            .values()
            .filter_map(|interfaces| volume(&objects, interfaces, &self.names, &table))
            .collect();
        drives.extend(self.portable_drives());
        drives.sort_by_cached_key(|d| (d.removable, d.name.to_lowercase(), d.device.clone()));
        Ok(drives)
    }

    pub fn portable_drives(&self) -> impl Iterator<Item = Drive> + '_ {
        self.portable.iter().map(portable_drive)
    }

    pub fn connected_portable(&self) -> Vec<String> {
        self.portable
            .iter()
            .filter(|p| p.mounted)
            .map(|p| p.root.clone())
            .collect()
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

fn read_only_mount(path: &Path) -> bool {
    rustix::fs::statvfs(path)
        .is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
}

pub fn writable(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok()
}

pub fn capacity(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok(stat) = rustix::fs::statvfs(path) else {
        return (None, None);
    };
    let used = stat
        .f_blocks
        .saturating_sub(stat.f_bfree)
        .saturating_mul(stat.f_frsize);
    (
        Some(used),
        Some(stat.f_bavail.saturating_mul(stat.f_frsize)),
    )
}

fn resolve(bus: &Connection, device: &Path) -> Result<OwnedObjectPath> {
    let manager = Proxy::new(
        bus,
        UDISKS,
        "/org/freedesktop/UDisks2/Manager",
        "org.freedesktop.UDisks2.Manager",
    )?;
    let spec = HashMap::from([(
        "path",
        Value::from(device.to_str().context("invalid device path")?),
    )]);
    let paths: Vec<OwnedObjectPath> = manager.call("ResolveDevice", &(spec, Options::new()))?;
    let [path] = paths.as_slice() else {
        bail!("could not identify {}", device.display());
    };
    Ok(path.clone())
}

fn block(bus: &Connection, drive: &Drive) -> Result<OwnedObjectPath> {
    let path = resolve(bus, &drive.device)?;
    let proxy = Proxy::new(bus, UDISKS, &path, BLOCK)?;
    if proxy.get_property::<String>("IdUUID")? != drive.uuid
        || proxy.get_property::<String>("Id")? != drive.block_id
        || proxy.get_property::<bool>("HintIgnore")?
    {
        bail!("the drive has changed");
    }
    let backing: OwnedObjectPath = proxy.get_property("CryptoBackingDevice")?;
    if drive.unlocked {
        let parent = drive
            .parent_device
            .as_deref()
            .context("missing encrypted device")?;
        if resolve(bus, parent)? != backing
            || Proxy::new(bus, UDISKS, &backing, ENCRYPTED)?
                .get_property::<OwnedObjectPath>("CleartextDevice")?
                != path
        {
            bail!("the encrypted volume has changed");
        }
    }
    let physical = if drive.unlocked { &backing } else { &path };
    let disk = Proxy::new(bus, UDISKS, physical, BLOCK)?;
    if disk.get_property::<OwnedObjectPath>("Drive")? != drive.physical {
        bail!("the drive has changed");
    }
    if drive.physical.as_str() != "/" {
        let drive_proxy = Proxy::new(bus, UDISKS, &drive.physical, DISK)?;
        if drive_proxy.get_property::<String>("Id")? != drive.drive_id
            || drive_proxy.get_property::<u64>("TimeDetected")? != drive.drive_time
        {
            bail!("the drive has changed");
        }
    }
    Ok(path.clone())
}

fn mount_block(bus: &Connection, path: &OwnedObjectPath) -> Result<PathBuf> {
    let fs = Proxy::new(bus, UDISKS, path, FILESYSTEM)?;
    let mounted: String = fs.call("Mount", &(Options::new(),))?;
    Ok(PathBuf::from(mounted))
}

pub fn mount(drive: &Drive) -> Result<PathBuf> {
    let bus = Connection::system()?;
    let path = block(&bus, drive)?;
    if let Some(mounted) = &drive.mountpoint {
        let fs = Proxy::new(&bus, UDISKS, &path, FILESYSTEM)?;
        let mounts: Vec<Vec<u8>> = fs.get_property("MountPoints")?;
        if mounts
            .iter()
            .any(|m| m.strip_suffix(&[0]) == Some(mounted.as_os_str().as_bytes()))
        {
            return Ok(mounted.clone());
        }
        bail!("the mount points have changed");
    }
    mount_block(&bus, &path)
}

pub fn unlock(drive: &Drive, passphrase: &str) -> Result<PathBuf> {
    let bus = Connection::system()?;
    let device = block(&bus, drive)?;
    if !drive.locked() {
        bail!("this volume is not locked");
    }
    let encrypted = Proxy::new(&bus, UDISKS, &device, ENCRYPTED)?;
    if encrypted
        .get_property::<OwnedObjectPath>("CleartextDevice")?
        .as_str()
        != "/"
    {
        bail!("the encrypted volume is already unlocked");
    }
    let clear: OwnedObjectPath = encrypted.call("Unlock", &(passphrase, Options::new()))?;
    let snapshot = objects(&bus)?;
    let current = snapshot
        .get(&device)
        .and_then(|v| v.get(ENCRYPTED))
        .and_then(|v| property::<OwnedObjectPath>(v, "CleartextDevice"));
    let clear_block = snapshot
        .get(&clear)
        .and_then(|v| v.get(BLOCK))
        .context("the unlocked volume disappeared")?;
    if current.as_ref() != Some(&clear)
        || property::<OwnedObjectPath>(clear_block, "CryptoBackingDevice").as_ref() != Some(&device)
        || property::<bool>(clear_block, "HintIgnore") != Some(false)
        || block(&bus, drive)? != device
    {
        bail!("the encrypted volume changed during unlock");
    }
    let fs = snapshot
        .get(&clear)
        .and_then(|v| v.get(FILESYSTEM))
        .context("the unlocked volume does not contain a recognized filesystem")?;
    let mounts = mountpoints(fs).context("invalid mount points for unlocked volume")?;
    match mounts.as_slice() {
        [] => mount_block(&bus, &clear),
        [path] if !protected_mount(path) => Ok(path.clone()),
        _ => bail!("the unlocked volume has unexpected mount points"),
    }
}

fn unmount_block(
    bus: &Connection,
    path: &OwnedObjectPath,
    expected: &Path,
    drive: &Drive,
) -> Result<()> {
    let fs = Proxy::new(bus, UDISKS, path, FILESYSTEM)?;
    let mounts: Vec<Vec<u8>> = fs.get_property("MountPoints")?;
    if mounts.len() != 1
        || mounts[0].strip_suffix(&[0]) != Some(expected.as_os_str().as_bytes())
        || protected_mount(expected)
        || !drive.same_mount(&mountinfo::MountTable::read()?)
    {
        bail!("the mount points have changed or the drive has multiple mounts");
    }
    fs.call::<_, _, ()>("Unmount", &(Options::new(),))?;
    if mountinfo::MountTable::read()?
        .records()
        .iter()
        .any(|record| record.mountpoint == expected)
    {
        bail!("the volume is still mounted");
    }
    Ok(())
}

pub fn unmount(drive: &Drive) -> Result<()> {
    let plan = safety::plan(drive, Removal::Unmount)?;
    let bus = Connection::system()?;
    let path = block(&bus, drive)?;
    let expected = plan.roots.first().context("not mounted")?;
    unmount_block(&bus, &path, expected, drive)
}

pub fn eject(drive: &Drive) -> Result<()> {
    let plan = safety::plan(drive, Removal::Eject)?;
    let bus = Connection::system()?;
    let path = block(&bus, drive)?;
    let physical: OwnedObjectPath = if drive.unlocked {
        Proxy::new(&bus, UDISKS, &path, BLOCK)?.get_property("CryptoBackingDevice")?
    } else {
        path.clone()
    };
    let disk = Proxy::new(&bus, UDISKS, &drive.physical, DISK)?;
    let method = if disk.get_property::<bool>("Ejectable")? {
        "Eject"
    } else if disk.get_property::<bool>("CanPowerOff")? {
        "PowerOff"
    } else {
        bail!("this drive only supports unmounting");
    };
    if let Some(expected) = plan.roots.first() {
        unmount_block(&bus, &path, expected, drive)?;
    }
    let after = safety::recheck(drive, Removal::Eject)?;
    if !after.roots.is_empty() {
        bail!("the volume is still mounted");
    }
    if drive.unlocked {
        if block(&bus, drive)? != path {
            bail!("the encrypted volume changed during removal");
        }
        let encrypted = Proxy::new(&bus, UDISKS, &physical, ENCRYPTED)?;
        encrypted.call::<_, _, ()>("Lock", &(Options::new(),))?;
    }
    safety::guard(drive)?;
    disk.call::<_, _, ()>(method, &(Options::new(),))?;
    Ok(())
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

pub(crate) fn takes_windows_names_only(folder: &Path) -> bool {
    let (Ok(folder), Ok(text)) = (
        folder.canonicalize(),
        std::fs::read_to_string("/proc/self/mounts"),
    ) else {
        return false;
    };
    mount_fstype(&text, &folder).is_some_and(|fstype| WINDOWS_NAME_FSTYPES.contains(&fstype))
}

fn mount_fstype<'a>(mounts: &'a str, path: &Path) -> Option<&'a str> {
    let mut best: Option<(usize, &str)> = None;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace().skip(1);
        let (Some(mount), Some(fstype)) = (parts.next(), parts.next()) else {
            continue;
        };
        let mount = decode_mount(mount.as_bytes());
        if path.starts_with(&mount) && best.is_none_or(|(len, _)| mount.as_os_str().len() >= len) {
            best = Some((mount.as_os_str().len(), fstype));
        }
    }
    best.map(|(_, fstype)| fstype)
}

pub(crate) fn local_fstype(fstype: &str) -> bool {
    fstype != "autofs"
        && !NETWORK_FSTYPES.contains(&fstype)
        && fstype != "fuse"
        && !fstype.starts_with("fuse.")
}

pub(crate) fn trash_disabled(path: &Path) -> bool {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    notrash_mount(&mounts, path)
}

fn notrash_mount(mounts: &str, path: &Path) -> bool {
    let mut best: Option<(usize, bool)> = None;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let _device = parts.next();
        let (Some(mount), Some(_fstype), Some(options)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let mount = decode_mount(mount.as_bytes());
        if path.starts_with(&mount)
            && best.is_none_or(|(length, _)| mount.as_os_str().len() >= length)
        {
            best = Some((
                mount.as_os_str().len(),
                options.split(',').any(|option| option == "x-gvfs-notrash"),
            ));
        }
    }
    best.is_some_and(|(_, disabled)| disabled)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn notrash_mount_option_applies_to_its_mount_and_not_others() {
        let mounts = "/dev/sdb1 /media/bus vfat rw,x-gvfs-notrash 0 0\n\
                      /dev/sdc1 /media/home ext4 rw 0 0\n\
                      /dev/sdd1 /media/encoded\\040drive exfat rw,x-gvfs-notrash 0 0\n";
        assert!(notrash_mount(mounts, Path::new("/media/bus/item")));
        assert!(notrash_mount(
            mounts,
            Path::new("/media/encoded drive/item")
        ));
        assert!(!notrash_mount(mounts, Path::new("/media/home/item")));
    }

    #[test]
    fn network_mounts_recognizes_fuse_and_kernel_shares_and_deduplicates_cifs_children() {
        let raw = b"30 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            41 30 0:51 / /mnt/sshbox rw - fuse.sshfs alice@box:/srv rw\n\
            42 30 0:52 / /run/user/1000/tally/mounts/cloud-gdrive rw - fuse.rclone gdrive: rw\n\
            43 30 0:53 / /run/user/1000/gvfs/sftp:host=a rw - fuse.gvfsd-fuse gvfsd-fuse rw\n\
            44 30 0:54 / /mnt/nas rw - cifs //nas.local/media rw\n\
            45 44 0:55 / /mnt/nas/child rw - cifs //nas.local/media/child rw\n\
            46 30 0:56 / /mnt/nfs rw - nfs4 server:/export rw\n";
        let snapshot = MountSnapshot {
            table: mountinfo::MountTable::parse(raw),
            ..Default::default()
        };
        let mounts = snapshot.network_mounts();
        let names: Vec<(&str, bool)> = mounts
            .iter()
            .map(|m| (m.label.as_str(), m.is_fuse))
            .collect();
        assert_eq!(
            names,
            vec![
                ("cloud-gdrive", true),
                ("nas", false),
                ("nfs", false),
                ("sshbox", true),
            ]
        );
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    #[test]
    fn a_reused_mountpoint_invalidates_the_previous_volume() {
        let path = decode_mount(br"/media/My\040Drive\134A\011B");
        assert_eq!(path, Path::new("/media/My Drive\\A\tB"));
        let snapshot = |id| MountSnapshot {
            table: mountinfo::MountTable::parse(
                format!("{id} 1 8:17 / /media/My\\040Drive\\134A\\011B rw - ext4 /dev/sdb1 rw\n")
                    .as_bytes(),
            ),
            ..Default::default()
        };
        assert_eq!(snapshot(9).removed(&snapshot(10)), vec![path]);
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    fn portable(name: &str, root: &str, mounted: bool, unmountable: bool) -> Portable {
        Portable {
            name: name.into(),
            root: root.into(),
            mounted,
            unmountable,
        }
    }

    #[test]
    fn portable_roots_cover_their_own_children_only() {
        let root = "mtp://[usb:001,004]/";
        assert!(root_covers(root, root));
        assert!(root_covers(root, "mtp://[usb:001,004]"));
        assert!(root_covers(
            root,
            "mtp://[usb:001,004]/Internal storage/DCIM/"
        ));
        assert!(!root_covers(root, "mtp://[usb:001,005]/"));
        assert!(!root_covers(root, "mtp://[usb:001,0041]/"));
        assert!(!root_covers(root, "gphoto2://[usb:001,004]/"));
        assert!(!root_covers(root, "sftp://host/"));
        let store = "gphoto2://[usb:001,004]/store_00010001/";
        assert!(root_covers(
            store,
            "gphoto2://[usb:001,004]/store_00010001/a"
        ));
        assert!(!root_covers(
            store,
            "gphoto2://[usb:001,004]/store_00010002/"
        ));
        assert!(same_root(root, "MTP://[usb:001,004]"));
    }

    #[test]
    fn a_volume_and_its_mount_collapse_to_one_mounted_row() {
        let mut set = PortableSet::default();
        set.volume("Pixel", "mtp://[usb:001,004]/");
        set.volume("Pixel", "mtp://[usb:001,004]/");
        set.mount("Pixel storage", "mtp://[usb:001,004]/", true);
        set.volume("Camera", "gphoto2://[usb:001,005]/");
        set.volume("Share", "sftp://host/");
        set.mount("Server", "sftp://host/", true);
        assert_eq!(
            set.finish(),
            vec![
                portable("Camera", "gphoto2://[usb:001,005]/", false, false),
                portable("Pixel storage", "mtp://[usb:001,004]/", true, true),
            ]
        );
    }

    #[test]
    fn apple_document_services_keep_their_own_roots() {
        let mut set = PortableSet::default();
        set.volume("Documents", "afc://fixture:3");
        set.mount("Documents", "afc://fixture:3/", true);
        set.mount("Media", "afc://fixture/", false);
        let devices = set.finish();
        assert_eq!(devices.len(), 2);
        let location = crate::location::Location::from_input("afc://fixture:3/App/Documents", None);
        assert!(location.is_remote());
        assert!(root_covers("afc://fixture:3/", &location.uri()));
        assert!(!root_covers("afc://fixture/", &location.uri()));
        assert!(!root_covers("afc://fixture:30/", &location.uri()));
    }

    #[test]
    fn camera_storage_paths_remain_case_sensitive() {
        let mut set = PortableSet::default();
        set.volume("Photos", "gphoto2://camera/Photos/");
        set.mount("Photos", "GPHOTO2://camera/Photos", true);
        set.mount("photos", "gphoto2://camera/photos/", true);
        let rows = set.finish();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.mounted));
    }

    #[test]
    fn connected_roots_are_only_the_mounted_portable_ones() {
        let volumes = DesktopVolumes {
            portable: vec![
                portable("Pixel", "mtp://[usb:001,004]/", true, true),
                portable("Camera", "gphoto2://[usb:001,005]/", false, false),
            ],
            ..DesktopVolumes::default()
        };
        assert_eq!(volumes.connected_portable(), ["mtp://[usb:001,004]/"]);
    }

    #[test]
    fn disconnect_is_offered_only_while_mounted_and_unmountable() {
        for (mounted, unmountable, expected) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let drive = portable_drive(&portable(
                "Pixel",
                "mtp://[usb:001,004]/",
                mounted,
                unmountable,
            ));
            assert_eq!(drive.can_disconnect(), expected);
            assert!(!drive.can_unmount());
            assert!(!drive.can_eject());
            assert_eq!(drive.mounted(), mounted);
            assert_eq!(drive.root_uri(), Some("mtp://[usb:001,004]/"));
            assert_eq!(drive.subtitle(), "Portable device");
        }
        let camera = portable_drive(&portable(
            "Camera",
            "gphoto2://[usb:001,005]/",
            false,
            false,
        ));
        assert_eq!(camera.subtitle(), "Camera");
    }
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    #[test]
    fn ignored_boot_partition_stays_hidden_even_on_an_ejectable_drive() {
        let disk = OwnedObjectPath::try_from("/disk").unwrap();
        let objects = HashMap::from([(
            disk.clone(),
            HashMap::from([(
                DISK.into(),
                HashMap::from([
                    ("Removable".into(), true.into()),
                    ("Ejectable".into(), true.into()),
                ]),
            )]),
        )]);
        let block = HashMap::from([
            (
                "Device".into(),
                OwnedValue::try_from(Value::from(b"/dev/test1\0".to_vec())).unwrap(),
            ),
            (
                "Drive".into(),
                OwnedValue::try_from(Value::from(disk)).unwrap(),
            ),
            (
                "CryptoBackingDevice".into(),
                OwnedValue::try_from(Value::from(OwnedObjectPath::try_from("/").unwrap())).unwrap(),
            ),
            ("HintIgnore".into(), false.into()),
            ("ReadOnly".into(), false.into()),
            ("Size".into(), 1024u64.into()),
            (
                "IdType".into(),
                OwnedValue::try_from(Value::from("vfat")).unwrap(),
            ),
            (
                "IdUUID".into(),
                OwnedValue::try_from(Value::from("1234")).unwrap(),
            ),
        ]);
        let fs = HashMap::from([(
            "MountPoints".into(),
            OwnedValue::try_from(Value::from(Vec::<Vec<u8>>::new())).unwrap(),
        )]);
        let mut interfaces = HashMap::from([(BLOCK.into(), block), (FILESYSTEM.into(), fs)]);
        let names = HashMap::from([(PathBuf::from("/dev/test1"), "Boot".into())]);
        let drive = volume(&objects, &interfaces, &names, &Default::default()).unwrap();
        assert!(drive.can_eject());
        assert!(!drive.can_unmount());
        interfaces
            .get_mut(BLOCK)
            .unwrap()
            .insert("HintIgnore".into(), true.into());
        assert!(volume(&objects, &interfaces, &names, &Default::default()).is_none());
    }
}
