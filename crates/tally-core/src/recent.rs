use crate::{
    entry::Entry,
    location::{file_uri, uri_to_path},
};
use anyhow::{Context, Result, ensure};
use gio::{glib::BookmarkFile, prelude::*};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const APP: &str = "Tally";
const MIME_SPACE: &str = "http://www.freedesktop.org/standards/shared-mime-info";

struct RecentItem {
    href: String,
    title: Option<String>,
    visited: Option<SystemTime>,
    modified: Option<SystemTime>,
    mime: Option<String>,
}

pub fn xbel_path() -> PathBuf {
    crate::xdg::data_home().join("recently-used.xbel")
}

fn load(path: &Path) -> Result<(BookmarkFile, Option<gio::glib::GString>)> {
    let mut book = BookmarkFile::new();
    match gio::File::for_path(path).load_contents(gio::Cancellable::NONE) {
        Ok((bytes, tag)) => {
            book.load_from_data(&bytes)?;
            Ok((book, tag))
        }
        Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Ok((book, None)),
        Err(e) => Err(e.into()),
    }
}

fn list_items() -> Result<Vec<RecentItem>> {
    match std::fs::read_to_string(xbel_path()) {
        Ok(text) => parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn parse(text: &str) -> Result<Vec<RecentItem>> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let document = roxmltree::Document::parse_with_options(text, options)?;
    let root = document.root_element();
    ensure!(root.has_tag_name("xbel"), "invalid recent files list");
    Ok(root
        .children()
        .filter(|node| node.has_tag_name("bookmark"))
        .filter_map(|node| {
            let date = |name| {
                let written = chrono::DateTime::parse_from_rfc3339(node.attribute(name)?).ok()?;
                crate::entry::system_time_from_unix(written.timestamp())
            };
            Some(RecentItem {
                href: node.attribute("href")?.to_owned(),
                title: node
                    .children()
                    .find(|child| child.has_tag_name("title"))
                    .and_then(|title| title.text())
                    .map(str::to_owned),
                visited: date("visited"),
                modified: date("modified"),
                mime: node
                    .descendants()
                    .find(|child| child.has_tag_name((MIME_SPACE, "mime-type")))
                    .and_then(|mime| mime.attribute("type"))
                    .map(str::to_owned),
            })
        })
        .collect())
}

pub fn list_entries() -> Result<Vec<Entry>> {
    let mut items: Vec<(RecentItem, PathBuf)> = list_items()?
        .into_iter()
        .filter_map(|item| {
            let path = uri_to_path(&item.href)?;
            if path.exists() {
                Some((item, path))
            } else {
                None
            }
        })
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.0.visited));
    items.truncate(500);
    let mut out = Vec::new();
    for (item, path) in items {
        let mut entry = Entry::from_path(&path, true);
        if let Some(title) = &item.title
            && !title.is_empty()
        {
            let (hidden, backup) = (entry.hidden, entry.backup);
            entry.rename(title.as_ref());
            (entry.hidden, entry.backup) = (hidden, backup);
        }
        entry.modified = item.visited.or(item.modified);
        if item.mime.is_some() {
            entry.set_mime(item.mime.clone());
        }
        entry.set_real_path(Some(path));
        out.push(entry);
    }
    Ok(out)
}

