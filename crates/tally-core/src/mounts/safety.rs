use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

use super::mountinfo::{MountRecord, MountTable};
use super::{
    BLOCK, DISK, ENCRYPTED, FILESYSTEM, Properties, SWAPSPACE, UDISKS, device_path, mountpoints,
    objects, protected_mount, resolve,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    Unmount,
    Eject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NotMounted,
    MultipleMounts,
    NestedMount,
    SiblingMounted,
    SystemMount,
    ActiveSwap,
    OpenEncrypted,
    NotRemovable,
    NotEjectable,
    Portable,
    Changed,
    Unavailable,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Self::NotMounted => "This volume is not mounted",
            Self::MultipleMounts => "This volume has more than one active mount",
            Self::NestedMount => "Another volume is mounted inside this one",
            Self::SiblingMounted => "Other volumes on this drive are still mounted",
            Self::SystemMount => "This drive contains a system mount",
            Self::ActiveSwap => "A swap area on this drive is active",
            Self::OpenEncrypted => "An encrypted volume on this drive is still unlocked",
            Self::NotRemovable => "This drive is not removable",
            Self::NotEjectable => "This drive only supports unmounting",
            Self::Portable => "Portable devices do not use block removal",
            Self::Changed => "The drive has changed",
            Self::Unavailable => "Drive information is unavailable",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.text())
    }
}

