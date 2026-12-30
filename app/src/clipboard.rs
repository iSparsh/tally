use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use rune::{ClipboardOffer, Tx};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tally_core::location::{Location, file_uri, uri_to_path};

use crate::actions;
use crate::state::Ui;

const GNOME: &str = "x-special/gnome-copied-files";
const KDE: &str = "application/x-kde-cutselection";
const URI_LIST: &str = "text/uri-list";
const KDE_URIS: &str = "application/x-kde4-urilist";

const PASTED_IMAGE: &str = "Pasted image.png";
const COPY_IN_PLACE: usize = 1000;

struct Selection {
    paths: HashSet<PathBuf>,
    cut: bool,
    paste: Option<u64>,
    owner: Arc<()>,
}

static CLIP: Mutex<Option<Selection>> = Mutex::new(None);
static COPY_REQUEST: AtomicU64 = AtomicU64::new(0);
static CUTTING: AtomicBool = AtomicBool::new(false);

fn offer(paths: &[PathBuf], cut: bool) -> ClipboardOffer {
    let mut gnome = String::from(if cut { "cut" } else { "copy" });
    let mut uris = String::new();
    let mut text = Vec::with_capacity(paths.len());
    for path in paths {
        let uri = if path.is_absolute() {
            file_uri(path)
        } else {
            path.to_string_lossy().into_owned()
        };
        gnome.push('\n');
        gnome.push_str(&uri);
        uris.push_str(&uri);
        uris.push_str("\r\n");
        text.push(path.to_string_lossy());
    }
    ClipboardOffer::new()
        .mime(URI_LIST, uris.clone())
        .mime(KDE_URIS, uris)
        .mime(GNOME, gnome)
        .mime(KDE, if cut { "1" } else { "0" })
        .text(text.join("\n"))
}

pub fn drag_item(paths: &[PathBuf]) -> rune::DragItem {
    let mut item = paths
        .iter()
        .fold(rune::DragItem::new(), |item, path| item.file(path));
    if paths.iter().any(|p| !p.is_absolute()) {
        let content = offer(paths, false);
        for mime in content.formats() {
            if let Some(bytes) = content.resolve(mime) {
                item = item.data(mime, bytes);
            }
        }
    }
    item
}

pub fn copy(s: &mut Ui, cut: bool, tx: &mut Tx) {
    let selected = s.pane().selection.clone();
    if selected.is_empty() || (cut && crate::actions::refused_in_archive(s)) {
        return;
    }
    if selected.len() <= COPY_IN_PLACE {
        return set(selected.iter().collect(), cut, tx);
    }
    let request = COPY_REQUEST.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    s.services.offload(
        s.id,
        move || {
            let paths: Vec<_> = selected.iter().collect();
            (offer(&paths, cut), paths.into_iter().collect())
        },
        move |_, tx, (content, paths)| {
            if COPY_REQUEST.load(Ordering::Relaxed) == request {
                hold(content, paths, cut, tx);
            }
        },
    );
}

pub fn set(paths: Vec<PathBuf>, cut: bool, tx: &mut Tx) {
    COPY_REQUEST.fetch_add(1, Ordering::Relaxed);
    hold(offer(&paths, cut), paths.into_iter().collect(), cut, tx);
}

fn hold(content: ClipboardOffer, paths: HashSet<PathBuf>, cut: bool, tx: &mut Tx) {
    let owner = Arc::new(());
    {
        let mut clip = CLIP.lock();
        *clip = Some(Selection {
            paths,
            cut,
            paste: None,
            owner: owner.clone(),
        });
        CUTTING.store(cut, Ordering::Release);
    }
    let services = crate::services::Services::global();
    services.wake();
    tx.copy_formats(content.on_lost(move || {
        let lost = {
            let mut clip = CLIP.lock();
            let lost = clip.take_if(|clip| Arc::ptr_eq(&owner, &clip.owner));
            if lost.is_some() {
                CUTTING.store(false, Ordering::Release);
            }
            lost
        };
        if lost.is_some() {
            services.wake();
        }
    }));
}

