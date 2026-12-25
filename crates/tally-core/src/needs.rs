use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::nearby::find_program;

const OS_RELEASE: [&str; 2] = ["/etc/os-release", "/usr/lib/os-release"];
const GVFS_MOUNTS: &str = "gvfs/mounts";
const DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";
const GST_PATH: &str = "GST_PLUGIN_SYSTEM_PATH_1_0";
const GST_DIRS: [&str; 5] = [
    "/usr/lib/gstreamer-1.0",
    "/usr/lib64/gstreamer-1.0",
    "/usr/lib/x86_64-linux-gnu/gstreamer-1.0",
    "/usr/lib/aarch64-linux-gnu/gstreamer-1.0",
    "/usr/local/lib/gstreamer-1.0",
];
const GST_PLUGINS: [(&str, [&str; 4]); 5] = [
    (
        "libgstplayback.so",
        [
            "gst-plugins-base",
            "gstreamer1.0-plugins-base",
            "gstreamer1-plugins-base",
            "gstreamer-plugins-base",
        ],
    ),
    (
        "libgstisomp4.so",
        [
            "gst-plugins-good",
            "gstreamer1.0-plugins-good",
            "gstreamer1-plugins-good",
            "gstreamer-plugins-good",
        ],
    ),
    (
        "libgstmpegtsdemux.so",
        [
            "gst-plugins-bad",
            "gstreamer1.0-plugins-bad",
            "gstreamer1-plugins-bad-free",
            "gstreamer-plugins-bad",
        ],
    ),
    (
        "libgstasf.so",
        [
            "gst-plugins-ugly",
            "gstreamer1.0-plugins-ugly",
            "gstreamer1-plugins-ugly-free",
            "gstreamer-plugins-ugly",
        ],
    ),
    (
        "libgstlibav.so",
        [
            "gst-libav",
            "gstreamer1.0-libav",
            "gstreamer1-plugin-libav",
            "gstreamer-plugins-libav",
        ],
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Arch,
    Debian,
    Fedora,
    Suse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Need {
    Tailscale,
    Rclone,
    Fuse,
    Sshfs,
    Gvfs,
    GvfsSmb,
    GvfsNfs,
    Playback,
    Poppler,
    Heif,
    Avif,
    Ffmpeg,
    Sandbox,
}

const LIBRARY_DIRS: [&str; 5] = [
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/local/lib",
];

fn has_library(name: &str) -> bool {
    LIBRARY_DIRS
        .iter()
        .any(|dir| Path::new(dir).join(name).exists())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Missing(Vec<(Need, Option<String>)>);

impl Missing {
    pub fn look() -> Self {
        Self::of(
            Need::ALL
                .into_iter()
                .filter(|need| !need.present())
                .map(|need| (need, need.command())),
        )
    }

    pub fn of(needs: impl IntoIterator<Item = (Need, Option<String>)>) -> Self {
        Self(needs.into_iter().collect())
    }

    pub fn lacks(&self, need: Need) -> bool {
        self.0.iter().any(|(missing, _)| *missing == need)
    }

    pub fn for_address(&self, uri: &str) -> Option<Need> {
        let need = match uri.split_once("://")?.0.to_ascii_lowercase().as_str() {
            "smb" => Need::GvfsSmb,
            "nfs" => Need::GvfsNfs,
            "sftp" | "ssh" | "ftp" | "ftps" | "ftpis" | "dav" | "davs" => Need::Gvfs,
            _ => return None,
        };
        [Need::Gvfs, need]
            .into_iter()
            .find(|need| self.lacks(*need))
    }

    pub fn command(&self, need: Need) -> Option<&str> {
        self.0
            .iter()
            .find(|(missing, _)| *missing == need)
            .and_then(|(_, command)| command.as_deref())
    }
}

impl Need {
    const ALL: [Self; 13] = [
        Self::Tailscale,
        Self::Rclone,
        Self::Fuse,
        Self::Sshfs,
        Self::Gvfs,
        Self::GvfsSmb,
        Self::GvfsNfs,
        Self::Playback,
        Self::Poppler,
        Self::Heif,
        Self::Avif,
        Self::Ffmpeg,
        Self::Sandbox,
    ];

    fn present(self) -> bool {
        let program = |name: &str| find_program(name).is_some();
        match self {
            Self::Tailscale => program("tailscale"),
            Self::Rclone => program("rclone"),
            Self::Fuse => program("fusermount3") || program("fusermount"),
            Self::Sshfs => program("sshfs"),
            Self::Gvfs => for_address("sftp://") != Some(Self::Gvfs),
            Self::GvfsSmb => for_address("smb://").is_none(),
            Self::GvfsNfs => for_address("nfs://").is_none(),
            Self::Playback => missing_playback().is_empty(),
            Self::Poppler => program("pdftoppm"),
            Self::Heif => has_library("libheif.so.1"),
            Self::Avif => has_library("libdav1d.so.7"),
            Self::Ffmpeg => program("ffmpeg") || program("ffmpegthumbnailer"),
            Self::Sandbox => program("bwrap"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tailscale => "Tailscale",
            Self::Rclone => "rclone",
            Self::Fuse => "FUSE",
            Self::Sshfs => "sshfs",
            Self::Gvfs => "GVfs",
            Self::GvfsSmb => "SMB support",
            Self::GvfsNfs => "NFS support",
            Self::Playback => "GStreamer plugins",
            Self::Poppler => "Poppler",
            Self::Heif => "libheif",
            Self::Avif => "dav1d",
            Self::Ffmpeg => "FFmpeg",
            Self::Sandbox => "Bubblewrap",
        }
    }

    fn packages(self, family: Family) -> Vec<&'static str> {
        let names: [&'static str; 4] = match self {
            Self::Playback => {
                return missing_playback()
                    .into_iter()
                    .map(|names| names[family as usize])
                    .collect();
            }
            Self::Tailscale => ["tailscale"; 4],
            Self::Rclone => ["rclone"; 4],
            Self::Fuse => ["fuse3"; 4],
            Self::Sshfs => ["sshfs", "sshfs", "fuse-sshfs", "sshfs"],
            Self::Gvfs => ["gvfs", "gvfs-backends", "gvfs", "gvfs-backends"],
            Self::GvfsSmb => [
                "gvfs-smb",
                "gvfs-backends",
                "gvfs-smb",
                "gvfs-backend-samba",
            ],
            Self::GvfsNfs => ["gvfs-nfs", "gvfs-backends", "gvfs-nfs", "gvfs-backends"],
            Self::Poppler => ["poppler", "poppler-utils", "poppler-utils", "poppler-tools"],
            Self::Heif => ["libheif", "libheif1", "libheif", "libheif1"],
            Self::Avif => ["dav1d", "libdav1d7", "libdav1d", "libdav1d7"],
            Self::Ffmpeg => ["ffmpeg"; 4],
            Self::Sandbox => ["bubblewrap"; 4],
        };
        vec![names[family as usize]]
    }

    pub fn command(self) -> Option<String> {
        let family = family()?;
        let packages = self.packages(family);
        if packages.is_empty() {
            return None;
        }
        let install = match family {
            Family::Arch => "sudo pacman -S",
            Family::Debian => "sudo apt install",
            Family::Fedora => "sudo dnf install",
            Family::Suse => "sudo zypper install",
        };
        Some(format!("{install} {}", packages.join(" ")))
    }
}

fn family() -> Option<Family> {
    static FAMILY: OnceLock<Option<Family>> = OnceLock::new();
    *FAMILY.get_or_init(|| {
        OS_RELEASE
            .iter()
            .find_map(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| family_in(&text))
    })
}

fn family_in(os_release: &str) -> Option<Family> {
    let field = |name: &str| {
        os_release
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(|value| value.trim_matches(['"', '\'']).to_ascii_lowercase())
            .unwrap_or_default()
    };
    let names = format!("{} {}", field("ID"), field("ID_LIKE"));
    names.split_whitespace().find_map(|name| match name {
        "arch" => Some(Family::Arch),
        "debian" | "ubuntu" => Some(Family::Debian),
        "fedora" | "rhel" => Some(Family::Fedora),
        "suse" | "opensuse" => Some(Family::Suse),
        _ => None,
    })
}

fn missing_playback() -> Vec<[&'static str; 4]> {
    let dirs: Vec<PathBuf> = std::env::var_os(GST_PATH)
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    missing_playback_in(
        &dirs
            .iter()
            .map(PathBuf::as_path)
            .chain(GST_DIRS.iter().map(Path::new))
            .collect::<Vec<_>>(),
    )
}

fn missing_playback_in(dirs: &[&Path]) -> Vec<[&'static str; 4]> {
    GST_PLUGINS
        .iter()
        .filter(|(library, _)| !dirs.iter().any(|dir| dir.join(library).is_file()))
        .map(|(_, names)| *names)
        .collect()
}

pub fn for_address(uri: &str) -> Option<Need> {
    let scheme = uri.split_once("://")?.0.to_ascii_lowercase();
    let data = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| DEFAULT_DATA_DIRS.into());
    for_scheme_in(
        &scheme,
        &std::env::split_paths(&data)
            .map(|dir| dir.join(GVFS_MOUNTS))
            .collect::<Vec<_>>(),
    )
}

fn for_scheme_in(scheme: &str, folders: &[PathBuf]) -> Option<Need> {
    let (service, need) = match scheme {
        "smb" => ("smb", Need::GvfsSmb),
        "nfs" => ("nfs", Need::GvfsNfs),
        "sftp" | "ssh" => ("sftp", Need::Gvfs),
        "ftp" => ("ftp", Need::Gvfs),
        "ftps" => ("ftps", Need::Gvfs),
        "ftpis" => ("ftpis", Need::Gvfs),
        "dav" | "davs" => ("http", Need::Gvfs),
        _ => return None,
    };
    let there = |name: &str| {
        folders
            .iter()
            .any(|folder| folder.join(format!("{name}.mount")).is_file())
    };
    if there(service) {
        None
    } else if there("trash") {
        Some(need)
    } else {
        Some(Need::Gvfs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_derived_system_uses_its_parents_packages() {
        assert_eq!(
            family_in("NAME=\"CachyOS Linux\"\nID=cachyos\nID_LIKE=arch\n"),
            Some(Family::Arch)
        );
        assert_eq!(
            family_in("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n"),
            Some(Family::Debian)
        );
        assert_eq!(
            family_in("ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n"),
            Some(Family::Suse)
        );
        assert_eq!(family_in("ID=nixos\n"), None);
    }

    #[test]
    fn only_the_absent_playback_plugins_are_named() {
        let dir = tempfile::tempdir().unwrap();
        for (library, _) in &GST_PLUGINS[..4] {
            std::fs::write(dir.path().join(library), "").unwrap();
        }
        let missing = missing_playback_in(&[dir.path()]);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0][Family::Arch as usize], "gst-libav");
    }

    #[test]
    fn a_share_asks_for_its_own_service_and_then_opens() {
        let dir = tempfile::tempdir().unwrap();
        let folders = [dir.path().to_path_buf()];
        assert_eq!(for_scheme_in("smb", &folders), Some(Need::Gvfs));
        std::fs::write(dir.path().join("trash.mount"), "").unwrap();
        assert_eq!(for_scheme_in("smb", &folders), Some(Need::GvfsSmb));
        std::fs::write(dir.path().join("smb.mount"), "").unwrap();
        assert_eq!(for_scheme_in("smb", &folders), None);
        assert_eq!(for_scheme_in("trash", &folders), None);
    }
}