pub fn merge_folders(entries: &mut Vec<Entry>, folders: Vec<(PathBuf, SystemTime)>) {
    for (path, visited) in folders {
        if !path.is_dir() || entries.iter().any(|e| e.is_at(&path)) {
            continue;
        }
        let mut entry = Entry::from_path(&path, true);
        entry.modified = Some(visited);
        entry.set_real_path(Some(path));
        entries.push(entry);
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
}

fn update(path: &Path, edit: impl FnOnce(&mut BookmarkFile) -> Result<()>) -> Result<()> {
    let (mut book, tag) = load(path)?;
    edit(&mut book)?;
    for uri in book.uris() {
        ensure!(
            book.applications(&uri).is_ok_and(|a| !a.is_empty()),
            "Recent files contain unregistered bookmarks"
        );
    }
    let data = book.to_data()?;
    std::fs::create_dir_all(path.parent().context("missing recent files folder")?)?;
    if tag.is_none() {
        use std::io::Write;
        let tmp = crate::safe_fs::temp_sibling(path);
        let mut file = crate::safe_fs::create_new_private(&tmp)?;
        let result = file
            .write_all(&data)
            .and_then(|_| crate::safe_fs::rename_new(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result?;
    } else {
        gio::File::for_path(path).replace_contents(
            &data,
            tag.as_deref(),
            false,
            gio::FileCreateFlags::PRIVATE | gio::FileCreateFlags::REPLACE_DESTINATION,
            gio::Cancellable::NONE,
        )?;
    }
    Ok(())
}

fn register(book: &mut BookmarkFile, path: &Path) {
    let uri = file_uri(path);
    if !book.has_item(&uri) {
        book.set_mime_type(&uri, &crate::xdg::detect_mime(path));
    }
    book.add_application(&uri, Some(APP), Some("tally %u"));
    book.set_visited_date_time(&uri, &gio::glib::DateTime::now_utc().unwrap());
}

pub fn add(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "invalid recent file path");
    update(&xbel_path(), |book| {
        register(book, path);
        Ok(())
    })
}

pub fn remove(paths: &[PathBuf]) -> Result<()> {
    update(&xbel_path(), |book| {
        for path in paths {
            let uri = file_uri(path);
            if book.has_item(&uri) {
                book.remove_item(&uri)?;
            }
        }
        Ok(())
    })
}

pub fn clear() -> Result<()> {
    update(&xbel_path(), |book| {
        *book = BookmarkFile::new();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_file_keeps_other_applications_and_disconnected_uris() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recently-used.xbel");
        let remote = "sftp://offline.invalid/a%20file";
        let mut other = BookmarkFile::new();
        other.set_mime_type(remote, "text/plain");
        other.add_application(remote, Some("Editor"), Some("editor %u"));
        other.add_group(remote, "notes");
        other.set_visited_date_time(
            remote,
            &gio::glib::DateTime::from_unix_utc(1735689600).unwrap(),
        );
        other.to_file(&path).unwrap();
        let local = dir.path().join("a & b.txt");
        update(&path, |book| {
            register(book, &local);
            Ok(())
        })
        .unwrap();
        let (book, _) = load(&path).unwrap();
        book.has_application(remote, "Editor").unwrap();
        book.has_group(remote, "notes").unwrap();
        let written = String::from_utf8(book.to_data().unwrap().to_vec()).unwrap();
        let kept = parse(&written).unwrap();
        let kept = kept.iter().find(|item| item.href == remote).unwrap();
        assert_eq!(
            kept.visited,
            crate::entry::system_time_from_unix(1735689600)
        );
        book.has_application(&file_uri(&local), APP).unwrap();
    }

    #[test]
    fn entries_with_missing_details_are_still_listed() {
        let items = parse(
            r#"<xbel version="1.0" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
            <bookmark href="file:///bare"/>
            <bookmark href="file:///empty" visited="" modified="never"><title/><info><metadata owner="a"/></info></bookmark>
            <bookmark/>
            <bookmark href="file:///full" visited="2026-12-12T13:36:32.403621Z"><title>A &amp; B</title><info><metadata><mime:mime-type type="image/jpeg"/></metadata></info></bookmark>
            </xbel>"#,
        )
        .unwrap();
        let names: Vec<_> = items.iter().map(|item| item.href.as_str()).collect();
        assert_eq!(names, ["file:///bare", "file:///empty", "file:///full"]);
        assert!(
            items[..2].iter().all(|item| {
                item.title.is_none() && item.visited.is_none() && item.mime.is_none()
            })
        );
        assert_eq!(items[2].title.as_deref(), Some("A & B"));
        assert_eq!(items[2].mime.as_deref(), Some("image/jpeg"));
        assert_eq!(
            items[2].visited,
            crate::entry::system_time_from_unix(1797082592)
        );
    }

    #[test]
    fn folders_join_recent_entries_once_and_only_when_they_are_folders() {
        let dir = tempfile::tempdir().unwrap();
        let listed = dir.path().join("listed");
        let extra = dir.path().join("extra");
        let file = dir.path().join("notes.txt");
        std::fs::create_dir(&listed).unwrap();
        std::fs::create_dir(&extra).unwrap();
        std::fs::write(&file, "notes").unwrap();
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let mut entries = vec![
            Entry::from_path(&listed, true),
            Entry::from_path(&file, true),
        ];
        merge_folders(
            &mut entries,
            vec![
                (listed.clone(), newer),
                (extra.clone(), newer),
                (file.clone(), newer),
            ],
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path(), extra);
        assert_eq!(entries[0].modified, Some(newer));
        assert_eq!(entries.iter().filter(|e| e.path() == listed).count(), 1,);
        assert!(entries.iter().any(|e| e.path() == file && !e.is_dir()));
    }

    #[test]
    fn remembered_folders_join_recent_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::state::State::default();
        state.remember_location(
            &crate::location::Location::local(dir.path().to_path_buf()),
            20,
        );
        state.remember_location(
            &crate::location::Location::Remote {
                uri: "sftp://offline.invalid/".into(),
                label: "remote".into(),
            },
            20,
        );
        let mut entries = Vec::new();
        merge_folders(&mut entries, state.recent_folders());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path(), dir.path());
        assert!(entries[0].is_dir());
        assert!(entries[0].modified.is_some());
    }

    #[test]
    fn failed_reads_do_not_replace_the_shared_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recently-used.xbel");
        for bytes in [
            "<xbel><bookmark",
            r#"<xbel version="1.0"><bookmark href="file:///tmp/old"/></xbel>"#,
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(
                update(&path, |book| {
                    register(book, Path::new("/tmp/new"));
                    Ok(())
                })
                .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }
}
