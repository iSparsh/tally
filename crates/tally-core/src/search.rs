use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::entry::Entry;
use crate::listing::ListOptions;

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub list: ListOptions,
    pub max_results: usize,
    pub max_depth: usize,
    pub skip: Vec<PathBuf>,
    pub priority: Vec<PathBuf>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            list: ListOptions::default(),
            max_results: 20_000,
            max_depth: 0,
            skip: Vec::new(),
            priority: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum SearchEvent {
    Batch(Vec<Entry>),
    Progress { scanned: usize },
    Done { scanned: usize, elapsed: Duration },
    Failed(String),
}

#[derive(Clone, Default)]
pub struct SearchControl {
    pub cancel: Arc<AtomicBool>,
}

impl SearchControl {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub fn run(
    root: PathBuf,
    query: String,
    opts: SearchOptions,
    control: SearchControl,
    events: Sender<SearchEvent>,
) {
    let started = Instant::now();
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        let _ = events.send(SearchEvent::Done {
            scanned: 0,
            elapsed: started.elapsed(),
        });
        return;
    }
    let mut scanned = 0usize;
    let mut batch = Vec::new();
    let mut found = 0usize;
    let skip = opts.skip.clone();
    let priority = opts.priority.clone();
    let walker = jwalk::WalkDir::new(&root)
        .skip_hidden(!opts.list.show_hidden)
        .follow_links(opts.list.follow_links)
        .process_read_dir(move |_, _, _, children| {
            children.retain(|child| match child {
                Ok(entry) => !skip.iter().any(|skipped| entry.path() == *skipped),
                Err(_) => true,
            });
            children.sort_by_key(|child| match child {
                Ok(entry) => {
                    let path = entry.path();
                    if priority
                        .iter()
                        .any(|near| near.starts_with(&path) || path.starts_with(near))
                    {
                        0
                    } else {
                        1
                    }
                }
                Err(_) => 2,
            });
        })
        .max_depth(if opts.max_depth == 0 {
            usize::MAX
        } else {
            opts.max_depth
        })
        .into_iter()
        .filter_map(|entry| entry.ok());
    for item in walker {
        if control.cancelled() {
            if !batch.is_empty() {
                let _ = events.send(SearchEvent::Batch(std::mem::take(&mut batch)));
            }
            let _ = events.send(SearchEvent::Done {
                scanned,
                elapsed: started.elapsed(),
            });
            return;
        }
        scanned += 1;
        if scanned % 512 == 0 {
            let _ = events.send(SearchEvent::Progress { scanned });
        }
        let path = item.path();
        if path == root {
            continue;
        }
        let name = item.file_name().to_string_lossy();
        if !opts.list.show_backups && name.ends_with('~') {
            continue;
        }
        let Some(score) = fuzzy_score(&name, &query) else {
            continue;
        };
        if !opts.list.show_hidden && name.starts_with('.') {
            continue;
        }
        let mut entry = Entry::from_path(&path, opts.list.follow_links);
        entry.hidden = name.starts_with('.');
        entry.path = path.clone();
        entry.folder_items = Some(score as u64);
        batch.push(entry);
        found += 1;
        if batch.len() >= 128 {
            let _ = events.send(SearchEvent::Batch(std::mem::take(&mut batch)));
        }
        if found >= opts.max_results {
            break;
        }
    }
    if !batch.is_empty() {
        let _ = events.send(SearchEvent::Batch(batch));
    }
    let _ = events.send(SearchEvent::Done {
        scanned,
        elapsed: started.elapsed(),
    });
}

pub fn fuzzy_score(name: &str, query: &str) -> Option<u32> {
    let lower = name.to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    if let Some(pos) = lower.find(query) {
        let boundary = pos == 0
            || matches!(
                lower.as_bytes().get(pos.wrapping_sub(1)),
                Some(b' ' | b'_' | b'-' | b'.' | b'/' | b'(')
            );
        let mut score = 1000u32.saturating_sub(pos.min(900) as u32);
        if boundary {
            score += 400;
        }
        score += query.len().min(64) as u32 * 10;
        return Some(score);
    }
    let mut score = 0u32;
    let mut qi = 0;
    let mut last = None;
    for (i, ch) in lower.char_indices() {
        if qi >= query.len() {
            break;
        }
        let qch = query.as_bytes()[qi] as char;
        if ch == qch {
            score += 10;
            if last == Some(i.saturating_sub(1)) {
                score += 25;
            }
            if i == 0
                || matches!(
                    lower.as_bytes().get(i.wrapping_sub(1)),
                    Some(b' ' | b'_' | b'-' | b'.' | b'/')
                )
            {
                score += 30;
            }
            last = Some(i);
            qi += 1;
        }
    }
    (qi == query.len()).then_some(score)
}

pub fn sort_hits(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        let score = b
            .folder_items
            .unwrap_or(0)
            .cmp(&a.folder_items.unwrap_or(0));
        if score == std::cmp::Ordering::Equal {
            crate::entry::natural_cmp(&a.name, &b.name)
        } else {
            score
        }
    });
}

pub fn relative_to_root(root: &Path, entry: &Entry) -> String {
    entry
        .path
        .strip_prefix(root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| entry.path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matches_subsequences_and_substrings() {
        assert!(fuzzy_score("Screenshot.png", "shot").is_some());
        assert!(fuzzy_score("screenshot.png", "scrn").is_some());
        assert!(fuzzy_score("notes.md", "xyz").is_none());
        assert!(
            fuzzy_score("Photo.PNG", "photo").unwrap()
                > fuzzy_score("old-photo.png", "photo").unwrap()
        );
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn walks_subfolders_and_reports_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "a").unwrap();
        std::fs::write(dir.path().join("sub/alphabet.md"), "b").unwrap();
        std::fs::write(dir.path().join("sub/deep/beta.txt"), "c").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        run(
            dir.path().to_path_buf(),
            "alpha".into(),
            SearchOptions::default(),
            SearchControl::default(),
            tx,
        );
        let mut names = Vec::new();
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(2)) {
            if let SearchEvent::Batch(entries) = event {
                names.extend(entries.into_iter().map(|e| e.name));
            }
        }
        names.sort();
        assert_eq!(names, vec!["alpha.txt", "alphabet.md"]);
    }
}
