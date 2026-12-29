use crate::{
    entry::Entry,
    location::{file_uri, uri_to_path},
};
use anyhow::{Context, Result, ensure};
use gio::{glib::BookmarkFile, prelude::*};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const APP: &str = "Tally";
const REFERENCE: &str = "&#";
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

fn is_xml(c: char) -> bool {
    matches!(
        c,
        '\u{9}'
            | '\u{A}'
            | '\u{D}'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn referred(reference: &str) -> Option<u32> {
    match reference.strip_prefix('x') {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => reference.parse().ok(),
    }
}

fn xml_text(text: &str) -> String {
    let mut parts = text.split(REFERENCE);
    let mut cleaned = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let code = part
            .split_once(';')
            .and_then(|(code, rest)| Some((referred(code)?, rest)));
        match code {
            Some((code, rest)) if !char::from_u32(code).is_some_and(is_xml) => {
                cleaned.push_str(rest);
            }
            _ => {
                cleaned.push_str(REFERENCE);
                cleaned.push_str(part);
            }
        }
    }
    cleaned.retain(is_xml);
    cleaned
}

fn parse(text: &str) -> Result<Vec<RecentItem>> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let cleaned = xml_text(text);
    let document = roxmltree::Document::parse_with_options(&cleaned, options)?;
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
            entry.set_mime(item.mime.as_deref());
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
    if let Ok(now) = gio::glib::DateTime::now_utc() {
        book.set_visited_date_time(&uri, &now);
    }
}

pub fn add(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "invalid recent file path");
    update(&xbel_path(), |book| {
        register(book, path);
        Ok(())
    })
}

pub fn follow_moves(pairs: &[(PathBuf, PathBuf)]) -> Result<()> {
    let left: HashSet<&Path> = pairs.iter().map(|(from, _)| from.as_path()).collect();
    let moved: Vec<_> = list_items()?
        .into_iter()
        .filter_map(|item| {
            let path = uri_to_path(&item.href)?;
            if !path.ancestors().any(|folder| left.contains(folder)) {
                return None;
            }
            let mut title = item.title;
            let next = crate::xdg::follow_path(&path, pairs, title.as_mut());
            (next != path && path.symlink_metadata().is_err()).then_some((item.href, next, title))
        })
        .collect();
    if moved.is_empty() {
        return Ok(());
    }
    update(&xbel_path(), |book| {
        for (uri, path, title) in &moved {
            if !book.has_item(uri) {
                continue;
            }
            let next = file_uri(path);
            book.move_item(uri, Some(&next))?;
            if let Some(title) = title {
                book.set_title(Some(&next), title);
            }
        }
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
    fn parse_handles_non_xml_characters_written_by_glib() {
        let text = "<xbel version=\"1.0\"><bookmark href=\"file:///tmp/a\"><title>\u{fffe}&#x1;H&#105;&#1;</title></bookmark></xbel>";
        let items = parse(text).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Hi"));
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

    #[test]
    fn parse_and_update_handle_missing_fields_and_arbitrary_bytes() {
        use tear_pbt::prelude::*;

        const RUNS: usize = 250;
        const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0" xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file:///tmp/one" added="2025-01-01T00:00:00Z" modified="2025-01-01T00:00:00Z" visited="2025-01-01T00:00:00Z">
    <title>One</title>
    <info>
      <metadata owner="http://freedesktop.org">
        <mime:mime-type type="text/plain"/>
        <bookmark:applications>
          <bookmark:application name="Editor" exec="&apos;editor %u&apos;" modified="2025-01-01T00:00:00Z" count="1"/>
        </bookmark:applications>
      </metadata>
    </info>
  </bookmark>
</xbel>"#;

        let xbel_fields = gens::tuple((
            gens::bool(),
            gens::bool(),
            gens::bool(),
            gens::bool(),
            gens::bool(),
            gens::string().max_len(24),
            gens::string().max_len(24),
        ))
        .map(
                |(has_href, has_title, has_visited, has_mime, has_apps, title, visited)| {
                    let href = if has_href {
                        r#" href="file:///tmp/a""#
                    } else {
                        ""
                    };
                    let vis = if has_visited {
                        format!(r#" visited="{}""#, visited.replace(['"', '<', '&'], ""))
                    } else {
                        String::new()
                    };
                    let title_el = if has_title {
                        format!(
                            "<title>{}</title>",
                            title.replace(['<', '>', '&'], "")
                        )
                    } else {
                        String::new()
                    };
                    let mime_el = if has_mime {
                        r#"<mime:mime-type type="text/plain"/>"#
                    } else {
                        ""
                    };
                    let apps_el = if has_apps {
                        r#"<bookmark:applications><bookmark:application name="App" exec="app %u" count="1"/></bookmark:applications>"#
                    } else {
                        ""
                    };
                    format!(
                        r#"<xbel version="1.0" xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info"><bookmark{href}{vis}>{title_el}<info><metadata owner="http://freedesktop.org">{mime_el}{apps_el}</metadata></info></bookmark></xbel>"#
                    )
                    .into_bytes()
                },
            );

        let mutated = gens::tuple((gens::usize_range(0..=SAMPLE.len()), gens::bytes_len(0..=64)))
            .map(|(at, patch)| {
                let mut bytes = SAMPLE.as_bytes().to_vec();
                let at = at.min(bytes.len());
                bytes.truncate(at);
                bytes.extend_from_slice(&patch);
                bytes
            });

        let input = gens::frequency([
            (4, xbel_fields),
            (3, mutated),
            (3, gens::bytes_len(0..=256)),
        ]);

        property(input, |_, bytes| {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let _ = parse(text);
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("recently-used.xbel");
            std::fs::write(&path, &bytes).unwrap();
            let before = std::fs::read(&path).unwrap();
            let target = dir.path().join("added.txt");
            let outcome = update(&path, |book| {
                register(book, &target);
                Ok(())
            });
            match outcome {
                Ok(()) => {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let items = parse(&text).unwrap();
                    prop_assert!(items.iter().any(|item| item.href == file_uri(&target)));
                }
                Err(_) => {
                    prop_assert_eq!(std::fs::read(&path).unwrap(), before);
                }
            }
        })
        .id("fuzz-recent-parse-and-update")
        .runs(RUNS)
        .failure_dir("none")
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }
}