pub fn finished(id: u64, report: &tally_core::operations::OpReport, tx: &mut Tx) {
    let mut state = CLIP.lock();
    let Some(clip) = state.as_mut().filter(|c| c.paste == Some(id)) else {
        return;
    };
    clip.paste = None;
    let moved: HashSet<_> = report.completed.iter().map(|(from, _)| from).collect();
    if moved.is_empty() {
        return;
    }
    let remaining: Vec<_> = clip
        .paths
        .iter()
        .filter(|p| !moved.contains(*p))
        .cloned()
        .collect();
    let changed = remaining.len() != clip.paths.len();
    drop(state);
    if changed {
        if remaining.is_empty() {
            set(
                report.completed.iter().map(|(_, to)| to.clone()).collect(),
                false,
                tx,
            );
        } else {
            set(remaining, true, tx);
        }
    }
}

fn uri_path(uri: &str) -> Option<PathBuf> {
    if uri.chars().any(char::is_control) {
        return None;
    }
    uri_to_path(uri).or_else(|| {
        let (scheme, _) = uri.split_once("://")?;
        tally_core::location::is_remote_scheme(scheme).then(|| PathBuf::from(uri))
    })
}

fn gnome_files(data: &[u8]) -> Option<(Vec<PathBuf>, bool)> {
    let mut lines = std::str::from_utf8(data)
        .ok()?
        .trim_end_matches('\0')
        .lines();
    let cut = match lines.next()? {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let paths = lines.map(uri_path).collect::<Option<Vec<_>>>()?;
    (!paths.is_empty()).then_some((paths, cut))
}

fn uri_list_files(data: &[u8]) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in std::str::from_utf8(data)
        .ok()?
        .trim_end_matches('\0')
        .lines()
    {
        let line = line.trim_ascii();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        paths.push(uri_path(line)?);
    }
    (!paths.is_empty()).then_some(paths)
}

fn kde_cut(data: &[u8]) -> bool {
    let end = data
        .iter()
        .rposition(|byte| *byte != 0 && !byte.is_ascii_whitespace());
    end.is_some_and(|end| data[..=end] == *b"1")
}

fn takes_files(s: &mut Ui) -> bool {
    if s.pane().location.transfer_destination().is_none() {
        actions::toast(s, "Paste needs a folder", None);
        return false;
    }
    actions::command_allowed(s, "paste")
}

fn go_to_path(s: &mut Ui, text: &str, current: impl Fn(&Ui) -> bool + Send + 'static) {
    let text = text.trim();
    let named = ["/", "~/", "file://"]
        .iter()
        .any(|start| text.starts_with(start));
    if !named || text.lines().count() > 1 {
        return;
    }
    let Some(path) = Location::from_input(text, None)
        .native_path()
        .map(Path::to_path_buf)
    else {
        return;
    };
    s.services.offload(
        s.id,
        move || {
            let found = path.symlink_metadata().is_ok().then(|| path.is_dir());
            (path, found)
        },
        move |s, _, (path, found)| match found {
            Some(true) if current(s) => s.navigate(Location::local(path)),
            Some(false) if current(s) => actions::go_to_entry(s, &path),
            _ => {}
        },
    );
}

