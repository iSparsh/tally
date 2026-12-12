use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::entry::Entry;
use crate::location::{file_uri, uri_to_path};

#[derive(Clone, Debug)]
pub struct RecentItem {
    pub href: String,
    pub title: Option<String>,
    pub added: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub visited: Option<SystemTime>,
    pub mime: Option<String>,
}

pub fn xbel_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
        .join("recently-used.xbel")
}

pub fn list_items() -> Result<Vec<RecentItem>> {
    let path = xbel_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    parse(&text)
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
            entry.name = title.clone();
        }
        entry.modified = item.visited.or(item.modified);
        entry.mime = item.mime.clone().or(entry.mime);
        entry.real_path = Some(path);
        out.push(entry);
    }
    Ok(out)
}

pub fn merge_folders(entries: &mut Vec<Entry>, folders: Vec<(PathBuf, SystemTime)>) {
    for (path, visited) in folders {
        if !path.is_dir() || entries.iter().any(|e| e.path == path) {
            continue;
        }
        let mut entry = Entry::from_path(&path, true);
        entry.modified = Some(visited);
        entry.real_path = Some(path);
        entries.push(entry);
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
}

pub fn parse(text: &str) -> Result<Vec<RecentItem>> {
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut out = Vec::new();
    let mut current: Option<RecentItem> = None;
    let mut in_title = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"bookmark" => {
                    let mut item = RecentItem {
                        href: String::new(),
                        title: None,
                        added: None,
                        modified: None,
                        visited: None,
                        mime: None,
                    };
                    for attr in e.attributes().flatten() {
                        let value = attr.unescape_value().unwrap_or_default().into_owned();
                        match attr.key.as_ref() {
                            b"href" => item.href = value,
                            b"added" => item.added = parse_date(&value),
                            b"modified" => item.modified = parse_date(&value),
                            b"visited" => item.visited = parse_date(&value),
                            _ => {}
                        }
                    }
                    current = Some(item);
                }
                b"title" => in_title = true,
                b"mime-type" => {
                    if let Some(item) = current.as_mut() {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"type" {
                                item.mime =
                                    Some(attr.unescape_value().unwrap_or_default().into_owned());
                            }
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Text(e)) => {
                if in_title && let Some(item) = current.as_mut() {
                    item.title = Some(e.unescape().unwrap_or_default().into_owned());
                }
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"title" => in_title = false,
                b"bookmark" => {
                    if let Some(item) = current.take().filter(|i| !i.href.is_empty()) {
                        out.push(item);
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    Ok(out)
}

fn parse_date(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Local))
        .and_then(|dt| Local.from_local_datetime(&dt.naive_local()).single())
        .map(SystemTime::from)
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .and_then(|dt| Local.from_local_datetime(&dt).single())
                .map(SystemTime::from)
        })
}

pub fn add(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Ok(());
    }
    let mut items = list_items().unwrap_or_default();
    let href = file_uri(path);
    let now = Local::now();
    let stamp = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    if let Some(item) = items.iter_mut().find(|i| i.href == href) {
        item.visited = Some(SystemTime::now());
        item.modified = Some(SystemTime::now());
    } else {
        items.push(RecentItem {
            href,
            title: path.file_name().map(|n| n.to_string_lossy().into_owned()),
            added: Some(SystemTime::now()),
            modified: Some(SystemTime::now()),
            visited: Some(SystemTime::now()),
            mime: mime_guess::from_path(path).first_raw().map(str::to_owned),
        });
    }
    let _ = stamp;
    items.retain(|i| uri_to_path(&i.href).is_some_and(|p| p.exists()) || i.visited.is_none());
    items.sort_by_key(|item| std::cmp::Reverse(item.visited));
    items.truncate(800);
    write(&items)
}

pub fn remove(paths: &[PathBuf]) -> Result<()> {
    let hrefs: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
    let mut items = list_items()?;
    items.retain(|i| !hrefs.contains(&i.href));
    write(&items)
}

pub fn clear() -> Result<()> {
    write(&[])
}

fn write(items: &[RecentItem]) -> Result<()> {
    let path = xbel_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xbel version=\"1.0\" xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\" xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\">\n",
    );
    for item in items {
        let visited = item.visited.or(item.modified).map(|t| {
            let dt: DateTime<Local> = t.into();
            dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
        });
        out.push_str("  <bookmark href=\"");
        out.push_str(&escape_attr(&item.href));
        out.push('"');
        if let Some(visited) = &visited {
            out.push_str(&format!(" visited=\"{visited}\" modified=\"{visited}\""));
        }
        out.push_str(">\n");
        if let Some(title) = &item.title {
            out.push_str("    <title>");
            out.push_str(&escape_text(title));
            out.push_str("</title>\n");
        }
        if let Some(mime) = &item.mime {
            out.push_str(&format!("    <info><metadata owner=\"http://www.freedesktop.org/standards/shared-mime-info\"><mime:mime-type type=\"{}\"/></metadata></info>\n", escape_attr(mime)));
        }
        out.push_str("  </bookmark>\n");
    }
    out.push_str("</xbel>\n");
    let tmp = path.with_extension("xbel.tmp");
    std::fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xbel_bookmarks() {
        let text = r#"<?xml version="1.0"?>
<xbel version="1.0"><bookmark href="file:///tmp/a.txt" added="2026-01-01T10:00:00Z" visited="2026-01-02T10:00:00Z">
<title>a.txt</title><info><metadata owner="x"><mime:mime-type type="text/plain"/></metadata></info></bookmark></xbel>"#;
        let items = parse(text).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].href, "file:///tmp/a.txt");
        assert_eq!(items[0].title.as_deref(), Some("a.txt"));
    }
}
