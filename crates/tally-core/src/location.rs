use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use percent_encoding::{AsciiSet, CONTROLS, NON_ALPHANUMERIC, percent_decode_str, percent_encode};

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
    Network,
    Remote {
        #[serde(
            serialize_with = "serialize_redacted",
            deserialize_with = "deserialize_redacted"
        )]
        uri: String,
        #[serde(
            serialize_with = "serialize_redacted",
            deserialize_with = "deserialize_redacted"
        )]
        label: String,
    },
    Archive(ArchiveLocation),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArchiveLocation {
    pub source: PathBuf,
    pub inner: Vec<String>,
}

impl Location {
    pub fn home() -> Location {
        Location::Local(crate::xdg::home_dir().unwrap_or_else(|| PathBuf::from("/")))
    }

    pub fn local(path: impl Into<PathBuf>) -> Location {
        let path = normalize(path.into());
        if crate::remote::is_gvfs(&path) {
            use gio::prelude::*;
            let uri = gio::File::for_path(&path).uri().to_string();
            if uri
                .split_once("://")
                .is_some_and(|(s, _)| is_remote_scheme(s))
            {
                return Location::Remote {
                    label: remote_label(&uri),
                    uri,
                };
            }
        }
        Location::Local(path)
    }

    pub fn from_desktop_uri(uri: &str) -> Option<Self> {
        if let Some(path) = uri_to_path(uri) {
            return Some(Self::local(path));
        }
        if matches!(uri, "network:///" | "network://" | "network:") {
            return Some(Self::Network);
        }
        let (scheme, _) = uri.split_once("://")?;
        if is_remote_scheme(scheme) {
            let uri = crate::remote::prompt_location(uri);
            return Some(Self::Remote {
                label: remote_label(&uri),
                uri,
            });
        }
        match uri {
            "trash:///" | "trash://" => Some(Self::Trash),
            "recent:///" | "recent://" => Some(Self::Recent),
            _ => None,
        }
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
        if lower == "network:///"
            || lower == "network://"
            || lower == "network:"
            || lower == "network"
        {
            return Location::Network;
        }
        if lower.starts_with("network://") {
            return Location::Network;
        }
        if let Some((scheme, _)) = input.split_once("://")
            && is_remote_scheme(scheme)
        {
            let uri = crate::remote::prompt_location(input);
            return Location::Remote {
                label: remote_label(&uri),
                uri,
            };
        }
        if let Some(rest) = input.strip_prefix("archive://") {
            let (source, inner) = rest.split_once('!').unwrap_or((rest, ""));
            return Location::Archive(ArchiveLocation {
                source: std::ffi::OsString::from_vec(percent_decode_str(source).collect()).into(),
                inner: inner
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(remote_segment_label)
                    .collect(),
            });
        }
        let expanded = if input == "~" {
            crate::xdg::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        } else if let Some(rest) = input.strip_prefix("~/") {
            crate::xdg::home_dir()
                .unwrap_or_else(|| PathBuf::from("/"))
                .join(rest)
        } else if let Some(path) = uri_to_path(input) {
            path
        } else if lower.starts_with("file://") {
            let uri = crate::remote::prompt_location(input);
            return Location::Remote {
                label: remote_label(&uri),
                uri,
            };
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
                if Some(path) == crate::xdg::home_dir().as_ref() {
                    return "Home".into();
                }
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                )
            }
            Location::Trash => "Trash".into(),
            Location::Recent => "Recent".into(),
            Location::Network => "Network".into(),
            Location::Remote { label, uri } => {
                if label.is_empty() {
                    remote_label(uri)
                } else {
                    crate::remote::prompt_location(label)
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
            Location::Network => "network:///".into(),
            Location::Remote { uri, .. } => crate::remote::prompt_location(uri),
            Location::Archive(a) => {
                let mut s = format!(
                    "archive://{}",
                    percent_encode(a.source.as_os_str().as_bytes(), NON_ALPHANUMERIC)
                );
                if !a.inner.is_empty() {
                    s.push('!');
                    for (index, segment) in a.inner.iter().enumerate() {
                        if index != 0 {
                            s.push('/');
                        }
                        s.extend(percent_encode(segment.as_bytes(), NON_ALPHANUMERIC));
                    }
                }
                s
            }
        }
    }