impl std::error::Error for Reason {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootKind {
    Selected,
    Sibling,
    Nested,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyRoot {
    pub path: PathBuf,
    pub fstype: String,
    pub device: Option<PathBuf>,
    pub kind: RootKind,
    pub system: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Busy {
    pub removal: Removal,
    pub device: PathBuf,
    pub reason: Reason,
    pub roots: Vec<BusyRoot>,
}

impl Busy {
    fn new(removal: Removal, device: &Path, reason: Reason) -> Self {
        Self {
            removal,
            device: device.to_path_buf(),
            reason,
            roots: Vec::new(),
        }
    }

    fn roots(mut self, roots: Vec<BusyRoot>) -> Self {
        self.roots = roots;
        self
    }
}

impl fmt::Display for Busy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason.text())?;
        if !self.roots.is_empty() {
            formatter.write_str(": ")?;
            for (index, root) in self.roots.iter().enumerate() {
                if index > 0 {
                    formatter.write_str(", ")?;
                }
                write!(formatter, "{}", root.path.display())?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for Busy {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovalPlan {
    pub removal: Removal,
    pub device: PathBuf,
    pub roots: Vec<PathBuf>,
    pub disk_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub process: String,
    pub root: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HolderReport {
    pub holders: Vec<Holder>,
    pub complete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VolumeFacts {
    pub device: PathBuf,
    pub parent: Option<PathBuf>,
    pub number: u64,
    pub uuid: String,
    pub block_id: String,
    pub fstype: String,
    pub mounts: Vec<PathBuf>,
    pub filesystem: bool,
    pub system: bool,
    pub swap: bool,
    pub encrypted_open: bool,
    pub physical: String,
    pub drive_id: String,
    pub drive_time: u64,
    pub removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
}

pub(crate) struct Scan {
    pub selected: VolumeFacts,
    pub volumes: Vec<VolumeFacts>,
}

pub fn plan(drive: &super::Drive, removal: Removal) -> Result<RemovalPlan, Busy> {
    let plan = recheck(drive, removal)?;
    let table =
        MountTable::read().map_err(|_| Busy::new(removal, &drive.device, Reason::Unavailable))?;
    if drive.mountpoint != plan.roots.first().cloned() || !drive.same_mount(&table) {
        return Err(Busy::new(removal, &drive.device, Reason::Changed));
    }
    Ok(plan)
}

pub(crate) fn recheck(drive: &super::Drive, removal: Removal) -> Result<RemovalPlan, Busy> {
    if drive.root_uri().is_some() {
        return Err(Busy::new(removal, &drive.device, Reason::Portable));
    }
    let table =
        MountTable::read().map_err(|_| Busy::new(removal, &drive.device, Reason::Unavailable))?;
    let scan = scan(drive).map_err(|reason| Busy::new(removal, &drive.device, reason))?;
    evaluate(removal, &scan.selected, &scan.volumes, &table)
}

pub(crate) fn guard(drive: &super::Drive) -> Result<(), Busy> {
    let bus = Connection::system()
        .map_err(|_| Busy::new(Removal::Eject, &drive.device, Reason::Unavailable))?;
    let disk = Proxy::new(&bus, UDISKS, &drive.physical, DISK)
        .map_err(|_| Busy::new(Removal::Eject, &drive.device, Reason::Unavailable))?;
    if disk.get_property::<String>("Id").ok() != Some(drive.drive_id.clone())
        || disk.get_property::<u64>("TimeDetected").ok() != Some(drive.drive_time)
    {
        return Err(Busy::new(Removal::Eject, &drive.device, Reason::Changed));
    }
    let table = MountTable::read()
        .map_err(|_| Busy::new(Removal::Eject, &drive.device, Reason::Unavailable))?;
    let objects =
        objects(&bus).map_err(|_| Busy::new(Removal::Eject, &drive.device, Reason::Unavailable))?;
    let volumes: Vec<_> = objects
        .keys()
        .filter_map(|object| facts(&objects, object))
        .filter(|volume| volume.physical == drive.physical.as_str())
        .filter(|volume| volume.filesystem || volume.swap || volume.encrypted_open)
        .collect();
    if volumes.iter().any(|volume| volume.system) {
        return Err(
            Busy::new(Removal::Eject, &drive.device, Reason::SystemMount)
                .roots(others_busy(&volumes.iter().collect::<Vec<_>>(), &table)),
        );
    }
    let roots: Vec<_> = volumes
        .iter()
        .flat_map(|volume| volume_roots(volume, &table))
        .collect();
    if !roots.is_empty() {
        return Err(
            Busy::new(Removal::Eject, &drive.device, Reason::SiblingMounted)
                .roots(others_busy(&volumes.iter().collect::<Vec<_>>(), &table)),
        );
    }
    if volumes.iter().any(|volume| volume.swap) {
        return Err(Busy::new(Removal::Eject, &drive.device, Reason::ActiveSwap));
    }
    if volumes.iter().any(|volume| volume.encrypted_open) {
        return Err(Busy::new(
            Removal::Eject,
            &drive.device,
            Reason::OpenEncrypted,
        ));
    }
    Ok(())
}

pub(crate) fn scan(drive: &super::Drive) -> Result<Scan, Reason> {
    let bus = Connection::system().map_err(|_| Reason::Unavailable)?;
    let objects = objects(&bus).map_err(|_| Reason::Unavailable)?;
    let path = resolve(&bus, &drive.device).map_err(|_| Reason::Changed)?;
    let selected = facts(&objects, &path).ok_or(Reason::Changed)?;
    if selected.uuid != drive.uuid
        || selected.number != drive.number
        || selected.block_id != drive.block_id
        || selected.physical != drive.physical.as_str()
        || selected.drive_id != drive.drive_id
        || selected.drive_time != drive.drive_time
        || selected.parent.as_deref() != drive.parent_device.as_deref()
        || selected.parent.is_some() != drive.unlocked
    {
        return Err(Reason::Changed);
    }
    let volumes = objects
        .keys()
        .filter_map(|object| {
            let volume = facts(&objects, object)?;
            (volume.physical == selected.physical
                && (volume.filesystem || volume.swap || volume.encrypted_open))
                .then_some(volume)
        })
        .collect();
    Ok(Scan { selected, volumes })
}

pub(crate) fn evaluate(
    removal: Removal,
    selected: &VolumeFacts,
    volumes: &[VolumeFacts],
    table: &MountTable,
) -> Result<RemovalPlan, Busy> {
    let selected_roots = volume_roots(selected, table);
    let others: Vec<_> = volumes
        .iter()
        .filter(|volume| volume.device != selected.device)
        .filter(|volume| selected.parent.as_ref() != Some(&volume.device))
        .collect();
    let mut disk_roots = selected_roots.clone();
    for volume in &others {
        disk_roots.extend(volume_roots(volume, table));
    }
    disk_roots.sort();
    disk_roots.dedup();

    match removal {
        Removal::Unmount => {
            if selected_roots.is_empty() {
                return Err(Busy::new(removal, &selected.device, Reason::NotMounted));
            }
            if selected.system || selected_roots.iter().any(|root| protected_mount(root)) {
                return Err(Busy::new(removal, &selected.device, Reason::SystemMount)
                    .roots(selected_busy(selected, &selected_roots, table)));
            }
            if selected_roots.len() > 1 {
                return Err(Busy::new(removal, &selected.device, Reason::MultipleMounts)
                    .roots(selected_busy(selected, &selected_roots, table)));
            }
            let nested = nested_busy(&selected_roots[0], table);
            if !nested.is_empty() {
                return Err(Busy::new(removal, &selected.device, Reason::NestedMount).roots(nested));
            }
            Ok(RemovalPlan {
                removal,
                device: selected.device.clone(),
                roots: selected_roots,
                disk_roots,
            })
        }
        Removal::Eject => {
            if selected.physical == "/" || selected.drive_time == 0 {
                return Err(Busy::new(removal, &selected.device, Reason::Changed));
            }
            if !selected.removable {
                return Err(Busy::new(removal, &selected.device, Reason::NotRemovable));
            }
            if !(selected.ejectable || selected.can_power_off) {
                return Err(Busy::new(removal, &selected.device, Reason::NotEjectable));
            }
            if selected.system || selected_roots.iter().any(|root| protected_mount(root)) {
                return Err(Busy::new(removal, &selected.device, Reason::SystemMount)
                    .roots(selected_busy(selected, &selected_roots, table)));
            }
            if selected_roots.len() > 1 {
                return Err(Busy::new(removal, &selected.device, Reason::MultipleMounts)
                    .roots(selected_busy(selected, &selected_roots, table)));
            }
            if let Some(root) = selected_roots.first() {
                let nested = nested_busy(root, table);
                if !nested.is_empty() {
                    return Err(
                        Busy::new(removal, &selected.device, Reason::NestedMount).roots(nested)
                    );
                }
            }
            if others.iter().any(|volume| volume.system) {
                return Err(Busy::new(removal, &selected.device, Reason::SystemMount)
                    .roots(others_busy(&others, table)));
            }
            let sibling_roots: Vec<_> = others
                .iter()
                .flat_map(|volume| volume_roots(volume, table))
                .collect();
            if !sibling_roots.is_empty() {
                return Err(Busy::new(removal, &selected.device, Reason::SiblingMounted)
                    .roots(others_busy(&others, table)));
            }
            if others.iter().any(|volume| volume.swap) {
                return Err(Busy::new(removal, &selected.device, Reason::ActiveSwap));
            }
            if others.iter().any(|volume| volume.encrypted_open) {
                return Err(Busy::new(removal, &selected.device, Reason::OpenEncrypted));
            }
            Ok(RemovalPlan {
                removal,
                device: selected.device.clone(),
                roots: selected_roots,
                disk_roots,
            })
        }
    }
}

pub fn holders(roots: &[PathBuf]) -> HolderReport {
    if roots.is_empty() {
        return HolderReport {
            complete: true,
            holders: Vec::new(),
        };
    }
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return HolderReport {
            complete: false,
            holders: Vec::new(),
        };
    };
    let mut complete = true;
    let mut holders = BTreeSet::new();
    for process in processes.flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let process_dir = process.path();
        let name = std::fs::read_to_string(process_dir.join("comm"))
            .map(|name| clean_name(&name))
            .unwrap_or_default();
        let mut found = BTreeSet::new();
        for link in [
            process_dir.join("cwd"),
            process_dir.join("root"),
            process_dir.join("exe"),
        ] {
            if let Some(root) = held_root(&link, roots) {
                found.insert(root);
            }
        }
        match std::fs::read_dir(process_dir.join("fd")) {
            Ok(descriptors) => {
                for descriptor in descriptors.flatten() {
                    if let Some(root) = held_root(&descriptor.path(), roots) {
                        found.insert(root);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                complete = false;
            }
            Err(_) => {}
        }
        for root in found {
            holders.insert((root, pid, name.clone()));
        }
    }
    HolderReport {
        complete,
        holders: holders
            .into_iter()
            .map(|(root, pid, process)| Holder { pid, process, root })
            .collect(),
    }
}

fn held_root(link: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    roots
        .iter()
        .filter(|root| target.starts_with(root))
        .max_by_key(|root| root.as_os_str().len())
        .cloned()
}

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|character| !character.is_control())
        .take(64)
        .collect()
}

fn facts(objects: &super::Objects, path: &OwnedObjectPath) -> Option<VolumeFacts> {
    let interfaces = objects.get(path)?;
    let block = interfaces.get(BLOCK)?;
    let device = device_path(block)?;
    let backing = property::<OwnedObjectPath>(block, "CryptoBackingDevice")
        .filter(|object| object.as_str() != "/");
    let parent = backing
        .as_ref()
        .and_then(|object| objects.get(object))
        .and_then(|interfaces| interfaces.get(BLOCK))
        .and_then(device_path);
    let physical_block = physical_block(objects, path)?;
    let drive = property::<OwnedObjectPath>(physical_block, "Drive")?;
    let disk = objects.get(&drive).and_then(|object| object.get(DISK));
    let capability = |key| {
        disk.and_then(|disk| property::<bool>(disk, key))
            .unwrap_or(false)
    };
    let mounts = match interfaces.get(FILESYSTEM) {
        Some(fs) => mountpoints(fs)?,
        None => Vec::new(),
    };
    Some(VolumeFacts {
        device,
        parent,
        number: property::<u64>(block, "DeviceNumber").unwrap_or(0),
        uuid: property::<String>(block, "IdUUID").unwrap_or_default(),
        block_id: property::<String>(block, "Id").unwrap_or_default(),
        fstype: property::<String>(block, "IdType").unwrap_or_default(),
        system: property::<bool>(physical_block, "HintSystem").unwrap_or(false)
            || property::<bool>(block, "HintSystem").unwrap_or(false)
            || mounts.iter().any(|mount| protected_mount(mount)),
        mounts,
        filesystem: interfaces.contains_key(FILESYSTEM),
        swap: interfaces
            .get(SWAPSPACE)
            .and_then(|swap| property::<bool>(swap, "Active"))
            .unwrap_or(false),
        encrypted_open: interfaces
            .get(ENCRYPTED)
            .and_then(|encrypted| property::<OwnedObjectPath>(encrypted, "CleartextDevice"))
            .is_some_and(|clear| clear.as_str() != "/"),
        physical: drive.as_str().to_owned(),
        drive_id: disk
            .and_then(|disk| property::<String>(disk, "Id"))
            .unwrap_or_default(),
        drive_time: disk
            .and_then(|disk| property::<u64>(disk, "TimeDetected"))
            .unwrap_or(0),
        removable: capability("Removable") || capability("MediaRemovable"),
        ejectable: capability("Ejectable"),
        can_power_off: capability("CanPowerOff"),
    })
}

fn physical_block<'a>(
    objects: &'a super::Objects,
    path: &OwnedObjectPath,
) -> Option<&'a Properties> {
    let mut current = path.clone();
    for _ in 0..8 {
        let block = objects.get(&current)?.get(BLOCK)?;
        let backing = property::<OwnedObjectPath>(block, "CryptoBackingDevice");
        match backing {
            Some(backing) if backing.as_str() != "/" => current = backing,
            _ => return Some(block),
        }
    }
    None
}

fn property<T: TryFrom<zbus::zvariant::OwnedValue>>(
    properties: &Properties,
    name: &str,
) -> Option<T> {
    properties.get(name)?.try_clone().ok()?.try_into().ok()
}

fn volume_roots(volume: &VolumeFacts, table: &MountTable) -> Vec<PathBuf> {
    let mut roots: Vec<_> = volume.mounts.clone();
    roots.extend(
        table
            .for_device(&volume.device, volume.parent.as_deref(), volume.number)
            .into_iter()
            .map(|record| record.mountpoint.clone()),
    );
    roots.sort();
    roots.dedup();
    roots
}

fn selected_busy(volume: &VolumeFacts, roots: &[PathBuf], table: &MountTable) -> Vec<BusyRoot> {
    roots
        .iter()
        .map(|root| busy_root(root, volume, RootKind::Selected, table))
        .collect()
}

fn others_busy(volumes: &[&VolumeFacts], table: &MountTable) -> Vec<BusyRoot> {
    let mut roots: Vec<_> = volumes
        .iter()
        .flat_map(|volume| {
            volume_roots(volume, table)
                .into_iter()
                .map(|root| busy_root(&root, volume, RootKind::Sibling, table))
                .collect::<Vec<_>>()
        })
        .collect();
    roots.sort_by(|left, right| left.path.cmp(&right.path));
    roots
}

fn nested_busy(root: &Path, table: &MountTable) -> Vec<BusyRoot> {
    let mut roots: Vec<_> = table
        .under(root)
        .into_iter()
        .map(|record| BusyRoot {
            path: record.mountpoint.clone(),
            fstype: record.fstype.clone(),
            device: Some(record.source.clone()),
            kind: RootKind::Nested,
            system: protected_mount(&record.mountpoint),
        })
        .collect();
    roots.sort_by(|left, right| left.path.cmp(&right.path));
    roots
}

fn busy_root(root: &Path, volume: &VolumeFacts, kind: RootKind, table: &MountTable) -> BusyRoot {
    if let Some(record) = table
        .records()
        .iter()
        .find(|record| record.mountpoint == root)
    {
        return from_record(record, kind);
    }
    BusyRoot {
        path: root.to_path_buf(),
        fstype: volume.fstype.clone(),
        device: Some(volume.device.clone()),
        kind,
        system: volume.system || protected_mount(root),
    }
}

fn from_record(record: &MountRecord, kind: RootKind) -> BusyRoot {
    BusyRoot {
        path: record.mountpoint.clone(),
        fstype: record.fstype.clone(),
        device: Some(record.source.clone()),
        kind,
        system: protected_mount(&record.mountpoint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udisks_partitions_share_their_drive_including_encrypted_children() {
        use zbus::zvariant::{OwnedValue, Value};
        let id = |s: &str| OwnedObjectPath::try_from(s).unwrap();
        let mut objects = super::super::Objects::new();
        for (path, dev, backing, drive) in [
            ("/first", "/dev/sdb1", "/", "/disk"),
            ("/second", "/dev/sdb2", "/", "/disk"),
            ("/cleartext", "/dev/dm-1", "/second", "/"),
            ("/other", "/dev/sdc1", "/", "/other_disk"),
        ] {
            let mut block = Properties::new();
            block.insert(
                "Device".into(),
                OwnedValue::try_from(Value::from(format!("{dev}\0").into_bytes())).unwrap(),
            );
            block.insert(
                "Drive".into(),
                OwnedValue::try_from(Value::from(id(drive))).unwrap(),
            );
            block.insert(
                "CryptoBackingDevice".into(),
                OwnedValue::try_from(Value::from(id(backing))).unwrap(),
            );
            objects
                .entry(id(path))
                .or_default()
                .insert(BLOCK.into(), block);
        }
        let first = facts(&objects, &id("/first")).unwrap();
        let clear = facts(&objects, &id("/cleartext")).unwrap();
        assert_eq!(first.physical, "/disk");
        assert_eq!(clear.physical, first.physical);
        assert_eq!(clear.parent.as_deref(), Some(Path::new("/dev/sdb2")));
        assert_ne!(
            facts(&objects, &id("/other")).unwrap().physical,
            first.physical
        );
    }

    fn volume(device: &str) -> VolumeFacts {
        VolumeFacts {
            device: PathBuf::from(device),
            number: 123,
            fstype: "ext4".into(),
            filesystem: true,
            physical: "/disk".into(),
            drive_id: "drive".into(),
            drive_time: 7,
            removable: true,
            ejectable: true,
            can_power_off: true,
            ..VolumeFacts::default()
        }
    }

    fn mounted(device: &str, mountpoint: &str) -> VolumeFacts {
        VolumeFacts {
            mounts: vec![PathBuf::from(mountpoint)],
            ..volume(device)
        }
    }

    fn table() -> MountTable {
        MountTable::parse(
            b"36 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n\
              37 36 8:18 / /run/media/me/photos rw - ext4 /dev/sdb2 rw\n",
        )
    }

    fn bind_table() -> MountTable {
        MountTable::parse(
            b"36 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n\
              37 36 8:18 / /run/media/me/photos rw - ext4 /dev/sdb2 rw\n\
              38 36 8:17 /photos /run/media/me/disk/photos rw - ext4 /dev/sdb1 rw\n",
        )
    }

    #[test]
    fn a_single_mount_is_safe_to_unmount() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let plan = evaluate(
            Removal::Unmount,
            &selected,
            std::slice::from_ref(&selected),
            &table(),
        )
        .unwrap();
        assert_eq!(plan.roots, [Path::new("/run/media/me/disk")]);
        assert_eq!(plan.removal, Removal::Unmount);
    }

    #[test]
    fn bind_and_subvolume_mounts_block_unmount_and_are_reported() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let busy = evaluate(
            Removal::Unmount,
            &selected,
            std::slice::from_ref(&selected),
            &bind_table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::MultipleMounts);
        assert_eq!(
            busy.roots
                .iter()
                .map(|root| root.path.as_path())
                .collect::<Vec<_>>(),
            [
                Path::new("/run/media/me/disk"),
                Path::new("/run/media/me/disk/photos")
            ]
        );
    }

    #[test]
    fn a_mount_inside_a_volume_blocks_unmount() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let table = MountTable::parse(
            b"36 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n\
              37 36 8:18 / /run/media/me/disk/nested rw - ext4 /dev/sdc1 rw\n",
        );
        let busy = evaluate(
            Removal::Unmount,
            &selected,
            std::slice::from_ref(&selected),
            &table,
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::NestedMount);
        assert_eq!(busy.roots[0].kind, RootKind::Nested);
    }

    #[test]
    fn a_protected_mount_is_never_unmounted() {
        let selected = mounted("/dev/sdb1", "/");
        let busy = evaluate(
            Removal::Unmount,
            &selected,
            std::slice::from_ref(&selected),
            &MountTable::default(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::SystemMount);
    }

    #[test]
    fn a_single_volume_drive_can_be_ejected() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let plan = evaluate(
            Removal::Eject,
            &selected,
            std::slice::from_ref(&selected),
            &MountTable::parse(b"36 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n"),
        )
        .unwrap();
        assert_eq!(plan.roots, [Path::new("/run/media/me/disk")]);
    }

    #[test]
    fn a_mounted_sibling_blocks_eject_but_not_its_own_unmount() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let sibling = mounted("/dev/sdb2", "/run/media/me/photos");
        let busy = evaluate(
            Removal::Eject,
            &selected,
            &[selected.clone(), sibling],
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::SiblingMounted);
        assert_eq!(busy.roots[0].path, Path::new("/run/media/me/photos"));
        assert_eq!(busy.roots[0].kind, RootKind::Sibling);
    }