pub fn paste(s: &mut Ui, tx: &mut Tx) {
    let pane_id = s.pane().id;
    let location = s.pane().location.clone();
    let current = move |ui: &Ui| ui.pane().id == pane_id && ui.pane().location == location;
    tx.read_clipboard_format(GNOME, move |s: &mut Ui, data, tx| {
        if !current(s) {
            return;
        }
        if let Some(data) = data {
            if !takes_files(s) {
                return;
            }
            if let Some((paths, cut)) = gnome_files(&data) {
                paste_files(s, paths, cut);
            } else {
                actions::error_with_location(
                    s,
                    "Could not read the copied files",
                    "Clipboard file list format was invalid.",
                    Some("Paste"),
                );
            }
            return;
        }
        tx.read_clipboard(move |s: &mut Ui, content, tx| {
            if !current(s) {
                return;
            }
            let offered = content.offered_types();
            let format = [KDE_URIS, URI_LIST]
                .into_iter()
                .find(|format| offered.iter().any(|m| m.eq_ignore_ascii_case(format)));
            if format.is_some() || !content.files().is_empty() {
                if !takes_files(s) {
                    return;
                }
                let cut_mime = offered
                    .iter()
                    .find(|mime| mime.eq_ignore_ascii_case(KDE))
                    .map(|mime| mime.to_string());
                let fallback = format.is_none().then(|| content.files().to_vec());
                tx.read_clipboard_format(
                    format.unwrap_or(URI_LIST),
                    move |s: &mut Ui, data, tx| {
                        if !current(s) {
                            return;
                        }
                        let Some(paths) = data.as_deref().map_or(fallback, uri_list_files) else {
                            actions::error_with_location(
                                s,
                                "Could not read the copied files",
                                "Clipboard URI list contained unsupported entries.",
                                Some("Paste"),
                            );
                            return;
                        };
                        if let Some(mime) = cut_mime {
                            tx.read_clipboard_format(&mime, move |s: &mut Ui, data, _| {
                                if current(s) {
                                    paste_files(s, paths, data.as_deref().is_some_and(kde_cut));
                                }
                            });
                        } else {
                            paste_files(s, paths, false);
                        }
                    },
                );
                return;
            }
            if let Some(image) = content.image() {
                if !takes_files(s) {
                    return;
                }
                let Some(parent) = s.pane().location.native_path().map(Path::to_path_buf) else {
                    actions::toast(s, "Paste needs a local folder", None);
                    return;
                };
                let png = image.png().to_vec();
                s.services.offload(
                    s.id,
                    move || {
                        let wanted = parent.join(PASTED_IMAGE);
                        let path = tally_core::operations::unique_path(&wanted);
                        let name = path.file_name().unwrap_or_default();
                        (parent, name.to_string_lossy().into_owned())
                    },
                    move |s, _, (parent, name)| {
                        let into = parent.clone();
                        let id = s.services.submit_operation(
                            s.id,
                            crate::services::Operation::CreateFile {
                                parent,
                                name,
                                contents: png.into(),
                                mode: tally_core::operations::new_file_mode(),
                            },
                        );
                        crate::arrivals::expect(s, id, &[&into]);
                        actions::track_job(s, id, "Paste Image");
                    },
                );
                return;
            }
            go_to_path(s, content.text(), current);
        });
    });
}

fn paste_files(ui: &mut Ui, paths: Vec<PathBuf>, cut: bool) {
    let Some(dest) = ui.pane().location.transfer_destination() else {
        actions::toast(ui, "Paste needs a folder", None);
        return;
    };
    if paths.iter().any(|path| actions::maybe_archived(path)) {
        return actions::unpack_archived(ui, paths, dest, move |ui, paths, dest| {
            paste_plain(ui, paths, dest, cut);
        });
    }
    paste_plain(ui, paths, dest, cut);
}

fn paste_plain(ui: &mut Ui, paths: Vec<PathBuf>, dest: PathBuf, cut: bool) {
    let mut state = CLIP.lock();
    let owned = state.as_mut().filter(|c| {
        cut && c.cut && c.paths.len() == paths.len() && paths.iter().all(|p| c.paths.contains(p))
    });
    if owned.as_ref().is_some_and(|c| c.paste.is_some()) {
        return;
    }
    let job = actions::paste_paths(ui, paths, dest, cut);
    if let Some(clip) = owned {
        clip.paste = Some(job);
    }
}

pub fn summary() -> Option<(usize, bool)> {
    CLIP.lock().as_ref().map(|c| (c.paths.len(), c.cut))
}

