use std::path::Path;

use crate::entry::Entry;
use crate::location::Location;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListOptions {
    pub show_hidden: bool,
    pub show_backups: bool,
    pub follow_links: bool,
    pub archive_password: Option<String>,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            show_hidden: false,
            show_backups: true,
            follow_links: true,
            archive_password: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub location: Location,
    pub entries: Vec<Entry>,
    pub error: Option<String>,
}

impl Listing {
    pub fn empty(location: Location) -> Listing {
        Listing {
            location,
            entries: Vec::new(),
            error: None,
        }
    }
}

pub fn list(location: &Location, opts: ListOptions) -> Listing {
    let mut listing = Listing::empty(location.clone());
    let result = match location {
        Location::Local(path) => list_local(path, opts),
        Location::Trash => crate::trash::list_entries(),
        Location::Recent => crate::recent::list_entries(),
        Location::Archive(archive) => crate::archive::list_folder(archive, opts),
        Location::Remote { uri, .. } => crate::remote::list(uri),
    };
    match result {
        Ok(entries) => listing.entries = entries,
        Err(e) => listing.error = Some(e.to_string()),
    }
    listing
}

pub fn list_local(path: &Path, opts: ListOptions) -> anyhow::Result<Vec<Entry>> {
    let read = std::fs::read_dir(path)?;
    let mut out = Vec::new();
    for item in read {
        let item = match item {
            Ok(item) => item,
            Err(e) => {
                let mut entry = Entry::from_path(path.join("<unreadable>"), opts.follow_links);
                entry.error = Some(e.to_string());
                out.push(entry);
                continue;
            }
        };
        let name = item.file_name();
        let name = name.to_string_lossy();
        if !opts.show_hidden && name.starts_with('.') {
            continue;
        }
        if !opts.show_backups && name.ends_with('~') {
            continue;
        }
        let mut entry = Entry::from_path(item.path(), opts.follow_links);
        if entry.error.is_some() {
            entry.error = Some(entry.error.take().unwrap_or_default());
        }
        out.push(entry);
    }
    Ok(out)
}

pub fn lookup(path: &Path, follow_links: bool) -> Option<Entry> {
    if path.exists() || path.symlink_metadata().is_ok() {
        Some(Entry::from_path(path, follow_links))
    } else {
        None
    }
}

pub fn parent_and_name(path: &Path) -> Option<(std::path::PathBuf, String)> {
    let parent = path.parent()?.to_path_buf();
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some((parent, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_backup_names_follow_options() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        std::fs::write(dir.path().join(".hidden"), "h").unwrap();
        std::fs::write(dir.path().join("b.txt~"), "b").unwrap();
        let plain = list_local(dir.path(), ListOptions::default()).unwrap();
        assert_eq!(plain.len(), 2);
        let all = list_local(
            dir.path(),
            ListOptions {
                show_hidden: true,
                show_backups: true,
                follow_links: true,
                archive_password: None,
            },
        )
        .unwrap();
        assert_eq!(all.len(), 3);
    }
}