    #[test]
    fn active_swap_and_open_encryption_block_eject() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let mut swap = volume("/dev/sdb3");
        swap.swap = true;
        let busy = evaluate(
            Removal::Eject,
            &selected,
            &[selected.clone(), swap],
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::ActiveSwap);

        let mut encrypted = volume("/dev/sdb4");
        encrypted.encrypted_open = true;
        let busy = evaluate(
            Removal::Eject,
            &selected,
            &[selected.clone(), encrypted],
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::OpenEncrypted);
    }

    #[test]
    fn a_locked_unmounted_drive_can_still_be_ejected() {
        let selected = volume("/dev/sdb1");
        let plan = evaluate(
            Removal::Eject,
            &selected,
            std::slice::from_ref(&selected),
            &MountTable::default(),
        )
        .unwrap();
        assert!(plan.roots.is_empty());
    }

    #[test]
    fn a_non_removable_drive_is_never_ejected() {
        let selected = VolumeFacts {
            removable: false,
            ..mounted("/dev/sdb1", "/run/media/me/disk")
        };
        let busy = evaluate(
            Removal::Eject,
            &selected,
            std::slice::from_ref(&selected),
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::NotRemovable);
    }

    #[test]
    fn an_uncertain_drive_identity_blocks_eject() {
        let selected = VolumeFacts {
            physical: "/".into(),
            ..mounted("/dev/sdb1", "/run/media/me/disk")
        };
        let busy = evaluate(
            Removal::Eject,
            &selected,
            std::slice::from_ref(&selected),
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::Changed);
    }