pub fn is_cut(path: &Path) -> bool {
    CUTTING.load(Ordering::Acquire)
        && CLIP
            .lock()
            .as_ref()
            .is_some_and(|c| c.cut && c.paths.contains(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_cut_cannot_replace_a_newer_copy() {
        crate::isolated_test::run(
            "clipboard::tests::a_slow_cut_cannot_replace_a_newer_copy",
            || {
                use crate::keys::tests::{Fixture, until};
                let mut f = Fixture::new(&["new"]);
                let new = f.path("new");
                f.rt.update(|s, tx| {
                    s.pane_mut().selection = (0..=COPY_IN_PLACE)
                        .map(|n| PathBuf::from(format!("/tmp/{n}")))
                        .collect();
                    copy(s, true, tx);
                    set(vec![new.clone()], false, tx);
                });
                until(&mut f, |_| true);
                assert_eq!(summary(), Some((1, false)));
                assert!(CLIP.lock().as_ref().unwrap().paths.contains(&new));
            },
        );
    }

    #[test]
    fn partial_moves_keep_only_unfinished_cut_items_and_respect_new_owners() {
        crate::isolated_test::run(
            "clipboard::tests::partial_moves_keep_only_unfinished_cut_items_and_respect_new_owners",
            || {
                use crate::keys::tests::Fixture;
                use tally_core::operations::{OpContext, move_paths};
                let mut f = Fixture::new(&["first", "second", "new"]);
                let first = f.path("first");
                let second = f.path("second");
                let dest = f.path("dest");
                std::fs::create_dir(&dest).unwrap();
                let paths = vec![first.clone(), second.clone()];
                std::fs::remove_file(&second).unwrap();
                let report = move_paths(&paths, &dest, &OpContext::default());
                assert_eq!(report.failed.len(), 1);
                f.rt.update(|_, tx| {
                    set(paths, true, tx);
                    CLIP.lock().as_mut().unwrap().paste = Some(5);
                    finished(5, &report, tx);
                    assert!(!is_cut(&first));
                    assert!(is_cut(&second));
                    CLIP.lock().as_mut().unwrap().paste = Some(6);
                    set(vec![first.clone()], false, tx);
                    finished(6, &report, tx);
                    assert_eq!(summary(), Some((1, false)));
                    assert!(CLIP.lock().as_ref().unwrap().paths.contains(&first));
                });
            },
        );
    }

    #[test]
    fn remote_and_local_files_are_available_to_other_desktops_and_terminals() {
        let paths = vec![
            PathBuf::from("/tmp/a b"),
            PathBuf::from("sftp://example.org/x%20y"),
        ];
        let content = offer(&paths, false);
        let drag = drag_item(&paths);
        assert_eq!(drag.paths(), paths);
        assert_eq!(
            drag.custom_data()
                .find(|(mime, _)| *mime == "text/uri-list")
                .unwrap()
                .1,
            b"file:///tmp/a%20b\r\nsftp://example.org/x%20y\r\n"
        );
        assert_eq!(
            content.resolve("text/plain").unwrap(),
            b"/tmp/a b\nsftp://example.org/x%20y"
        );
        for ty in ["text/uri-list", "application/x-kde4-urilist"] {
            assert_eq!(
                content.resolve(ty).unwrap(),
                b"file:///tmp/a%20b\r\nsftp://example.org/x%20y\r\n"
            );
        }
        assert_eq!(
            gnome_files(&content.resolve(GNOME).unwrap()),
            Some((paths, false))
        );
    }

    #[test]
    fn cut_and_copy_use_desktop_file_formats() {
        let paths = vec![PathBuf::from("/tmp/a#b\nc"), PathBuf::from("/tmp/x y")];
        let content = offer(&paths, true);
        assert_eq!(content.resolve(KDE).unwrap(), b"1");
        assert_eq!(
            content.resolve(GNOME).unwrap(),
            b"cut\nfile:///tmp/a%23b%0Ac\nfile:///tmp/x%20y"
        );
        assert_eq!(
            gnome_files(b"copy\r\nfile:///tmp/a%23b%0Ac\r\nfile://localhost/tmp/x%20y\r\n"),
            Some((paths, false))
        );
        assert!(gnome_files(b"cut\nfile:///tmp/a\nfile://another-host/tmp/b").is_none());
    }

    #[test]
    fn a_terminated_kde_cut_marker_is_still_a_cut() {
        for data in [&b"1"[..], b"1\0", b"1\n", b"1\r\n\0"] {
            assert!(kde_cut(data), "{data:?}");
        }
        for data in [&b""[..], b"0", b"0\0", b"10", b"\0"] {
            assert!(!kde_cut(data), "{data:?}");
        }
    }

    #[test]
    fn uri_lists_keep_remote_entries_but_refuse_unsupported_ones() {
        assert_eq!(
            uri_list_files(
                b"# copied files\r\nfile:///tmp/a%20b\r\n\r\nsftp://user@example.org/x%20y\r\n"
            ),
            Some(vec![
                PathBuf::from("/tmp/a b"),
                PathBuf::from("sftp://user@example.org/x%20y"),
            ])
        );
        assert_eq!(
            gnome_files(b"cut\nfile:///tmp/a\nsftp://example.org/x"),
            Some((
                vec![
                    PathBuf::from("/tmp/a"),
                    PathBuf::from("sftp://example.org/x")
                ],
                true
            ))
        );
        assert!(uri_list_files(b"file:///tmp/a\r\nfile://elsewhere/tmp/b\r\n").is_none());
        assert!(uri_list_files(b"file:///tmp/a\r\nhttp://example.org/b\r\n").is_none());
        assert!(uri_list_files(b"sftp://example.org/a\0b\r\n").is_none());
        assert!(uri_list_files(b"# only comments\r\n").is_none());
    }
}
