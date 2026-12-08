use std::path::{Path, PathBuf};

use percent_encoding::{
    AsciiSet, CONTROLS, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode,
};

const URI_SEGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Location {
    Local(PathBuf),
    Trash,
    Recent,
    Remote { uri: String, label: String },
    Archive(ArchiveLocation),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArchiveLocation {
    pub source: PathBuf,
    pub inner: Vec<String>,
}

impl Location {
    pub fn home() -> Location {
        Location::Local(dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")))
    }

    pub fn local(path: impl Into<PathBuf>) -> Location {
        Location::Local(normalize(path.into()))
    }

    pub fn from_input(input: &str, cwd: Option<&Path>) -> Location {
        let input = input.trim();
        if input.is_empty() {
            return cwd.map_or_else(Location::home, |p| Location::local(p.to_path_buf()));
        }
        let lower = input.to_ascii_lowercase();
        if lower == "trash:///" || lower == "trash://" || lower == "trash:" || lower == "trash" {
            return Location::Trash;
        }
        if lower == "recent:///" || lower == "recent://" || lower == "recent:" || lower == "recent"
        {
            return Location::Recent;
        }
        if lower.starts_with("network://") {
            return Location::Remote {
                uri: "network:///".into(),
                label: "Network".into(),
            };
        }
        if let Some((scheme, _)) = input.split_once("://") {
            if is_remote_scheme(scheme) {
                return Location::Remote {
                    uri: input.to_string(),
                    label: remote_label(input),
                };
            }
        }
        if let Some(rest) = input.strip_prefix("archive://") {
            let decoded = percent_decode_str(rest).decode_utf8_lossy().into_owned();
            let (source, inner) = decoded.split_once('!').unwrap_or((decoded.as_str(), ""));
            return Location::Archive(ArchiveLocation {
                source: PathBuf::from(source),
                inner: inner
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
            });
        }
        let expanded = if input == "~" {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        } else if let Some(rest) = input.strip_prefix("~/") {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/"))
                .join(rest)
        } else if let Some(rest) = input.strip_prefix("file://") {
            PathBuf::from(percent_decode_str(rest).decode_utf8_lossy().into_owned())
        } else {
            let p = PathBuf::from(input);
            if p.is_absolute() {
                p
            } else {
                cwd.unwrap_or_else(|| Path::new("/")).join(p)
            }
        };
        Location::local(expanded)
    }

    pub fn title(&self) -> String {
        match self {
            Location::Local(path) => {
                if Some(path) == dirs::home_dir().as_ref() {
                    return "Home".into();
                }
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            }
            Location::Trash => "Trash".into(),
            Location::Recent => "Recent".into(),
            Location::Remote { label, uri } => {
                if label.is_empty() {
                    remote_label(uri)
                } else {
                    label.clone()
                }
            }
            Location::Archive(a) => a.inner.last().cloned().unwrap_or_else(|| {
                a.source
                    .file_name()
                    .map_or_else(|| "Archive".into(), |n| n.to_string_lossy().into_owned())
            }),
        }
    }

    pub fn uri(&self) -> String {
        match self {
            Location::Local(path) => file_uri(path),
            Location::Trash => "trash:///".into(),
            Location::Recent => "recent:///".into(),
            Location::Remote { uri, .. } => uri.clone(),
            Location::Archive(a) => {
                let mut s = format!(
                    "archive://{}",
                    utf8_percent_encode(&a.source.to_string_lossy(), NON_ALPHANUMERIC)
                );
                if !a.inner.is_empty() {
                    s.push('!');
                    s.push_str(&a.inner.join("/"));
                }
                s
            }
        }
    }

    pub fn native_path(&self) -> Option<&Path> {
        match self {
            Location::Local(path) => Some(path),
            _ => None,
        }
    }

    pub fn is_native(&self) -> bool {
        matches!(self, Location::Local(_))
    }

    pub fn is_trash(&self) -> bool {
        matches!(self, Location::Trash)
    }

    pub fn is_recent(&self) -> bool {
        matches!(self, Location::Recent)
    }

    pub fn is_archive(&self) -> bool {
        matches!(self, Location::Archive(_))
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Location::Remote { .. })
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::Local(path) => path.parent().map(|p| Location::local(p.to_path_buf())),
            Location::Archive(a) => {
                if a.inner.is_empty() {
                    a.source.parent().map(|p| Location::local(p.to_path_buf()))
                } else {
                    let mut inner = a.inner.clone();
                    inner.pop();
                    Some(Location::Archive(ArchiveLocation {
                        source: a.source.clone(),
                        inner,
                    }))
                }
            }
            Location::Remote { uri, label } => {
                let trimmed = uri.trim_end_matches('/');
                let Some((scheme, rest)) = trimmed.split_once("://") else {
                    return None;
                };
                let rest = rest.trim_end_matches('/');
                match rest.rsplit_once('/') {
                    Some((parent, _)) if !parent.is_empty() => Some(Location::Remote {
                        uri: format!("{scheme}://{parent}/"),
                        label: parent.rsplit('/').next().unwrap_or(label).to_string(),
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub fn child(&self, name: &str) -> Option<Location> {
        match self {
            Location::Local(path) => Some(Location::local(path.join(name))),
            Location::Archive(a) => {
                let mut inner = a.inner.clone();
                inner.push(name.to_owned());
                Some(Location::Archive(ArchiveLocation {
                    source: a.source.clone(),
                    inner,
                }))
            }
            _ => None,
        }
    }

    pub fn breadcrumbs(&self) -> Vec<(String, Location)> {
        match self {
            Location::Local(path) => local_breadcrumbs(path),
            Location::Archive(a) => {
                let mut out = local_breadcrumbs(&a.source);
                let mut current = a.inner.clone();
                let mut chain = Vec::new();
                while !current.is_empty() {
                    chain.push(current.clone());
                    current.pop();
                }
                for inner in chain.into_iter().rev() {
                    out.push((
                        inner.last().cloned().unwrap_or_default(),
                        Location::Archive(ArchiveLocation {
                            source: a.source.clone(),
                            inner,
                        }),
                    ));
                }
                out
            }
            Location::Remote { uri, label } => {
                let Some((scheme, rest)) = uri.trim_end_matches('/').split_once("://") else {
                    return vec![(label.clone(), self.clone())];
                };
                let mut out = vec![(format!("{scheme}://"), self.clone())];
                let mut built = String::new();
                for (index, part) in rest.split('/').filter(|p| !p.is_empty()).enumerate() {
                    if index == 0 {
                        built.push_str(part);
                    } else {
                        built.push('/');
                        built.push_str(part);
                    }
                    out.push((
                        part.to_string(),
                        Location::Remote {
                            uri: format!("{scheme}://{built}/"),
                            label: part.to_string(),
                        },
                    ));
                }
                out
            }
            other => vec![(other.title(), other.clone())],
        }
    }

    pub fn display_path(&self) -> String {
        match self {
            Location::Local(path) => display_local(path),
            other => other.uri(),
        }
    }

    pub fn same_folder(&self, other: &Location) -> bool {
        self == other
    }
}

pub fn local_breadcrumbs(path: &Path) -> Vec<(String, Location)> {
    let home = dirs::home_dir();
    let mut base = PathBuf::new();
    let mut rest: Vec<String> = Vec::new();
    let mut root_label = "/".to_string();
    if let Some(home) = home {
        if path.starts_with(&home) {
            base = home.clone();
            root_label = "Home".into();
            if let Ok(tail) = path.strip_prefix(&home) {
                rest = tail
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
            }
        }
    }
    if base.as_os_str().is_empty() {
        rest = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
    }
    let mut out = vec![(
        root_label,
        Location::local(if base.as_os_str().is_empty() {
            PathBuf::from("/")
        } else {
            base.clone()
        }),
    )];
    let mut cursor = if base.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        base
    };
    for part in rest {
        if part == "/" || part.is_empty() {
            continue;
        }
        cursor = cursor.join(&part);
        out.push((part, Location::local(cursor.clone())));
    }
    out
}

pub fn display_local(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if path == home {
            return "~".into();
        }
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

pub fn normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

pub fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::RootDir => {}
            Component::Normal(part) => {
                out.push('/');
                out.push_str(
                    &utf8_percent_encode(&part.to_string_lossy(), URI_SEGMENT).to_string(),
                );
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                out.push('/');
                out.push_str(
                    &utf8_percent_encode(&component.as_os_str().to_string_lossy(), URI_SEGMENT)
                        .to_string(),
                );
            }
        }
    }
    if out == "file://" {
        out.push('/');
    }
    out
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    Some(PathBuf::from(
        percent_decode_str(rest).decode_utf8_lossy().into_owned(),
    ))
}

pub fn is_remote_scheme(scheme: &str) -> bool {
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "sftp"
            | "ssh"
            | "smb"
            | "cifs"
            | "webdav"
            | "dav"
            | "davs"
            | "ftp"
            | "ftps"
            | "nfs"
            | "afp"
            | "mtp"
            | "gphoto2"
            | "network"
            | "dns-sd"
    )
}

pub fn remote_label(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    if host.is_empty() {
        uri.to_string()
    } else {
        host.to_string()
    }
}

pub fn is_archive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        ".zip", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz", ".tar.zst",
        ".tzst", ".7z", ".rar", ".gz", ".bz2", ".xz", ".zst",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_parses_virtual_and_local_locations() {
        assert_eq!(Location::from_input("trash:///", None), Location::Trash);
        assert_eq!(Location::from_input("recent:", None), Location::Recent);
        assert_eq!(
            Location::from_input("~/x", None),
            Location::local(dirs::home_dir().unwrap().join("x"))
        );
        assert!(matches!(
            Location::from_input("sftp://host/x", None),
            Location::Remote { .. }
        ));
        assert_eq!(
            Location::from_input("/a/b/../c", None),
            Location::local("/a/c")
        );
    }

    #[test]
    fn file_uris_round_trip() {
        let p = Path::new("/tmp/a b/ç.txt");
        let uri = file_uri(p);
        assert_eq!(uri_to_path(&uri).as_deref(), Some(p));
    }

    #[test]
    fn breadcrumbs_start_at_home() {
        let home = dirs::home_dir().unwrap();
        let crumbs = Location::local(home.join("Documents/notes")).breadcrumbs();
        assert_eq!(crumbs.first().unwrap().0, "Home");
        assert_eq!(crumbs.last().unwrap().0, "notes");
    }
}