    #[test]
    fn a_system_sibling_blocks_eject_even_when_it_is_unmounted() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let system = VolumeFacts {
            system: true,
            ..volume("/dev/sdb2")
        };
        let busy = evaluate(
            Removal::Eject,
            &selected,
            &[selected.clone(), system],
            &table(),
        )
        .unwrap_err();
        assert_eq!(busy.reason, Reason::SystemMount);
    }

    #[test]
    fn process_names_never_keep_control_characters() {
        assert_eq!(clean_name("camera\nreader\0helper"), "camerareaderhelper");
    }

    #[test]
    fn a_held_path_uses_the_most_specific_root() {
        let roots = [
            PathBuf::from("/run/media/me/disk"),
            PathBuf::from("/run/media/me/disk/photos"),
        ];
        assert_eq!(
            roots
                .iter()
                .filter(|root| Path::new("/run/media/me/disk/photos/a.jpg").starts_with(root))
                .max_by_key(|root| root.as_os_str().len()),
            Some(&PathBuf::from("/run/media/me/disk/photos"))
        );
    }

    #[test]
    fn busy_diagnostics_only_name_mount_roots() {
        let selected = mounted("/dev/sdb1", "/run/media/me/disk");
        let sibling = mounted("/dev/sdb2", "/run/media/me/photos");
        let busy = evaluate(
            Removal::Eject,
            &selected,
            &[selected.clone(), sibling],
            &table(),
        )
        .unwrap_err();
        let text = busy.to_string();
        assert!(text.contains("/run/media/me/photos"));
        assert!(!text.contains("/dev/sdb2"));
    }
}