    pub fn transfer_destination(&self) -> Option<PathBuf> {
        match self {
            Self::Local(path) => Some(path.clone()),
            Self::Remote { uri, .. }
                if uri.split_once("://").is_some_and(|(scheme, _)| {
                    is_remote_scheme(scheme)
                        && !scheme.eq_ignore_ascii_case("network")
                        && crate::remote::has_server(uri)
                }) =>
            {
                Some(PathBuf::from(uri))
            }
            _ => None,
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

    pub fn is_network(&self) -> bool {
        matches!(self, Location::Network)
    }

    pub fn is_archive(&self) -> bool {
        matches!(self, Location::Archive(_))
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Location::Remote { .. })
    }

    pub fn on_disk(&self) -> Option<PathBuf> {
        match self {
            Location::Local(path) => Some(path.clone()),
            Location::Archive(archive) => {
                let mut path = archive.source.clone();
                path.extend(&archive.inner);
                Some(path)
            }
            _ => None,
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::Local(path) => path.parent().map(|p| Location::local(p.to_path_buf())),
            Location::Archive(a) => {
                if a.inner.is_empty() {
                    if let Some(outer) = crate::archive::opened_from(&a.source) {
                        return Some(Location::Archive(outer));
                    }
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
            Location::Remote { uri, .. } => {
                let trimmed = uri.trim_end_matches('/');
                let (scheme, rest) = trimmed.split_once("://")?;
                let rest = rest.trim_end_matches('/');
                match rest.rsplit_once('/') {
                    Some((parent, _)) if !parent.is_empty() => Some(Location::Remote {
                        uri: format!("{scheme}://{parent}/"),
                        label: match parent.rsplit_once('/') {
                            Some((_, segment)) => remote_segment_label(segment),
                            None => remote_label(uri),
                        },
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
                let mut out = match crate::archive::opened_from(&a.source) {
                    Some(outer) => {
                        let top = Location::Archive(ArchiveLocation {
                            source: a.source.clone(),
                            inner: Vec::new(),
                        });
                        let mut out = Location::Archive(outer).breadcrumbs();
                        out.push((top.title(), top));
                        out
                    }
                    None => local_breadcrumbs(&a.source),
                };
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
                let uri = crate::remote::prompt_location(uri);
                let label = crate::remote::prompt_location(label);
                let Some((scheme, rest)) = uri.trim_end_matches('/').split_once("://") else {
                    return vec![(label, self.clone())];
                };
                let rest = rest.trim_end_matches('/');
                let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
                if authority.is_empty() {
                    return vec![(label, self.clone())];
                }
                let root_label = remote_label(&uri);
                let mut out = vec![(
                    root_label.clone(),
                    Location::Remote {
                        uri: format!("{scheme}://{authority}/"),
                        label: root_label,
                    },
                )];
                let mut built = authority.to_string();
                for part in tail.split('/').filter(|p| !p.is_empty()) {
                    built.push('/');
                    built.push_str(part);
                    let label = remote_segment_label(part);
                    out.push((
                        label.clone(),
                        Location::Remote {
                            uri: format!("{scheme}://{built}/"),
                            label,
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
        match (self, other) {
            (Location::Remote { uri: a, .. }, Location::Remote { uri: b, .. }) => {
                a.trim_end_matches('/') == b.trim_end_matches('/')
            }
            _ => self == other,
        }
    }
}

pub fn local_breadcrumbs(path: &Path) -> Vec<(String, Location)> {
    let home = crate::xdg::home_dir();
    let mut base = PathBuf::new();
    let mut rest: Vec<String> = Vec::new();
    let mut root_label = "/".to_string();
    if let Some(home) = home
        && path.starts_with(&home)
    {
        base = home.clone();
        root_label = "Home".into();
        if let Ok(tail) = path.strip_prefix(&home) {
            rest = tail
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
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
    if let Some(home) = crate::xdg::home_dir() {
        if path == home {
            return "~".into();
        }
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

pub(crate) fn is_normalized(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes == b"/" {
        return true;
    }
    if bytes.ends_with(b"/") {
        return false;
    }
    let start = usize::from(bytes[0] == b'/');
    for part in bytes[start..].split(|&b| b == b'/') {
        if part.is_empty() || part == b"." || part == b".." {
            return false;
        }
    }
    true
}

pub fn normalize(path: PathBuf) -> PathBuf {
    if is_normalized(&path) {
        return path;
    }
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
    let bytes = path.as_os_str().as_bytes();
    let prefix = if path.is_absolute() {
        "file://"
    } else {
        "file:///"
    };
    format!("{prefix}{}", percent_encode(bytes, URI_SEGMENT))
}

pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let path = if let Some(rest) = rest.strip_prefix("//") {
        let (host, path) = rest.split_at(rest.find('/')?);
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        path
    } else {
        rest
    };
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    for (offset, _) in path.match_indices('%') {
        let escape = path.as_bytes().get(offset + 1..offset + 3)?;
        if !escape.iter().all(u8::is_ascii_hexdigit) || escape.eq_ignore_ascii_case(b"2f") {
            return None;
        }
    }
    let bytes: Vec<_> = percent_decode_str(path).collect();
    if bytes.contains(&0) {
        return None;
    }
    Some(std::ffi::OsString::from_vec(bytes).into())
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
            | "ftpis"
            | "nfs"
            | "afp"
            | "afc"
            | "mtp"
            | "gphoto2"
            | "network"
            | "dns-sd"
    )
}

fn remote_segment_label(segment: &str) -> String {
    percent_decode_str(segment).decode_utf8_lossy().into_owned()
}

fn serialize_redacted<S: serde::Serializer>(uri: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&crate::remote::prompt_location(uri))
}

fn deserialize_redacted<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|uri| crate::remote::prompt_location(&uri))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_locations_keep_the_account_but_never_serialize_a_password() {
        let uri = "sftp://me:private%23data@host/projects/a@b";
        for location in [
            Location::from_input(uri, None),
            Location::from_desktop_uri(uri).unwrap(),
        ] {
            assert_eq!(location.uri(), "sftp://me@host/projects/a@b");
            assert!(!location.display_path().contains("private"));
        }
    }

    #[test]
    fn remote_text_never_shows_a_password_from_any_source() {
        let raw = Location::Remote {
            uri: "sftp://me:s3cret@host/a%20b/c".into(),
            label: "sftp://me:s3cret@host/".into(),
        };
        let mut shown = vec![raw.uri(), raw.display_path(), raw.title()];
        for (label, crumb) in raw.breadcrumbs() {
            shown.push(label);
            shown.push(crumb.uri());
        }
        shown.push(raw.parent().unwrap().uri());
        shown.push(serde_json::to_string(&raw).unwrap());
        let restored: Location = serde_json::from_str(
            r#"{"Remote":{"uri":"smb://me:s3cret@host/share","label":"share"}}"#,
        )
        .unwrap();
        shown.push(format!("{restored:?}"));
        let foreign = Location::from_input("file://me:s3cret@far/tmp", None);
        shown.push(format!("{foreign:?}"));
        shown.push(foreign.title());
        for text in &shown {
            assert!(!text.contains("s3cret"), "{text}");
        }
        assert_eq!(raw.uri(), "sftp://me@host/a%20b/c");
        assert_eq!(raw.title(), "sftp://me@host/");
        assert_eq!(
            restored,
            Location::Remote {
                uri: "smb://me@host/share".into(),
                label: "share".into()
            }
        );
    }

    #[test]
    fn an_unencoded_slash_in_a_password_is_refused_everywhere() {
        for raw in [
            "sftp://u:CANARY/w@host/x",
            "smb://DOM;me:CANARY/w@host/share",
            "sftp://u:a@b:CANARY/w@host",
        ] {
            let mut shown = Vec::new();
            for location in [
                Location::from_input(raw, None),
                Location::from_desktop_uri(raw).unwrap(),
            ] {
                assert!(location.parent().is_none());
                assert!(location.transfer_destination().is_none());
                shown.extend([
                    location.uri(),
                    location.title(),
                    location.display_path(),
                    serde_json::to_string(&location).unwrap(),
                ]);
                for (label, crumb) in location.breadcrumbs() {
                    shown.extend([label, crumb.uri()]);
                }
            }
            for text in &shown {
                assert!(!text.contains("CANARY"), "{text}");
                assert!(!text.contains("host"), "{text}");
            }
        }
    }

    #[test]
    fn input_parses_virtual_and_local_locations() {
        assert_eq!(Location::from_input("trash:///", None), Location::Trash);
        assert_eq!(Location::from_input("recent:", None), Location::Recent);
        assert_eq!(Location::from_input("network:///", None), Location::Network);
        assert_eq!(Location::from_input("network:", None), Location::Network);
        assert_eq!(
            Location::from_input("~/x", None),
            Location::local(crate::xdg::home_dir().unwrap().join("x"))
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
        let home = crate::xdg::home_dir().unwrap();
        let crumbs = Location::local(home.join("Documents/notes")).breadcrumbs();
        assert_eq!(crumbs.first().unwrap().0, "Home");
        assert_eq!(crumbs.last().unwrap().0, "notes");
    }

    #[test]
    fn archive_and_remote_segments_retain_reserved_characters() {
        let archive = Location::Archive(ArchiveLocation {
            source: "/tmp/notes!.zip".into(),
            inner: vec!["#1 !".into(), "literal%20 ç".into()],
        });
        assert_eq!(Location::from_input(&archive.uri(), None), archive);
        let parent = Location::from_input("sftp://me@host/a@b/file", None)
            .parent()
            .unwrap();
        assert_eq!(parent.title(), "a@b");
        assert_eq!(parent.parent().unwrap().title(), "host");
    }

    #[test]
    fn normalize_matches_expected_on_edge_cases() {
        for (input, expected) in [
            ("", "/"),
            ("/", "/"),
            ("//", "/"),
            ("/a/b/", "/a/b"),
            ("/a//b", "/a/b"),
            ("/a/./b", "/a/b"),
            ("/a/../b", "/b"),
            ("./a", "a"),
            ("../a", "../a"),
            (".", "/"),
            ("..", ".."),
            ("/a/.hidden/b..c/d", "/a/.hidden/b..c/d"),
            ("a/b/c", "a/b/c"),
            ("/.a", "/.a"),
            ("/a.", "/a."),
            ("/..a", "/..a"),
        ] {
            assert_eq!(
                normalize(PathBuf::from(input)),
                PathBuf::from(expected),
                "{input:?}"
            );
        }
    }

    #[test]
    fn remote_breadcrumbs_lead_back_to_the_mount_root() {
        let location = Location::Remote {
            uri: "sftp://user@example.org/a%20b/c".into(),
            label: "example.org".into(),
        };
        let crumbs = location.breadcrumbs();
        assert_eq!(
            crumbs
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["example.org", "a b", "c"]
        );
        assert_eq!(crumbs[0].1.uri(), "sftp://user@example.org/");
        assert!(crumbs[0].1 != location);
        assert_eq!(
            crumbs[2].1.parent().unwrap().uri(),
            "sftp://user@example.org/a%20b/"
        );
        assert_eq!(
            location.parent().unwrap().parent().unwrap().uri(),
            "sftp://user@example.org/"
        );
        assert_eq!(
            location.parent().unwrap().parent().unwrap().title(),
            "example.org"
        );
        assert!(
            Location::Remote {
                uri: "sftp://example.org/a".into(),
                label: "example.org".into(),
            }
            .same_folder(&Location::Remote {
                uri: "sftp://example.org/a/".into(),
                label: "example.org".into(),
            })
        );
    }
}
