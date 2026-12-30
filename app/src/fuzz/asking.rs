use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use regex::Regex;
use rune::{Key, KeyEvent, Mods, Runtime};
use serde_json::{Value, json};
use tally_core::config::Config;
use tally_core::location::{self, Location};
use tally_core::operations::{Conflict, DeleteTarget};
use tear_pbt::prelude::*;

use crate::services::{PortalRequest, PortalResponse, Services};
use crate::state::{Dialog, FocusArea, PendingArchive, Ui, pane_focus_key};

use super::{Act, App, FRAMES, TEXTS, home, seal};

const WORK: &str = "work";
const SIZE: (f32, f32) = (1280.0, 800.0);
const ESC_LIMIT: usize = 6;
const MAX_NOISE: usize = 4;
const FINDS: [&str; 12] = [
    "a",
    "",
    ".",
    "txt",
    "[",
    "*?{",
    "\\",
    "(",
    "^",
    " ",
    "line\nbreak",
    "\u{202e}",
];
const REPLACES: [&str; 17] = [
    "",
    "x",
    " b ",
    "line\nbreak",
    "\u{202e}abc",
    "👩‍👩‍👧",
    " ",
    "../..",
    "/",
    "a/b",
    "[",
    "*?{",
    "café",
    "a",
    "file",
    "x",
    "no-extension",
];

fn work() -> PathBuf {
    home().join(WORK)
}

fn put(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn fixture() {
    let work = work();
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::create_dir_all(work.join("folder")).unwrap();
    for (name, body) in [
        ("a.txt", "alpha\n"),
        ("b.txt", "beta\n"),
        ("c.md", "gamma\n"),
        ("café.md", "accent\n"),
        (".hidden", "dot\n"),
        ("noext", "none\n"),
        ("a.b.c", "dots\n"),
        ("with space.txt", "space\n"),
    ] {
        put(&work.join(name), body.as_bytes());
    }
    put(&work.join("sub/inner.txt"), b"inner\n");
    put(&work.join("pack.zip"), b"not a zip");
    put(&work.join("good.tar.gz"), &super::tarball());
    let trash = home().join(".local/share/Trash");
    let _ = fs::create_dir_all(trash.join("files"));
    let _ = fs::create_dir_all(trash.join("info"));
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DiskEntry {
    Dir,
    File(Vec<u8>),
    Link(PathBuf),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Disk(BTreeMap<PathBuf, DiskEntry>);

fn snapshot(root: &Path) -> Disk {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, DiskEntry>) {
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let key = rel.to_path_buf();
            if meta.file_type().is_symlink() {
                out.insert(
                    key,
                    DiskEntry::Link(fs::read_link(&path).unwrap_or_default()),
                );
            } else if meta.is_dir() {
                out.insert(key, DiskEntry::Dir);
                walk(root, &path, out);
            } else if meta.is_file() {
                let bytes = fs::read(&path).unwrap_or_default();
                out.insert(key, DiskEntry::File(bytes));
            } else {
                out.insert(key, DiskEntry::Other);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    Disk(out)
}

fn config_text() -> String {
    let config = Services::global().config();
    let path = home().join(".config-snapshot.toml");
    config.save_to(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let _ = fs::remove_file(&path);
    text
}

fn reset_config() {
    Services::global().update_config_silent(|c| *c = Config::default());
}

fn sealed(name: &str, work: impl FnOnce()) {
    if !seal(name) {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    work();
}

impl App {
    fn tick(&mut self, step: f64) {
        self.frame(step);
        let requests = self.rt.take_paste_requests();
        for request in &requests {
            self.rt.complete_paste(request.id, None);
        }
        if !requests.is_empty() {
            self.frame(step);
        }
    }
}

fn build_app(dark: bool, ui: Ui) -> App {
    let mut rt = Runtime::new(ui, crate::view::view, SIZE, rune::Env::new(dark, 1.0));
    rt.on_key = Some(crate::keys::on_key);
    rt.poll = Some(crate::runtime::poll);
    rt.update(|s, _| crate::runtime::setup(s, std::sync::Arc::new(|| ())));
    let mut app = App { rt, size: SIZE };
    app.tick(FRAMES[1]);
    app
}

fn wait_for(app: &mut App, what: &str, mut done: impl FnMut(&App) -> bool) {
    let mut seen = false;
    crate::patience::wait_shown(what, || {
        app.tick(FRAMES[1]);
        seen |= done(app);
        seen && app.quiet()
    });
    app.tick(FRAMES[1]);
}

fn focus_pane(app: &mut App) {
    let key = pane_focus_key(app.rt.state.pane().id);
    app.rt.update(|s, tx| {
        s.focus = FocusArea::View;
        tx.focus(key, true);
    });
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
}

fn window_app(dark: bool) -> App {
    let ui = Ui::new(Some(Location::local(work())), None);
    let mut app = build_app(dark, ui);
    wait_for(&mut app, "the work folder", |app| {
        let pane = app.rt.state.pane();
        !app.rt.state.places.is_empty()
            && !pane.loading
            && pane.entries.position(&work().join("a.txt")).is_some()
    });
    focus_pane(&mut app);
    app
}

fn press(app: &mut App, key: Key, mods: Mods) {
    app.rt.key(KeyEvent { key, mods });
    app.tick(FRAMES[1]);
}

fn command(app: &mut App, action: &str, args: Value) {
    app.command(action, args);
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
}

fn select(app: &mut App, names: &[&str]) {
    let paths: Vec<String> = names
        .iter()
        .map(|name| work().join(name).to_string_lossy().into_owned())
        .collect();
    command(app, "select", json!({ "paths": paths }));
}

fn ctrl() -> Mods {
    Mods {
        cmd: true,
        ctrl: true,
        ..Mods::default()
    }
}

fn shift() -> Mods {
    Mods {
        shift: true,
        ..Mods::default()
    }
}

fn text_at(at: u8) -> String {
    TEXTS[usize::from(at) % TEXTS.len()].to_owned()
}

fn feed_text(app: &mut App, at: u8, how: u8) {
    let text = text_at(at);
    match how % 3 {
        0 => {
            for ch in text.chars() {
                app.rt.key(KeyEvent {
                    key: Key::Text(ch.to_string()),
                    mods: Mods::default(),
                });
            }
        }
        1 => app.rt.paste(&text),
        _ => {
            let end = text.len();
            app.rt
                .ime(rune::Ime::Preedit(text.clone(), Some((0, end)), Vec::new()));
            app.tick(FRAMES[1]);
            app.rt.ime(rune::Ime::Commit(text));
        }
    }
    app.tick(FRAMES[1]);
}

fn all_closed(app: &App) -> bool {
    let s = &app.rt.state;
    s.dialog.is_none()
        && s.inline_edit.is_none()
        && s.location_edit.is_none()
        && !s.search_open
        && s.palette.is_none()
        && s.settings.is_none()
        && s.glance.is_none()
        && s.context_menu.is_none()
        && !s.operations_open
        && !s.menus.main_open
        && !s.menus.display_open
        && s.conflicts.is_empty()
}

fn focused_key(app: &App) -> Option<String> {
    app.rt
        .elements()
        .into_iter()
        .find(|e| e.focused)
        .map(|e| e.key.unwrap_or(e.path))
}

fn click_matching(app: &mut App, role: &str, label: &str) -> bool {
    let path = app
        .rt
        .elements()
        .into_iter()
        .find(|e| {
            !e.inert
                && e.opacity > 0.0
                && (role.is_empty() || e.role.starts_with(role))
                && (e.label.as_deref() == Some(label) || e.text.as_deref() == Some(label))
        })
        .map(|e| e.path);
    let Some(path) = path else { return false };
    let clicked = app.rt.try_click(&path).is_ok();
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
    clicked
}

fn click_key(app: &mut App, key: &str) -> bool {
    let path = app
        .rt
        .elements()
        .into_iter()
        .find(|e| !e.inert && e.opacity > 0.0 && e.key.as_deref() == Some(key))
        .map(|e| e.path);
    let Some(path) = path else { return false };
    let clicked = app.rt.try_click(&path).is_ok();
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
    clicked
}

fn focus_label(app: &mut App, label: &str) -> bool {
    for _ in 0..18 {
        let hit = app
            .rt
            .elements()
            .into_iter()
            .find(|e| e.focused)
            .is_some_and(|e| {
                [e.label, e.accessible_name, e.text]
                    .into_iter()
                    .flatten()
                    .any(|name| name == label)
            });
        if hit {
            return true;
        }
        press(app, Key::Tab, Mods::default());
    }
    false
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum OpenKind {
    RenameInline,
    NewFolder,
    NewFile,
    BatchRename,
    Compress,
    ExtractTo,
    Properties,
    DeleteConfirm,
    OpenWith,
    EmptyTrash,
    ClearRecent,
    RestoreItem,
    ErrorDetails,
    Scripts,
    Drop,
    Quit,
    Password,
    ReplaceSave,
    Conflict,
}

fn open_kind(app: &mut App, kind: OpenKind) {
    match kind {
        OpenKind::RenameInline => {
            select(app, &["a.txt"]);
            press(app, Key::Function(2), Mods::default());
        }
        OpenKind::NewFolder => press(
            app,
            Key::Command('n'),
            Mods {
                shift: true,
                ..ctrl()
            },
        ),
        OpenKind::NewFile => press(
            app,
            Key::Command('n'),
            Mods {
                alt: true,
                ..ctrl()
            },
        ),
        OpenKind::BatchRename => {
            select(app, &["a.txt", "b.txt"]);
            press(app, Key::Function(2), Mods::default());
        }
        OpenKind::Compress => {
            select(app, &["a.txt"]);
            app.rt.update(|s, _| crate::actions::compress_dialog(s));
            app.tick(FRAMES[1]);
        }
        OpenKind::ExtractTo => {
            select(app, &["pack.zip"]);
            app.rt.update(|s, _| crate::actions::extract_to_dialog(s));
            app.tick(FRAMES[1]);
        }
        OpenKind::Properties => {
            select(app, &["a.txt"]);
            let path = work().join("a.txt");
            app.rt
                .update(move |s, _| crate::actions::open_properties(s, path));
            app.tick(FRAMES[1]);
        }
        OpenKind::DeleteConfirm => {
            select(app, &["a.txt"]);
            press(app, Key::Delete, shift());
        }
        OpenKind::OpenWith => {
            select(app, &["a.txt"]);
            app.rt.update(|s, _| crate::actions::open_with_dialog(s));
            app.tick(FRAMES[1]);
        }
        OpenKind::EmptyTrash => {
            let target = DeleteTarget::local(work().join("a.txt")).unwrap();
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::EmptyTrash {
                    targets: vec![target],
                    size: 12,
                });
            });
            app.tick(FRAMES[1]);
        }
        OpenKind::ClearRecent => {
            app.rt.update(|s, _| s.dialog = Some(Dialog::ClearRecent));
            app.tick(FRAMES[1]);
        }
        OpenKind::RestoreItem => {
            let entry = tally_core::Entry::from_path(work().join("a.txt"), false);
            app.rt
                .update(move |s, _| s.dialog = Some(Dialog::RestoreItem(Box::new(entry))));
            app.tick(FRAMES[1]);
        }
        OpenKind::ErrorDetails => {
            app.rt.update(|s, _| {
                let report =
                    crate::diagnostics::ErrorReport::new("Could not copy", "Permission denied")
                        .operation("Copy")
                        .location(&Location::local(work()));
                crate::actions::open_error_report(s, report);
            });
            app.tick(FRAMES[1]);
        }
        OpenKind::Scripts => {
            let paths = vec![work().join("a.txt")];
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::PluginInput {
                    plugin_id: "example.checksums".into(),
                    action_id: "sha256".into(),
                    input: tally_core::plugins::InputDef {
                        key: "checksum".into(),
                        title: "Verify Checksum".into(),
                        label: "Checksum".into(),
                        submit: "Verify".into(),
                        placeholder: String::new(),
                        max_chars: 128,
                    },
                    edit: rune::TextEdit::new(""),
                    paths: paths.clone(),
                    folder: Some(work()),
                    surface: tally_core::plugins::MenuSurface::File,
                    error: None,
                });
            });
            app.tick(FRAMES[1]);
        }
        OpenKind::Drop => {
            let paths = vec![work().join("a.txt")];
            let dest = work().join("folder");
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::Drop {
                    paths: paths.clone(),
                    dest: dest.clone(),
                });
            });
            app.tick(FRAMES[1]);
        }
        OpenKind::Quit => {
            app.rt.update(|s, _| s.dialog = Some(Dialog::Quit));
            app.tick(FRAMES[1]);
        }
        OpenKind::Password => {
            let archive = work().join("pack.zip");
            let dest = work().join("out");
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::Password {
                    action: PendingArchive::Extract {
                        archive: archive.clone(),
                        members: None,
                        named: Vec::new(),
                        dest: dest.clone(),
                    },
                    edit: rune::TextEdit::new(""),
                    wrong: false,
                });
            });
            app.tick(FRAMES[1]);
        }
        OpenKind::ReplaceSave => {
            let path = work().join("a.txt");
            app.rt
                .update(move |s, _| s.dialog = Some(Dialog::ReplaceSave(vec![path])));
            app.tick(FRAMES[1]);
        }
        OpenKind::Conflict => {
            let conflict = Conflict {
                source: work().join("a.txt"),
                destination: work().join("folder/a.txt"),
                is_dir: false,
                top_level: true,
            };
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::Conflict {
                    conflict: conflict.clone(),
                    apply_to_all: false,
                });
            });
            app.tick(FRAMES[1]);
        }
    }
}

fn opened_kind(app: &App, kind: OpenKind) -> bool {
    let s = &app.rt.state;
    match kind {
        OpenKind::RenameInline | OpenKind::NewFolder | OpenKind::NewFile => s.inline_edit.is_some(),
        OpenKind::BatchRename => matches!(s.dialog, Some(Dialog::BatchRename { .. })),
        OpenKind::Compress => matches!(s.dialog, Some(Dialog::Compress { .. })),
        OpenKind::ExtractTo => matches!(s.dialog, Some(Dialog::ExtractTo { .. })),
        OpenKind::Properties => matches!(s.dialog, Some(Dialog::Properties { .. })),
        OpenKind::DeleteConfirm => matches!(s.dialog, Some(Dialog::ConfirmDelete { .. })),
        OpenKind::OpenWith => matches!(s.dialog, Some(Dialog::OpenWith { .. })),
        OpenKind::EmptyTrash => matches!(s.dialog, Some(Dialog::EmptyTrash { .. })),
        OpenKind::ClearRecent => matches!(s.dialog, Some(Dialog::ClearRecent)),
        OpenKind::RestoreItem => matches!(s.dialog, Some(Dialog::RestoreItem(_))),
        OpenKind::ErrorDetails => matches!(s.dialog, Some(Dialog::ErrorDetails { .. })),
        OpenKind::Scripts => matches!(s.dialog, Some(Dialog::PluginInput { .. })),
        OpenKind::Drop => matches!(s.dialog, Some(Dialog::Drop { .. })),
        OpenKind::Quit => matches!(s.dialog, Some(Dialog::Quit)),
        OpenKind::Password => matches!(s.dialog, Some(Dialog::Password { .. })),
        OpenKind::ReplaceSave => matches!(s.dialog, Some(Dialog::ReplaceSave(_))),
        OpenKind::Conflict => matches!(s.dialog, Some(Dialog::Conflict { .. })),
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum Noise {
    #[arbitrary(weight = 5)]
    Type(u8),
    #[arbitrary(weight = 2)]
    Paste(u8),
    #[arbitrary(weight = 2)]
    Compose(u8),
    #[arbitrary(weight = 2)]
    Key(u8),
}

fn apply_noise(app: &mut App, noise: &Noise, inline: bool) {
    match noise {
        Noise::Type(at) => {
            let on_button = app
                .rt
                .elements()
                .iter()
                .any(|e| e.focused && e.role == "button");
            let presses = text_at(*at).contains(char::is_whitespace);
            if !(on_button && presses) {
                feed_text(app, *at, 0);
            }
        }
        Noise::Paste(at) => feed_text(app, *at, 1),
        Noise::Compose(at) => feed_text(app, *at, 2),
        Noise::Key(at) => {
            let key = match *at % 12 {
                0 => Key::Backspace,
                1 => Key::Left,
                2 => Key::Right,
                3 => Key::Home,
                4 => Key::End,
                5 if !inline => Key::Up,
                6 if !inline => Key::Down,
                7 if !inline => Key::Tab,
                8 => Key::Delete,
                9 => Key::PageUp,
                10 => Key::PageDown,
                _ => Key::Insert,
            };
            press(app, key, Mods::default());
        }
    }
}

fn close_with_escape(app: &mut App) -> usize {
    let mut presses = 0;
    while presses < ESC_LIMIT && !all_closed(app) {
        press(app, Key::Escape, Mods::default());
        app.tick(FRAMES[1]);
        presses += 1;
    }
    presses
}

fn assert_focus_visible(app: &App, what: &str) {
    let focused: Vec<_> = app
        .rt
        .elements()
        .into_iter()
        .filter(|element| element.focused)
        .collect();
    prop_assert!(!focused.is_empty(), "{what}: nothing has focus");
    for element in focused {
        prop_assert!(!element.inert, "{what}: focus is inert at {}", element.path);
        prop_assert!(
            element.opacity > 0.0,
            "{what}: focus is transparent at {}",
            element.path
        );
        prop_assert!(
            element.rect[2] > 0.0 && element.rect[3] > 0.0,
            "{what}: focus has no size at {}: {:?}",
            element.path,
            element.rect
        );
        prop_assert!(
            element.rect[0] + element.rect[2] > 0.0
                && element.rect[1] + element.rect[3] > 0.0
                && element.rect[0] < app.size.0
                && element.rect[1] < app.size.1,
            "{what}: focus is offscreen at {}: {:?}",
            element.path,
            element.rect
        );
    }
}

fn open_kind_sequence(cx: &mut PropCx<'_>, dark: bool, kind: OpenKind, noise: Vec<Noise>) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let pane = pane_focus_key(app.rt.state.pane().id);
    open_kind(&mut app, kind);
    wait_for(&mut app, "dialog", |app| opened_kind(app, kind));
    prop_assert!(opened_kind(&app, kind), "{kind:?} did not open");
    assert_focus_visible(&app, &format!("{kind:?}"));
    let inline = matches!(
        kind,
        OpenKind::RenameInline | OpenKind::NewFolder | OpenKind::NewFile
    );
    cx.collect(if inline { "inline" } else { "dialog" });
    for noise in &noise {
        apply_noise(&mut app, noise, inline);
        app.check("noise");
        if all_closed(&app) {
            break;
        }
    }
    let presses = close_with_escape(&mut app);
    prop_assert!(
        all_closed(&app),
        "still open after {presses} escapes: {kind:?}"
    );
    prop_assert_eq!(snapshot(&work()), before_disk, "files changed for {kind:?}");
    prop_assert_eq!(
        config_text(),
        before_config,
        "settings changed for {kind:?}"
    );
    prop_assert_eq!(
        focused_key(&app),
        Some(pane),
        "focus did not return to the pane after {kind:?}"
    );
}

#[test]
fn escape_cancels_dialogs_and_inputs_without_touching_files() {
    sealed(
        "fuzz::asking::escape_cancels_dialogs_and_inputs_without_touching_files",
        || {
            property(
                (
                    gens::bool(),
                    OpenKind::arbitrary(),
                    gens::vec(Noise::arbitrary(), 0..=MAX_NOISE),
                ),
                |cx, (dark, kind, noise)| open_kind_sequence(cx, dark, kind, noise),
            )
            .id("asking-escape-cancels")
            .runs(6)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Surface {
    Location,
    Search,
    Rename,
    NewFolder,
    NewFile,
    BatchRename,
    Compress,
    Extract,
    Palette,
    Glance,
}

fn open_surface(app: &mut App, surface: Surface) {
    match surface {
        Surface::Location => press(app, Key::Command('l'), ctrl()),
        Surface::Search => press(app, Key::Command('f'), ctrl()),
        Surface::Rename => {
            select(app, &["a.txt"]);
            press(app, Key::Function(2), Mods::default());
        }
        Surface::NewFolder => press(
            app,
            Key::Command('n'),
            Mods {
                shift: true,
                ..ctrl()
            },
        ),
        Surface::NewFile => press(
            app,
            Key::Command('n'),
            Mods {
                alt: true,
                ..ctrl()
            },
        ),
        Surface::BatchRename => {
            select(app, &["a.txt", "b.txt"]);
            press(app, Key::Function(2), Mods::default());
        }
        Surface::Compress => {
            select(app, &["a.txt"]);
            app.rt.update(|s, _| crate::actions::compress_dialog(s));
            app.tick(FRAMES[1]);
        }
        Surface::Extract => {
            select(app, &["pack.zip"]);
            app.rt.update(|s, _| crate::actions::extract_to_dialog(s));
            app.tick(FRAMES[1]);
        }
        Surface::Palette => press(app, Key::Command('p'), ctrl()),
        Surface::Glance => {
            select(app, &["a.txt"]);
            press(app, Key::Text(" ".into()), Mods::default());
        }
    }
}

fn surface_opened(app: &App, surface: Surface) -> bool {
    let s = &app.rt.state;
    match surface {
        Surface::Location => s.location_edit.is_some(),
        Surface::Search => s.search_open,
        Surface::Rename | Surface::NewFolder | Surface::NewFile => s.inline_edit.is_some(),
        Surface::BatchRename => matches!(s.dialog, Some(Dialog::BatchRename { .. })),
        Surface::Compress => matches!(s.dialog, Some(Dialog::Compress { .. })),
        Surface::Extract => matches!(s.dialog, Some(Dialog::ExtractTo { .. })),
        Surface::Palette => s.palette.is_some(),
        Surface::Glance => s.glance.is_some(),
    }
}

fn surface_inline(surface: Surface) -> bool {
    matches!(
        surface,
        Surface::Rename | Surface::NewFolder | Surface::NewFile
    )
}

fn surface_sequence(cx: &mut PropCx<'_>, dark: bool, surface: Surface, noise: Vec<Noise>) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let pane = pane_focus_key(app.rt.state.pane().id);
    open_surface(&mut app, surface);
    wait_for(&mut app, "surface", |app| surface_opened(app, surface));
    prop_assert!(surface_opened(&app, surface), "{surface:?} did not open");
    assert_focus_visible(&app, surface.name());
    cx.collect(surface.name());
    let inline = surface_inline(surface);
    for noise in &noise {
        apply_noise(&mut app, noise, inline);
        app.check("surface noise");
        if all_closed(&app) {
            break;
        }
    }
    let presses = close_with_escape(&mut app);
    prop_assert!(
        all_closed(&app),
        "still open after {presses} escapes on {surface:?}"
    );
    if matches!(surface, Surface::Search) {
        wait_for(&mut app, "search restore", |app| {
            !app.rt.state.pane().loading
        });
    } else {
        app.tick(FRAMES[1]);
    }
    prop_assert_eq!(
        app.rt.state.pane().location.native_path(),
        Some(work().as_path()),
        "location changed on {surface:?}"
    );
    prop_assert_eq!(
        snapshot(&work()),
        before_disk,
        "files changed on {surface:?}"
    );
    prop_assert_eq!(
        config_text(),
        before_config,
        "settings changed on {surface:?}"
    );
    prop_assert_eq!(
        focused_key(&app),
        Some(pane),
        "focus did not return to the pane after {surface:?}"
    );
}

impl Surface {
    fn name(self) -> &'static str {
        match self {
            Surface::Location => "location",
            Surface::Search => "search",
            Surface::Rename => "rename",
            Surface::NewFolder => "new-folder",
            Surface::NewFile => "new-file",
            Surface::BatchRename => "batch-rename",
            Surface::Compress => "compress",
            Surface::Extract => "extract",
            Surface::Palette => "palette",
            Surface::Glance => "glance",
        }
    }
}

#[test]
fn typed_text_and_escape_leave_files_and_settings_alone() {
    sealed(
        "fuzz::asking::typed_text_and_escape_leave_files_and_settings_alone",
        || {
            property(
                (
                    gens::bool(),
                    Surface::arbitrary(),
                    gens::vec(Noise::arbitrary(), 0..=MAX_NOISE),
                ),
                |cx, (dark, surface, noise)| surface_sequence(cx, dark, surface, noise),
            )
            .id("asking-typed-text-isolated")
            .runs(7)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

const RENAME_FILES: [&str; 4] = ["a.txt", "b.txt", "with space.txt", "café.md"];

fn split_name(name: &str, keep_ext: bool) -> (&str, &str) {
    let split = match name.rfind('.') {
        Some(i) if keep_ext && i > 0 => i,
        _ => name.len(),
    };
    name.split_at(split)
}

fn expected_new_name(
    name: &str,
    find: &str,
    replace: &str,
    regex: bool,
    keep_ext: bool,
) -> Result<String, ()> {
    let (stem, ext) = split_name(name, keep_ext);
    let next = if regex {
        let pattern = Regex::new(find).map_err(|_| ())?;
        pattern.replace_all(stem, replace).into_owned()
    } else if find.is_empty() {
        stem.to_owned()
    } else {
        stem.replace(find, replace)
    };
    let raw = format!("{next}{ext}");
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\0')
        || trimmed.len() > tally_core::operations::NAME_MAX_BYTES
    {
        return Err(());
    }
    Ok(trimmed.to_owned())
}

fn expected_pairs(
    find: &str,
    replace: &str,
    regex: bool,
    keep_ext: bool,
) -> Result<Vec<(PathBuf, PathBuf)>, ()> {
    let mut pairs = Vec::new();
    for name in RENAME_FILES {
        let new_name = expected_new_name(name, find, replace, regex, keep_ext)?;
        if new_name != name {
            pairs.push((work().join(name), work().join(new_name)));
        }
    }
    Ok(pairs)
}

fn expected_disk(before: &Disk, pairs: &[(PathBuf, PathBuf)]) -> Disk {
    let mut map = before.0.clone();
    let originals: Vec<(PathBuf, DiskEntry)> = pairs
        .iter()
        .filter_map(|(from, _)| {
            let rel = from.strip_prefix(work()).ok()?.to_path_buf();
            let entry = map.remove(&rel)?;
            Some((rel, entry))
        })
        .collect();
    for ((_, to), (_, entry)) in pairs.iter().zip(originals) {
        let rel = to.strip_prefix(work()).unwrap().to_path_buf();
        map.insert(rel, entry);
    }
    Disk(map)
}

fn rename_collides(pairs: &[(PathBuf, PathBuf)]) -> bool {
    let sources: BTreeSet<&Path> = pairs.iter().map(|(from, _)| from.as_path()).collect();
    let mut targets = BTreeSet::new();
    for (_, to) in pairs {
        if !targets.insert(to.as_path()) {
            return true;
        }
        if !sources.contains(to.as_path()) && to.symlink_metadata().is_ok() {
            return true;
        }
    }
    false
}

fn new_notice(app: &App, before: &BTreeSet<u64>) -> Option<String> {
    app.rt
        .state
        .toasts
        .entries()
        .iter()
        .find(|entry| !before.contains(&entry.id))
        .map(|entry| entry.options.title.clone())
}

fn new_toast(app: &App, before: &BTreeSet<u64>) -> Option<String> {
    app.rt
        .state
        .toasts
        .entries()
        .iter()
        .find(|entry| !before.contains(&entry.id) && entry.options.error.is_some())
        .map(|entry| entry.options.title.clone())
}

fn batch_rename_sequence(
    cx: &mut PropCx<'_>,
    dark: bool,
    regex: bool,
    keep_ext: bool,
    find_at: u8,
    replace_at: u8,
) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    let before_disk = snapshot(&work());
    select(&mut app, &RENAME_FILES);
    press(&mut app, Key::Function(2), Mods::default());
    wait_for(&mut app, "batch rename", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::BatchRename { .. }))
    });
    let find = FINDS[usize::from(find_at) % FINDS.len()].to_owned();
    let replace = REPLACES[usize::from(replace_at) % REPLACES.len()].to_owned();
    let (f, r) = (find.clone(), replace.clone());
    app.rt.update(move |s, _| {
        if let Some(Dialog::BatchRename {
            find,
            replace,
            regex: regex_flag,
            keep_ext: keep_flag,
            ..
        }) = &mut s.dialog
        {
            find.replace_text(f);
            replace.replace_text(r);
            *regex_flag = regex;
            *keep_flag = keep_ext;
        }
    });
    app.tick(FRAMES[1]);
    let expected = expected_pairs(&find, &replace, regex, keep_ext);
    let collision = expected.as_ref().is_ok_and(|pairs| rename_collides(pairs));
    cx.collect(match (regex, expected.is_err(), collision) {
        (false, true, _) => "literal-bad",
        (true, true, _) => "regex-bad",
        (_, _, true) => "collision",
        _ => "rename",
    });
    let baseline_jobs: BTreeSet<u64> = app.rt.state.jobs.iter().map(|job| job.id).collect();
    let baseline_toasts: BTreeSet<u64> = app
        .rt
        .state
        .toasts
        .entries()
        .iter()
        .map(|entry| entry.id)
        .collect();
    let confirmed = click_matching(&mut app, "button", "Rename") || {
        press(&mut app, Key::Enter, Mods::default());
        true
    };
    prop_assert!(confirmed, "could not confirm rename");
    if expected.is_err() {
        wait_for(&mut app, "the rename problem", |app| {
            matches!(
                app.rt.state.dialog,
                Some(Dialog::BatchRename {
                    problem: Some(_),
                    ..
                })
            )
        });
        prop_assert!(
            app.rt
                .state
                .jobs
                .iter()
                .all(|job| baseline_jobs.contains(&job.id)),
            "a refused rename started a job"
        );
        prop_assert_eq!(
            snapshot(&work()),
            before_disk,
            "a refused rename changed files"
        );
        press(&mut app, Key::Escape, Mods::default());
        prop_assert!(app.rt.state.dialog.is_none());
        return;
    }
    wait_for(&mut app, "rename dialog to close", |app| {
        app.rt.state.dialog.is_none()
    });
    if expected.as_ref().is_ok_and(Vec::is_empty) {
        for _ in 0..6 {
            app.tick(FRAMES[1]);
        }
        prop_assert!(
            new_toast(&app, &baseline_toasts).is_none(),
            "no-op rename raised an error"
        );
        prop_assert!(
            app.rt
                .state
                .jobs
                .iter()
                .all(|job| baseline_jobs.contains(&job.id)),
            "no-op rename started a job"
        );
        prop_assert_eq!(snapshot(&work()), before_disk, "no-op rename changed files");
        return;
    }
    let deadline = Instant::now() + crate::patience::PATIENCE;
    let mut done_job = None;
    let mut error_title = None;
    loop {
        app.tick(FRAMES[1]);
        let job = app
            .rt
            .state
            .jobs
            .iter()
            .rev()
            .find(|job| !baseline_jobs.contains(&job.id));
        if let Some(job) = job
            && !job.running
            && job.report.is_some()
        {
            done_job = Some(job.id);
            break;
        }
        if job.is_none()
            && let Some(title) = new_toast(&app, &baseline_toasts)
        {
            error_title = Some(title);
            break;
        }
        if job.is_none() && app.quiet() {
            break;
        }
        assert!(Instant::now() < deadline, "the job never finished");
        std::thread::sleep(crate::patience::REST);
    }
    let after_disk = snapshot(&work());
    if let Some(id) = done_job {
        let job = app.rt.state.jobs.iter().find(|job| job.id == id).unwrap();
        let report = job.report.as_ref().unwrap();
        let succeeded = report.failed.is_empty() && !report.cancelled;
        if succeeded {
            let pairs = expected.as_ref().unwrap_or_else(|()| {
                prop_assert!(
                    false,
                    "invalid rename was reported as done: {find:?} -> {replace:?}"
                );
                unreachable!()
            });
            prop_assert!(
                !collision,
                "colliding rename was reported as done: {find:?} -> {replace:?}"
            );
            let wanted = expected_disk(&before_disk, pairs);
            prop_assert_eq!(
                &after_disk,
                &wanted,
                "rename reported done but disk differs: {find:?} -> {replace:?}"
            );
            for (_, to) in pairs {
                prop_assert!(to.exists(), "renamed target missing: {}", to.display());
            }
        } else {
            prop_assert_eq!(
                &after_disk,
                &before_disk,
                "failed rename left files changed: {find:?} -> {replace:?}"
            );
            let surfaced = job.diagnostic.is_some() || new_toast(&app, &baseline_toasts).is_some();
            prop_assert!(
                surfaced,
                "failed rename did not say why: {find:?} -> {replace:?}"
            );
            if expected.is_ok() && !collision {
                prop_assert!(
                    false,
                    "valid rename failed: {find:?} -> {replace:?}: {:?}",
                    report.failed
                );
            }
        }
    } else {
        let title = error_title.unwrap_or_default();
        prop_assert!(
            !title.is_empty(),
            "rename neither finished nor reported an error: {find:?} -> {replace:?}"
        );
        prop_assert_eq!(
            &after_disk,
            &before_disk,
            "refused rename changed files: {find:?} -> {replace:?}"
        );
        prop_assert!(
            expected.is_err(),
            "valid rename was refused: {find:?} -> {replace:?} ({title})"
        );
    }
    prop_assert!(
        after_disk.0.keys().all(|path| !path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".tally-"))),
        "rename left a temporary file behind"
    );
}

#[test]
fn batch_rename_finishes_what_it_reports() {
    sealed(
        "fuzz::asking::batch_rename_finishes_what_it_reports",
        || {
            property(
                (
                    gens::bool(),
                    gens::bool(),
                    gens::bool(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                ),
                |cx, (dark, regex, keep_ext, find_at, replace_at)| {
                    batch_rename_sequence(cx, dark, regex, keep_ext, find_at, replace_at)
                },
            )
            .id("asking-batch-rename-disk")
            .runs(8)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[derive(Clone, Debug, Arbitrary)]
enum ChooserAct {
    #[arbitrary(weight = 8)]
    Click(u16),
    #[arbitrary(weight = 3)]
    Double(u16),
    #[arbitrary(weight = 8)]
    Press(u8),
    #[arbitrary(weight = 4)]
    Type(u8),
    #[arbitrary(weight = 2)]
    Paste(u8),
    #[arbitrary(weight = 2)]
    Compose(u8),
    #[arbitrary(weight = 2)]
    Wheel(u16, i8, i8),
    #[arbitrary(weight = 1)]
    Settle,
}

fn apply_chooser(app: &mut App, act: &ChooserAct, at: usize) {
    match *act {
        ChooserAct::Click(spot) => app.act(&Act::Click(spot)),
        ChooserAct::Double(spot) => app.act(&Act::Double(spot)),
        ChooserAct::Press(key) => app.act(&Act::Press(key, 0)),
        ChooserAct::Type(text) => app.act(&Act::Type(text)),
        ChooserAct::Paste(text) => app.act(&Act::Paste(text)),
        ChooserAct::Compose(text) => app.act(&Act::Compose(text)),
        ChooserAct::Wheel(spot, dx, dy) => app.act(&Act::Wheel(spot, dx, dy)),
        ChooserAct::Settle => app.settle(),
    }
    app.tick(*super::pick(&FRAMES, at));
    app.tick(FRAMES[1]);
}

fn chooser_request(kind: u8, name: u8, folder: u8, filter: u8, choice: u8) -> PortalRequest {
    let work_uri = location::file_uri(&work());
    let home_uri = location::file_uri(&home());
    let sub_uri = location::file_uri(&work().join("sub"));
    let folders = [
        Some(work_uri),
        Some(sub_uri),
        Some(home_uri),
        None,
        Some("file:///gone".into()),
        Some("trash:///".into()),
    ];
    let save = kind & 1 != 0;
    let multiple = kind & 2 != 0;
    let directory = kind & 4 != 0;
    let files = if save && (kind & 8 != 0 || directory) {
        vec!["a.txt".to_owned(), format!("{}.txt", text_at(name).trim())]
    } else {
        Vec::new()
    };
    let filters = match filter % 4 {
        0 => Vec::new(),
        1 => vec![("Text".to_owned(), vec![(0, "*.txt".to_owned())])],
        2 => vec![
            ("Docs".to_owned(), vec![(0, "*.md".to_owned())]),
            ("Text".to_owned(), vec![(0, "*.txt".to_owned())]),
        ],
        _ => vec![("Odd".to_owned(), vec![(0, "[".to_owned())])],
    };
    let current_filter = if filter % 5 == 4 {
        Some(("Extra".to_owned(), vec![(0, "*.rs".to_owned())]))
    } else {
        None
    };
    let choices = match choice % 3 {
        0 => Vec::new(),
        1 => vec![(
            "enc".to_owned(),
            "Encoding".to_owned(),
            vec![
                ("utf8".to_owned(), "UTF-8".to_owned()),
                ("latin".to_owned(), "Latin".to_owned()),
            ],
            "latin".to_owned(),
        )],
        _ => vec![(
            "ask".to_owned(),
            "Ask".to_owned(),
            Vec::new(),
            "weird".to_owned(),
        )],
    };
    let label = text_at(name);
    PortalRequest {
        id: 9000 + u64::from(kind) * 256 + u64::from(filter) * 16 + u64::from(choice),
        save,
        multiple,
        directory,
        title: label.clone(),
        current_folder: folders[usize::from(folder) % folders.len()].clone(),
        current_name: save.then(|| label.clone()),
        filters,
        current_filter,
        choices,
        show_hidden: None,
        accept_label: (kind & 16 != 0).then(|| format!("_{}", text_at(name.wrapping_add(3)))),
        parent_window: None,
        modal: true,
        files,
    }
}

fn drain_response(
    rx: &crossbeam_channel::Receiver<PortalResponse>,
    answered: &mut Vec<PortalResponse>,
) {
    while let Ok(response) = rx.try_recv() {
        answered.push(response);
    }
}

fn validate_chooser_response(response: &PortalResponse, request: &PortalRequest) {
    if response.cancelled {
        prop_assert!(response.uris.is_empty(), "cancelled chooser returned uris");
        return;
    }
    prop_assert!(
        !response.uris.is_empty(),
        "accepted chooser returned no uris"
    );
    if !request.multiple && request.files.is_empty() {
        prop_assert!(
            response.uris.len() <= 1,
            "single chooser returned {} uris",
            response.uris.len()
        );
    }
    if !request.files.is_empty() {
        prop_assert_eq!(
            response.uris.len(),
            request.files.len(),
            "save-files returned wrong count"
        );
    }
    let mut names = BTreeSet::new();
    for uri in &response.uris {
        let path = location::uri_to_path(uri);
        prop_assert!(path.is_some(), "chooser returned non-file uri {uri:?}");
        let path = path.unwrap();
        if !request.save {
            prop_assert!(
                path.exists(),
                "chooser returned missing path {}",
                path.display()
            );
        }
        if request.save {
            prop_assert!(
                !path.is_dir(),
                "save chooser returned folder {}",
                path.display()
            );
            prop_assert!(
                path.parent().is_some_and(Path::is_dir),
                "save chooser returned path without folder: {}",
                path.display()
            );
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            prop_assert!(
                !name.is_empty() && name != "." && name != ".." && !name.contains('/'),
                "save chooser returned bad name {name:?}"
            );
        } else if request.directory {
            prop_assert!(
                path.is_dir(),
                "directory chooser returned file {}",
                path.display()
            );
        } else {
            prop_assert!(
                path.is_file(),
                "open chooser returned non-file {}",
                path.display()
            );
        }
        if !request.files.is_empty() && request.save {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            names.insert(name);
        }
    }
    if !request.files.is_empty() && request.save {
        let wanted: BTreeSet<String> = request.files.iter().cloned().collect();
        prop_assert_eq!(names, wanted, "save-files returned different names");
    }
    prop_assert_eq!(
        response.choices.len(),
        request.choices.len(),
        "chooser returned wrong choice count"
    );
    for (got, want) in response.choices.iter().zip(&request.choices) {
        prop_assert_eq!(&got.0, &want.0, "chooser returned wrong choice id");
        let valid = if want.2.is_empty() {
            got.1 == "true" || got.1 == "false"
        } else {
            want.2.iter().any(|(id, _)| id == &got.1)
        };
        prop_assert!(valid, "chooser returned unknown choice value {:?}", got.1);
    }
    match &response.current_filter {
        Some(filter) => prop_assert!(
            request.filters.contains(filter) || request.current_filter.as_ref() == Some(filter),
            "chooser returned unknown filter {:?}",
            filter.0
        ),
        None => prop_assert!(
            request.filters.is_empty() && request.current_filter.is_none(),
            "chooser dropped its filter"
        ),
    }
    if !request.save && !request.directory && !response.cancelled {
        let active = response
            .current_filter
            .as_ref()
            .or(request.current_filter.as_ref())
            .or_else(|| request.filters.first());
        if let Some((_, patterns)) = active {
            let mut globs = Vec::new();
            let mut all_globs = true;
            for (kind, pattern) in patterns {
                if *kind != 0 {
                    all_globs = false;
                    break;
                }
                match globset::GlobBuilder::new(pattern)
                    .backslash_escape(true)
                    .build()
                {
                    Ok(glob) => globs.push(glob.compile_matcher()),
                    Err(_) => {
                        all_globs = false;
                        break;
                    }
                }
            }
            if all_globs && !globs.is_empty() {
                for uri in &response.uris {
                    let path = location::uri_to_path(uri).unwrap();
                    let name = path.file_name().unwrap().to_string_lossy();
                    prop_assert!(
                        globs.iter().any(|glob| glob.is_match(name.as_ref())),
                        "chooser returned {:?}, which fails the active filter {:?}",
                        name,
                        patterns
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn chooser_sequence(
    cx: &mut PropCx<'_>,
    dark: bool,
    kind: u8,
    name: u8,
    folder: u8,
    filter: u8,
    choice: u8,
    stops: Vec<ChooserAct>,
) {
    fixture();
    reset_config();
    let request = chooser_request(kind, name, folder, filter, choice);
    let original = request.clone();
    let (reply, rx) = crossbeam_channel::unbounded();
    let ui = Ui::new_chooser(request, reply);
    let mut app = build_app(dark, ui);
    wait_for(&mut app, "chooser listing", |app| {
        !app.rt.state.pane().loading
    });
    cx.collect(if original.save {
        "save"
    } else if original.directory {
        "folder"
    } else if original.multiple {
        "multiple"
    } else {
        "open"
    });
    let mut answered: Vec<PortalResponse> = Vec::new();
    for (at, act) in stops.iter().enumerate() {
        apply_chooser(&mut app, act, at);
        app.check("chooser act");
        drain_response(&rx, &mut answered);
        prop_assert!(
            answered.len() <= 1,
            "chooser answered more than once: {}",
            answered.len()
        );
        if !answered.is_empty() {
            break;
        }
        if app.rt.state.chooser.is_some() {
            continue;
        }
        prop_assert!(false, "chooser closed without answering its caller");
    }
    if answered.is_empty() {
        for _ in 0..ESC_LIMIT {
            press(&mut app, Key::Escape, Mods::default());
            app.tick(FRAMES[1]);
            drain_response(&rx, &mut answered);
            if !answered.is_empty() || app.rt.state.chooser.is_none() {
                break;
            }
        }
    }
    prop_assert_eq!(
        answered.len(),
        1,
        "chooser did not answer once (open: {}, save: {}, files: {}, dialog: {}, inline: {}, location: {}, palette: {}, settings: {}, context: {}, search: {}, select: {:?}, focus: {:?})",
        app.rt.state.chooser.is_some(),
        original.save,
        original.files.len(),
        app.rt.state.dialog.is_some(),
        app.rt.state.inline_edit.is_some(),
        app.rt.state.location_edit.is_some(),
        app.rt.state.palette.is_some(),
        app.rt.state.settings.is_some(),
        app.rt.state.context_menu.is_some(),
        app.rt.state.search_open,
        app.rt.state.chooser.as_ref().map(|c| c.open_select),
        focused_path(&app)
    );
    prop_assert!(
        app.rt.state.chooser.is_none(),
        "chooser stayed open after answering"
    );
    for _ in 0..3 {
        app.tick(FRAMES[1]);
        drain_response(&rx, &mut answered);
    }
    prop_assert_eq!(answered.len(), 1, "chooser answered again after closing");
    validate_chooser_response(&answered[0], &original);
}

#[test]
fn chooser_answers_its_caller_exactly_once() {
    sealed(
        "fuzz::asking::chooser_answers_its_caller_exactly_once",
        || {
            property(
                (
                    gens::bool(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                    gens::vec(ChooserAct::arbitrary(), 0..=12),
                ),
                |cx, (dark, kind, name, folder, filter, choice, stops)| {
                    chooser_sequence(cx, dark, kind, name, folder, filter, choice, stops)
                },
            )
            .id("asking-chooser-answers-once")
            .runs(6)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

const KEY_COMMANDS: [&str; 6] = ["back", "forward", "up", "home", "refresh", "goto"];

fn effective_keycaps(config: &Config, command: &crate::actions::Command) -> String {
    crate::settings::command_keycaps(config, command).join(" ")
}

fn duplicate_shortcuts(config: &Config) -> Option<String> {
    let mut seen = BTreeMap::new();
    for command in crate::actions::COMMANDS {
        let keys = effective_keycaps(config, command);
        if keys.is_empty() {
            continue;
        }
        if let Some(other) = seen.insert(keys.clone(), command.label) {
            return Some(format!("{keys}: {other} and {}", command.label));
        }
    }
    None
}

fn config_roundtrips() -> bool {
    let dir = home().join(".config-roundtrip");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let first = dir.join("first.toml");
    let second = dir.join("second.toml");
    let config = Services::global().config();
    config.save_to(&first).unwrap();
    let loaded = Config::load_from(&first);
    if loaded.error.is_some() {
        return false;
    }
    loaded.config.save_to(&second).unwrap();
    let a = fs::read_to_string(&first).unwrap_or_default();
    let b = fs::read_to_string(&second).unwrap_or_default();
    let _ = fs::remove_dir_all(&dir);
    a == b
}

fn open_shortcuts(app: &mut App) {
    press(app, Key::Function(1), Mods::default());
    wait_for(app, "settings", |app| app.rt.state.settings.is_some());
}

fn physical_key(key: &Key) -> rune::PhysicalKeyCode {
    use rune::PhysicalKeyCode as P;
    match key {
        Key::Enter => P::Enter,
        Key::Backspace => P::Backspace,
        Key::Delete => P::Delete,
        Key::Left => P::ArrowLeft,
        Key::Right => P::ArrowRight,
        Key::Up => P::ArrowUp,
        Key::Down => P::ArrowDown,
        Key::Home => P::Home,
        Key::End => P::End,
        Key::PageUp => P::PageUp,
        Key::PageDown => P::PageDown,
        Key::Insert => P::Insert,
        Key::Escape => P::Escape,
        Key::Tab => P::Tab,
        Key::ContextMenu => P::ContextMenu,
        Key::Function(1) => P::F1,
        Key::Function(2) => P::F2,
        Key::Function(3) => P::F3,
        Key::Function(4) => P::F4,
        Key::Function(5) => P::F5,
        Key::Function(6) => P::F6,
        Key::Function(7) => P::F7,
        Key::Function(8) => P::F8,
        Key::Function(9) => P::F9,
        Key::Function(10) => P::F10,
        Key::Function(11) => P::F11,
        Key::Function(_) => P::F12,
        Key::Text(text) if text == " " => P::Space,
        Key::Text(text) => text
            .chars()
            .next()
            .and_then(char_physical)
            .unwrap_or(P::KeyA),
        Key::Command(c) => char_physical(*c).unwrap_or(P::KeyA),
        _ => P::KeyA,
    }
}

fn char_physical(c: char) -> Option<rune::PhysicalKeyCode> {
    use rune::PhysicalKeyCode as P;
    Some(match c.to_ascii_lowercase() {
        'a' => P::KeyA,
        'b' => P::KeyB,
        'c' => P::KeyC,
        'd' => P::KeyD,
        'e' => P::KeyE,
        'f' => P::KeyF,
        'g' => P::KeyG,
        'h' => P::KeyH,
        'i' => P::KeyI,
        'j' => P::KeyJ,
        'k' => P::KeyK,
        'l' => P::KeyL,
        'm' => P::KeyM,
        'n' => P::KeyN,
        'o' => P::KeyO,
        'p' => P::KeyP,
        'q' => P::KeyQ,
        'r' => P::KeyR,
        's' => P::KeyS,
        't' => P::KeyT,
        'u' => P::KeyU,
        'v' => P::KeyV,
        'w' => P::KeyW,
        'x' => P::KeyX,
        'y' => P::KeyY,
        'z' => P::KeyZ,
        '0' => P::Digit0,
        '1' => P::Digit1,
        '2' => P::Digit2,
        '3' => P::Digit3,
        '4' => P::Digit4,
        '5' => P::Digit5,
        '6' => P::Digit6,
        '7' => P::Digit7,
        '8' => P::Digit8,
        '9' => P::Digit9,
        ',' => P::Comma,
        '.' => P::Period,
        '=' | '+' => P::Equal,
        '-' => P::Minus,
        '/' => P::Slash,
        ';' => P::Semicolon,
        '~' => P::Backquote,
        _ => return None,
    })
}

fn physical_press(app: &mut App, key: Key, mods: Mods) {
    let physical = physical_key(&key);
    let logical = KeyEvent { key, mods };
    app.rt.physical_key_input(
        rune::PhysicalInput::Key {
            key: physical,
            mods,
            pressed: true,
            repeat: false,
            text: None,
            consumed_mods: Default::default(),
        },
        logical.clone(),
        None,
    );
    app.rt.physical_key_input(
        rune::PhysicalInput::Key {
            key: physical,
            mods,
            pressed: false,
            repeat: false,
            text: None,
            consumed_mods: Default::default(),
        },
        logical,
        None,
    );
    app.tick(FRAMES[1]);
}

fn click_recorder(app: &mut App, command: &str) -> bool {
    if click_key(app, &format!("shortcut-{command}")) {
        return true;
    }
    let label = crate::actions::COMMANDS
        .iter()
        .find(|item| item.id == command)
        .map(|item| item.label)
        .unwrap_or(command);
    focus_label(app, label)
}

fn start_recorder(app: &mut App, command: &str) -> bool {
    if !click_recorder(app, command) {
        return false;
    }
    let recording = |app: &App| {
        app.rt.state.settings.as_ref().is_some_and(|state| {
            state
                .recorders
                .get(command)
                .is_some_and(|recorder| recorder.is_recording())
        })
    };
    if !recording(app) {
        press(app, Key::Enter, Mods::default());
    }
    recording(app)
}

#[derive(Clone, Debug, Arbitrary)]
enum KeyStep {
    #[arbitrary(weight = 3)]
    Pick(u8),
    #[arbitrary(weight = 5)]
    Chord(u8, u8),
    #[arbitrary(weight = 1)]
    Escape,
    #[arbitrary(weight = 1)]
    Backspace,
    #[arbitrary(weight = 1)]
    RestoreTwice,
}

fn apply_key_step(app: &mut App, step: &KeyStep) {
    match step {
        KeyStep::Pick(at) => {
            let command = KEY_COMMANDS[usize::from(*at) % KEY_COMMANDS.len()];
            start_recorder(app, command);
        }
        KeyStep::Chord(key, held) => {
            let all = super::keys();
            let key = super::pick(&all, usize::from(*key)).clone();
            let mods = super::mods(*held);
            physical_press(app, key, mods);
        }
        KeyStep::Escape => physical_press(app, Key::Escape, Mods::default()),
        KeyStep::Backspace => physical_press(app, Key::Backspace, Mods::default()),
        KeyStep::RestoreTwice => {
            click_matching(app, "button", "Restore defaults");
            click_matching(app, "button", "Restore all settings");
        }
    }
    app.tick(FRAMES[1]);
}

fn settings_keybind_sequence(cx: &mut PropCx<'_>, dark: bool, steps: Vec<KeyStep>) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    open_shortcuts(&mut app);
    let before_disk = snapshot(&work());
    for (at, step) in steps.iter().enumerate() {
        cx.collect(match step {
            KeyStep::Pick(_) => "pick",
            KeyStep::Chord(_, _) => "chord",
            KeyStep::Escape => "escape",
            KeyStep::Backspace => "backspace",
            KeyStep::RestoreTwice => "restore",
        });
        apply_key_step(&mut app, step);
        app.check("settings key step");
        let config = Services::global().config();
        prop_assert!(
            duplicate_shortcuts(&config).is_none(),
            "step {at} left duplicate shortcuts: {:?}",
            duplicate_shortcuts(&config)
        );
        prop_assert!(
            config_roundtrips(),
            "step {at} produced settings that do not survive save and load"
        );
        if app.rt.state.settings.is_none() {
            break;
        }
    }
    if app.rt.state.settings.is_some() {
        for _ in 0..ESC_LIMIT {
            press(&mut app, Key::Escape, Mods::default());
            app.tick(FRAMES[1]);
            if app.rt.state.settings.is_none() {
                break;
            }
        }
    }
    prop_assert!(app.rt.state.settings.is_none(), "settings did not close");
    prop_assert_eq!(snapshot(&work()), before_disk, "settings changed files");
    prop_assert!(
        config_roundtrips(),
        "final settings do not survive save and load"
    );
}

#[test]
fn settings_keybinds_stay_unique_and_roundtrip() {
    sealed(
        "fuzz::asking::settings_keybinds_stay_unique_and_roundtrip",
        || {
            property(
                (gens::bool(), gens::vec(KeyStep::arbitrary(), 1..=8)),
                |cx, (dark, steps)| settings_keybind_sequence(cx, dark, steps),
            )
            .id("asking-settings-keybinds")
            .runs(5)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn settings_restore_defaults_shows_defaults_and_escape_cancels_recording() {
    sealed(
        "fuzz::asking::settings_restore_defaults_shows_defaults_and_escape_cancels_recording",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            open_shortcuts(&mut app);
            assert!(
                start_recorder(&mut app, "back"),
                "shortcut recorder did not start"
            );
            physical_press(&mut app, Key::Escape, Mods::default());
            assert!(
                app.rt.state.settings.is_some(),
                "Escape closed all of Settings"
            );
            assert!(
                !app.rt
                    .state
                    .settings
                    .as_ref()
                    .unwrap()
                    .recorders
                    .get("back")
                    .unwrap()
                    .is_recording(),
                "Escape did not cancel shortcut recording"
            );
            assert!(
                start_recorder(&mut app, "back"),
                "shortcut recorder did not start again"
            );
            physical_press(&mut app, Key::Function(11), Mods::default());
            wait_for(&mut app, "custom shortcut", |_app| {
                Services::global().config().keybinds.contains_key("back")
            });
            assert!(click_matching(&mut app, "button", "Restore defaults"));
            assert!(click_matching(&mut app, "button", "Restore all settings"));
            wait_for(&mut app, "defaults", |_app| {
                !Services::global().config().keybinds.contains_key("back")
            });
            let default_command = crate::actions::COMMANDS
                .iter()
                .find(|command| command.id == "back")
                .unwrap();
            let expected = crate::settings::command_keycaps(&Config::default(), default_command);
            let shown = app
                .rt
                .state
                .settings
                .as_ref()
                .unwrap()
                .recorders
                .get("back")
                .unwrap()
                .keycaps();
            assert_eq!(
                shown, expected,
                "restored shortcut row still shows old keys"
            );
        },
    );
}

#[test]
fn main_menu_items_close_the_menu_and_search_focuses_search() {
    sealed(
        "fuzz::asking::main_menu_items_close_the_menu_and_search_focuses_search",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            assert!(click_matching(&mut app, "button", "Main menu"));
            wait_for(&mut app, "main menu", |app| app.rt.state.menus.main_open);
            assert!(
                click_matching(&mut app, "menuitem", "Search Files"),
                "could not pick Search Files"
            );
            assert!(app.rt.state.search_open, "Search Files did not open search");
            assert_eq!(app.rt.state.focus, FocusArea::Search, "search focus area");
            assert!(
                !app.rt.state.menus.main_open,
                "main menu stayed open after Search Files"
            );
            press(&mut app, Key::Escape, Mods::default());
            assert!(!app.rt.state.search_open, "Escape did not clear search");
            assert!(click_matching(&mut app, "button", "Main menu"));
            wait_for(&mut app, "main menu again", |app| {
                app.rt.state.menus.main_open
            });
            assert!(
                click_matching(&mut app, "menuitem", "Quit Tally"),
                "could not pick Quit Tally"
            );
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(
                !app.rt.state.menus.main_open,
                "main menu stayed open after Quit Tally"
            );
        },
    );
}

fn conflict_choice_for(label: &str) -> tally_core::operations::ConflictChoice {
    use tally_core::operations::ConflictChoice;
    match label {
        "Replace" => ConflictChoice::Replace,
        "Merge" => ConflictChoice::Merge,
        "Keep Both" => ConflictChoice::KeepBoth,
        _ => ConflictChoice::Skip,
    }
}

fn confirm_queued_conflicts(dir_first: bool, apply: bool, pick: u8, other_job: u64) {
    use tally_core::operations::ConflictChoice;
    fixture();
    reset_config();
    let mut app = window_app(true);
    let file = Conflict {
        source: work().join("a.txt"),
        destination: work().join("b.txt"),
        is_dir: false,
        top_level: true,
    };
    let folder = Conflict {
        source: work().join("folder"),
        destination: work().join("sub"),
        is_dir: true,
        top_level: true,
    };
    let first = if dir_first {
        folder.clone()
    } else {
        file.clone()
    };
    let second = if dir_first {
        file.clone()
    } else {
        folder.clone()
    };
    let (first_tx, first_rx) = crossbeam_channel::bounded(1);
    let (second_tx, second_rx) = crossbeam_channel::bounded(1);
    let shown = first.clone();
    app.rt.update(move |s, _| {
        s.conflicts.push((1, first.clone(), first_tx, false));
        s.conflicts
            .push((other_job, second.clone(), second_tx, false));
        s.dialog = Some(Dialog::Conflict {
            conflict: shown,
            apply_to_all: apply,
        });
    });
    app.tick(FRAMES[1]);
    let label = match pick % 3 {
        0 => "Skip",
        1 => "Keep Both",
        _ if dir_first => "Merge",
        _ => "Replace",
    };
    assert!(
        click_matching(&mut app, "button", label),
        "could not press {label}"
    );
    for _ in 0..4 {
        app.tick(FRAMES[1]);
    }
    let choice = conflict_choice_for(label);
    let answer = |rx: &crossbeam_channel::Receiver<ConflictChoice>| match rx.try_recv() {
        Ok(value) => Some(value),
        Err(crossbeam_channel::TryRecvError::Empty)
        | Err(crossbeam_channel::TryRecvError::Disconnected) => None,
    };
    let first_answer = answer(&first_rx);
    let second_answer = answer(&second_rx);
    assert_eq!(
        first_answer,
        Some(choice),
        "first conflict answer for {label}"
    );
    let all_compatible = matches!(choice, ConflictChoice::Skip | ConflictChoice::KeepBoth);
    if apply && all_compatible && other_job == 1 {
        assert_eq!(
            second_answer,
            Some(choice),
            "apply-to-all should answer all"
        );
        assert!(
            app.rt.state.conflicts.is_empty(),
            "all conflicts should clear"
        );
        assert!(
            app.rt.state.dialog.is_none(),
            "conflict dialog should close"
        );
        return;
    }
    assert_eq!(
        second_answer, None,
        "second conflict answered without apply or with wrong kind ({label})"
    );
    assert_eq!(
        app.rt.state.conflicts.len(),
        1,
        "second conflict should stay queued"
    );
    wait_for(&mut app, "second conflict dialog", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::Conflict { .. }))
    });
    assert!(
        click_matching(&mut app, "button", "Skip"),
        "could not answer second conflict"
    );
    for _ in 0..4 {
        app.tick(FRAMES[1]);
    }
    assert_eq!(
        answer(&second_rx),
        Some(ConflictChoice::Skip),
        "second conflict answer"
    );
    assert!(
        app.rt.state.conflicts.is_empty(),
        "conflicts should clear after skip"
    );
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Questioning {
    Ask { job: u8, folder: bool },
    Cancel { job: u8 },
    Skip,
    Settle,
}

fn questions_sequence(steps: Vec<Questioning>) {
    use tally_core::operations::ConflictChoice;
    const JOBS: u64 = 3;
    fixture();
    reset_config();
    let mut app = window_app(true);
    let mut waiting: Vec<(u64, PathBuf, crossbeam_channel::Receiver<ConflictChoice>)> = Vec::new();
    for (at, step) in steps.into_iter().enumerate() {
        match step {
            Questioning::Ask { job, folder } => {
                let job = u64::from(job) % JOBS;
                let destination = work().join(format!("asked-{at}"));
                let (reply, answer) = crossbeam_channel::bounded(1);
                let conflict = Conflict {
                    source: work().join("a.txt"),
                    destination: destination.clone(),
                    is_dir: folder,
                    top_level: true,
                };
                app.rt.update(move |s, _| {
                    s.conflicts.push((job, conflict, reply, false));
                    s.surface_conflict();
                });
                waiting.push((job, destination, answer));
            }
            Questioning::Cancel { job } => {
                let job = u64::from(job) % JOBS;
                app.rt
                    .update(move |s, _| crate::actions::cancel_job(s, job));
                waiting.retain(|(id, ..)| *id != job);
            }
            Questioning::Skip => {
                let shown = match &app.rt.state.dialog {
                    Some(Dialog::Conflict { conflict, .. }) => Some(conflict.destination.clone()),
                    _ => None,
                };
                if let Some(shown) = shown {
                    app.rt
                        .update(|s, _| crate::actions::resolve_conflict(s, ConflictChoice::Skip));
                    let at = waiting.iter().position(|(_, path, _)| *path == shown);
                    prop_assert!(at.is_some(), "asked about a job that ended: {shown:?}");
                    let (_, _, answer) = waiting.remove(at.unwrap());
                    prop_assert_eq!(answer.try_recv().ok(), Some(ConflictChoice::Skip));
                }
            }
            Questioning::Settle => {
                app.tick(FRAMES[1]);
                app.tick(FRAMES[1]);
                prop_assert_eq!(
                    matches!(app.rt.state.dialog, Some(Dialog::Conflict { .. })),
                    !waiting.is_empty(),
                    "a waiting question must be on screen"
                );
            }
        }
        for (_, path, answer) in &waiting {
            prop_assert!(answer.try_recv().is_err(), "{path:?} answered unasked");
        }
    }
}

#[test]
fn an_answer_reaches_only_the_question_on_screen() {
    sealed(
        "fuzz::asking::an_answer_reaches_only_the_question_on_screen",
        || {
            property(gens::vec(Questioning::arbitrary(), 1..=20), |_, steps| {
                questions_sequence(steps)
            })
            .id("asking-questions")
            .runs(100)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn conflict_dialog_answers_only_the_conflicts_it_means_to() {
    sealed(
        "fuzz::asking::conflict_dialog_answers_only_the_conflicts_it_means_to",
        || {
            for dir_first in [false, true] {
                for apply in [false, true] {
                    for pick in 0..3 {
                        for other_job in [1, 2] {
                            confirm_queued_conflicts(dir_first, apply, pick, other_job);
                        }
                    }
                }
            }
        },
    );
}

#[test]
fn very_long_text_is_handled_in_every_field() {
    sealed(
        "fuzz::asking::very_long_text_is_handled_in_every_field",
        || {
            let long = "a".repeat(10_000);
            let surfaces = [
                Surface::Location,
                Surface::Search,
                Surface::Rename,
                Surface::NewFolder,
                Surface::BatchRename,
                Surface::Compress,
                Surface::Extract,
            ];
            for (at, surface) in surfaces.into_iter().enumerate() {
                fixture();
                reset_config();
                let mut app = window_app(at % 2 == 0);
                let before_disk = snapshot(&work());
                let before_config = config_text();
                let pane = pane_focus_key(app.rt.state.pane().id);
                open_surface(&mut app, surface);
                wait_for(&mut app, "surface", |app| surface_opened(app, surface));
                app.rt.paste(&long);
                app.tick(FRAMES[1]);
                app.rt.key(KeyEvent {
                    key: Key::Text("👩‍👩‍👧".into()),
                    mods: Mods::default(),
                });
                app.rt.key(KeyEvent {
                    key: Key::Text("\u{202e}".into()),
                    mods: Mods::default(),
                });
                app.tick(FRAMES[1]);
                app.check("long text");
                let presses = close_with_escape(&mut app);
                assert!(
                    all_closed(&app),
                    "still open after {presses} escapes for {surface:?}"
                );
                if matches!(surface, Surface::Search) {
                    wait_for(&mut app, "search restore", |app| {
                        !app.rt.state.pane().loading
                    });
                } else {
                    app.tick(FRAMES[1]);
                }
                assert_eq!(
                    snapshot(&work()),
                    before_disk,
                    "long text changed files for {surface:?}"
                );
                assert_eq!(
                    config_text(),
                    before_config,
                    "long text changed settings for {surface:?}"
                );
                assert_eq!(
                    focused_key(&app),
                    Some(pane),
                    "focus did not return after long text on {surface:?}"
                );
            }
        },
    );
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum InlineKind {
    Rename,
    NewFolder,
    NewFile,
}

const INLINE_NAMES: [&str; 12] = [
    "renamed.txt",
    "b.txt",
    "folder",
    "sub",
    "a/b",
    "..",
    ".",
    "",
    " leading and trailing ",
    "café 👩‍👩‍👧.txt",
    "line\nbreak.txt",
    "UPPER.TXT",
];

fn inline_name(at: u8) -> String {
    if usize::from(at) >= INLINE_NAMES.len() {
        return "x".repeat(300);
    }
    INLINE_NAMES[usize::from(at)].to_owned()
}

fn inline_kind_surface(kind: InlineKind) -> Surface {
    match kind {
        InlineKind::Rename => Surface::Rename,
        InlineKind::NewFolder => Surface::NewFolder,
        InlineKind::NewFile => Surface::NewFile,
    }
}

fn inline_confirm_sequence(cx: &mut PropCx<'_>, dark: bool, kind: InlineKind, name_at: u8) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    let pane = pane_focus_key(app.rt.state.pane().id);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let surface = inline_kind_surface(kind);
    open_surface(&mut app, surface);
    wait_for(&mut app, "inline editor", |app| {
        surface_opened(app, surface)
    });
    let name = inline_name(name_at);
    let typed = name.clone();
    app.rt.update(move |s, _| {
        if let Some(inline) = s.inline_edit.as_mut() {
            inline.edit.replace_text(typed);
        }
    });
    app.tick(FRAMES[1]);
    let baseline_jobs: BTreeSet<u64> = app.rt.state.jobs.iter().map(|job| job.id).collect();
    let baseline_toasts: BTreeSet<u64> = app
        .rt
        .state
        .toasts
        .entries()
        .iter()
        .map(|entry| entry.id)
        .collect();
    let trimmed = name.trim();
    let target_rel = PathBuf::from(trimmed);
    let target_exists = before_disk.0.contains_key(&target_rel);
    let valid = !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains('/')
        && !trimmed.contains('\0')
        && trimmed.len() <= 255;
    press(&mut app, Key::Enter, Mods::default());
    let refused = !trimmed.is_empty() && !valid
        || target_exists && !(matches!(kind, InlineKind::Rename) && trimmed == "a.txt");
    if refused {
        app.tick(FRAMES[1]);
        let kept = app.rt.state.inline_edit.as_ref();
        assert_eq!(kept.map(|inline| &*inline.edit.text), Some(&*name));
        press(&mut app, Key::Escape, Mods::default());
    }
    wait_for(&mut app, "inline editor to close", |app| {
        app.rt.state.inline_edit.is_none()
    });
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
    assert_eq!(
        focused_key(&app),
        Some(pane.clone()),
        "focus did not return to the pane after inline confirm {:?}",
        kind
    );
    let original = "a.txt";
    let noop = trimmed.is_empty() || (matches!(kind, InlineKind::Rename) && trimmed == original);
    let fails =
        valid && target_exists && !(matches!(kind, InlineKind::Rename) && trimmed == original);
    cx.collect(match kind {
        InlineKind::Rename => "rename",
        InlineKind::NewFolder => "folder",
        InlineKind::NewFile => "file",
    });
    if noop {
        for _ in 0..6 {
            app.tick(FRAMES[1]);
        }
        assert_eq!(
            snapshot(&work()),
            before_disk,
            "no-op inline change touched disk"
        );
        assert!(
            new_notice(&app, &baseline_toasts).is_none(),
            "no-op inline change raised an error"
        );
        assert!(
            app.rt
                .state
                .jobs
                .iter()
                .all(|job| baseline_jobs.contains(&job.id)),
            "no-op inline change started a job"
        );
        return;
    }
    let deadline = Instant::now() + crate::patience::PATIENCE;
    let mut done_job = None;
    let mut error_title = None;
    loop {
        app.tick(FRAMES[1]);
        let job = app
            .rt
            .state
            .jobs
            .iter()
            .rev()
            .find(|job| !baseline_jobs.contains(&job.id));
        if let Some(job) = job
            && !job.running
            && job.report.is_some()
        {
            done_job = Some(job.id);
            break;
        }
        if job.is_none()
            && let Some(title) = new_notice(&app, &baseline_toasts)
        {
            error_title = Some(title);
            break;
        }
        if job.is_none() && app.quiet() {
            break;
        }
        assert!(Instant::now() < deadline, "the job never finished");
        std::thread::sleep(crate::patience::REST);
    }
    let after_disk = snapshot(&work());
    if let Some(id) = done_job {
        let job = app.rt.state.jobs.iter().find(|job| job.id == id).unwrap();
        let report = job.report.as_ref().unwrap();
        let succeeded = report.failed.is_empty() && !report.cancelled;
        if succeeded {
            assert!(valid, "invalid inline name accepted: {name:?}");
            assert!(!fails, "colliding inline name accepted: {name:?}");
            let mut wanted = before_disk.0.clone();
            match kind {
                InlineKind::Rename => {
                    let entry = wanted.remove(Path::new(original)).unwrap();
                    wanted.insert(target_rel.clone(), entry);
                }
                InlineKind::NewFolder => {
                    wanted.insert(target_rel.clone(), DiskEntry::Dir);
                }
                InlineKind::NewFile => {
                    wanted.insert(target_rel.clone(), DiskEntry::File(Vec::new()));
                }
            }
            assert_eq!(
                after_disk,
                Disk(wanted),
                "inline change reported done but disk differs: {kind:?} {name:?}"
            );
        } else {
            assert_eq!(
                after_disk, before_disk,
                "failed inline change touched disk: {kind:?} {name:?}"
            );
            let surfaced = job.diagnostic.is_some() || new_notice(&app, &baseline_toasts).is_some();
            assert!(
                surfaced,
                "failed inline change did not say why: {kind:?} {name:?}"
            );
            assert!(fails, "valid inline change failed: {kind:?} {name:?}");
        }
    } else {
        let title = error_title.unwrap_or_default();
        assert!(
            !title.is_empty(),
            "invalid inline change failed silently: {kind:?} {name:?}"
        );
        assert_eq!(
            after_disk, before_disk,
            "refused inline change touched disk: {kind:?} {name:?}"
        );
        assert!(
            !valid || fails,
            "valid inline change was refused: {kind:?} {name:?} ({title})"
        );
    }
    assert_eq!(
        config_text(),
        before_config,
        "inline change changed settings"
    );
}

#[test]
fn inline_rename_and_create_finish_or_explain() {
    sealed(
        "fuzz::asking::inline_rename_and_create_finish_or_explain",
        || {
            property(
                (gens::bool(), InlineKind::arbitrary(), u8::arbitrary()),
                |cx, (dark, kind, name_at)| inline_confirm_sequence(cx, dark, kind, name_at),
            )
            .id("asking-inline-confirm")
            .runs(6)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

fn focused_path(app: &App) -> Option<String> {
    app.rt
        .elements()
        .into_iter()
        .find(|e| e.focused)
        .map(|e| e.path)
}

fn save_chooser_request(name: &str) -> PortalRequest {
    PortalRequest {
        id: 12_345,
        save: true,
        multiple: false,
        directory: false,
        title: "Save".into(),
        current_folder: Some(location::file_uri(&work())),
        current_name: Some(name.to_owned()),
        filters: Vec::new(),
        current_filter: None,
        choices: Vec::new(),
        show_hidden: None,
        accept_label: None,
        parent_window: None,
        modal: true,
        files: Vec::new(),
    }
}

fn new_save_chooser(name: &str) -> (App, crossbeam_channel::Receiver<PortalResponse>) {
    let request = save_chooser_request(name);
    let (reply, rx) = crossbeam_channel::unbounded();
    let ui = Ui::new_chooser(request, reply);
    let mut app = build_app(false, ui);
    wait_for(&mut app, "save chooser", |app| !app.rt.state.pane().loading);
    app.rt.update(move |s, tx| {
        if let Some(chooser) = s.chooser.as_mut() {
            chooser.name.replace_text(name);
            chooser.name_changed();
        }
        tx.focus(crate::view::CHOOSER_NAME_KEY, true);
    });
    app.tick(FRAMES[1]);
    app.tick(FRAMES[1]);
    (app, rx)
}

fn wait_save_state(
    app: &mut App,
    rx: &crossbeam_channel::Receiver<PortalResponse>,
) -> Option<PortalResponse> {
    let deadline = Instant::now() + crate::patience::PATIENCE;
    loop {
        app.tick(FRAMES[1]);
        if let Ok(response) = rx.try_recv() {
            return Some(response);
        }
        let ready = app.rt.state.dialog.is_some()
            || app
                .rt
                .state
                .chooser
                .as_ref()
                .is_some_and(|chooser| chooser.name_error.is_some());
        if ready {
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            if let Ok(response) = rx.try_recv() {
                return Some(response);
            }
            return None;
        }
        assert!(Instant::now() < deadline, "save chooser did not react");
        std::thread::sleep(crate::patience::REST);
    }
}

fn cancel_chooser_with_escape(
    app: &mut App,
    rx: &crossbeam_channel::Receiver<PortalResponse>,
) -> PortalResponse {
    for _ in 0..4 {
        press(app, Key::Escape, Mods::default());
        for _ in 0..3 {
            app.tick(FRAMES[1]);
        }
        if let Ok(response) = rx.try_recv() {
            return response;
        }
        assert!(
            app.rt.state.chooser.is_some(),
            "chooser closed without reply"
        );
    }
    panic!("Escape did not cancel the chooser");
}

fn expect_save_error(name: &str, error: crate::state::SaveNameError) {
    let (mut app, rx) = new_save_chooser(name);
    let before = snapshot(&work());
    press(&mut app, Key::Enter, Mods::default());
    assert!(
        wait_save_state(&mut app, &rx).is_none(),
        "{name:?} answered"
    );
    assert!(app.rt.state.dialog.is_none(), "{name:?} opened a dialog");
    let chooser = app.rt.state.chooser.as_ref().unwrap();
    assert_eq!(chooser.name_error, Some(error), "wrong error for {name:?}");
    assert_eq!(chooser.name.text, name, "name text changed for {name:?}");
    let response = cancel_chooser_with_escape(&mut app, &rx);
    assert!(response.cancelled, "cancel was not cancelled for {name:?}");
    assert!(response.uris.is_empty());
    assert!(
        app.rt.state.chooser.is_none(),
        "chooser stayed open for {name:?}"
    );
    for _ in 0..3 {
        app.tick(FRAMES[1]);
    }
    assert!(rx.try_recv().is_err(), "second reply for {name:?}");
    assert_eq!(
        snapshot(&work()),
        before,
        "save error changed disk for {name:?}"
    );
}

#[test]
fn save_chooser_validates_names_and_replace_consent() {
    sealed(
        "fuzz::asking::save_chooser_validates_names_and_replace_consent",
        || {
            fixture();
            reset_config();

            for (name, error) in [
                ("folder", crate::state::SaveNameError::Folder),
                ("a/b", crate::state::SaveNameError::Separator),
                ("", crate::state::SaveNameError::Empty),
                ("   ", crate::state::SaveNameError::Empty),
                (".", crate::state::SaveNameError::Reserved),
                ("..", crate::state::SaveNameError::Reserved),
                ("line\nbreak.txt", crate::state::SaveNameError::Control),
            ] {
                expect_save_error(name, error);
            }
            let long = "x".repeat(300);
            expect_save_error(&long, crate::state::SaveNameError::TooLong);

            let (mut app, rx) = new_save_chooser("fresh.txt");
            let before = snapshot(&work());
            press(&mut app, Key::Enter, Mods::default());
            let response = wait_save_state(&mut app, &rx).expect("new file reply");
            assert!(!response.cancelled);
            assert_eq!(
                location::uri_to_path(&response.uris[0]),
                Some(work().join("fresh.txt"))
            );
            assert!(app.rt.state.chooser.is_none());
            assert_eq!(snapshot(&work()), before, "accepting a save changed disk");

            let (mut app, rx) = new_save_chooser("  spaced.txt  ");
            press(&mut app, Key::Enter, Mods::default());
            let response = wait_save_state(&mut app, &rx).expect("trimmed file reply");
            assert!(!response.cancelled);
            assert_eq!(
                location::uri_to_path(&response.uris[0]),
                Some(work().join("spaced.txt"))
            );

            let (mut app, rx) = new_save_chooser("b.txt");
            let before = snapshot(&work());
            press(&mut app, Key::Enter, Mods::default());
            assert!(wait_save_state(&mut app, &rx).is_none());
            assert!(matches!(app.rt.state.dialog, Some(Dialog::ReplaceSave(_))));
            press(&mut app, Key::Escape, Mods::default());
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(app.rt.state.dialog.is_none(), "Escape kept replace dialog");
            assert!(
                app.rt.state.chooser.is_some(),
                "Escape cancelled chooser early"
            );
            assert!(
                focused_path(&app).is_some_and(|path| path.contains(crate::view::CHOOSER_NAME_KEY)),
                "Escape from replace confirmation left focus at {:?}",
                focused_path(&app)
            );
            let response = cancel_chooser_with_escape(&mut app, &rx);
            assert!(response.cancelled);
            assert_eq!(snapshot(&work()), before, "cancelled replace changed disk");

            let (mut app, rx) = new_save_chooser("b.txt");
            press(&mut app, Key::Enter, Mods::default());
            assert!(wait_save_state(&mut app, &rx).is_none());
            assert!(matches!(app.rt.state.dialog, Some(Dialog::ReplaceSave(_))));
            assert!(click_matching(&mut app, "button", "Replace"));
            let deadline = Instant::now() + crate::patience::PATIENCE;
            let response = loop {
                app.tick(FRAMES[1]);
                if let Ok(response) = rx.try_recv() {
                    break response;
                }
                assert!(Instant::now() < deadline, "Replace did not answer");
                std::thread::sleep(crate::patience::REST);
            };
            assert!(!response.cancelled);
            assert_eq!(
                location::uri_to_path(&response.uris[0]),
                Some(work().join("b.txt"))
            );
            assert_eq!(snapshot(&work()), before, "confirmed replace changed disk");
        },
    );
}

#[test]
fn settings_restore_defaults_applies_to_live_ui() {
    sealed(
        "fuzz::asking::settings_restore_defaults_applies_to_live_ui",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            app.rt
                .update(|s, _| crate::actions::show_settings(s, Some(1)));
            app.tick(FRAMES[1]);
            assert!(app.rt.state.sidebar_open);
            assert!(app.rt.state.preview_open);
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("Show sidebar");
                }
            });
            app.tick(FRAMES[1]);
            assert!(click_matching(&mut app, "switch", "Show sidebar"));
            wait_for(&mut app, "sidebar off", |_app| {
                !Services::global().config().appearance.show_sidebar
            });
            assert!(!app.rt.state.sidebar_open, "sidebar toggle did not apply");
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("Show preview");
                }
            });
            app.tick(FRAMES[1]);
            assert!(click_matching(&mut app, "switch", "Show preview"));
            wait_for(&mut app, "preview off", |_app| {
                !Services::global().config().appearance.show_preview
            });
            assert!(!app.rt.state.preview_open, "preview toggle did not apply");
            app.rt
                .update(|s, _| crate::actions::show_settings(s, Some(3)));
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("Show hidden files");
                }
            });
            app.tick(FRAMES[1]);
            assert!(click_matching(&mut app, "switch", "Show hidden files"));
            wait_for(&mut app, "hidden on", |_app| {
                Services::global().config().views.show_hidden
            });
            wait_for(&mut app, "hidden listing", |app| {
                !app.rt.state.pane().loading && app.rt.state.pane().show_hidden
            });
            assert!(click_matching(&mut app, "button", "Restore defaults"));
            assert!(click_matching(&mut app, "button", "Restore all settings"));
            wait_for(&mut app, "default settings", |_app| {
                let config = Services::global().config();
                config.appearance.show_sidebar
                    && config.appearance.show_preview
                    && !config.views.show_hidden
            });
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            assert!(
                app.rt.state.sidebar_open,
                "sidebar stayed hidden after restore"
            );
            assert!(
                app.rt.state.preview_open,
                "preview stayed hidden after restore"
            );
            assert!(
                !app.rt.state.pane().show_hidden,
                "hidden files stayed on after restore"
            );
            assert_eq!(
                app.rt.state.sidebar_width,
                Config::default().appearance.sidebar_width
            );
            assert_eq!(
                app.rt.state.preview_width,
                Config::default().appearance.preview_width
            );
        },
    );
}

fn open_extract_dialog(app: &mut App) {
    select(app, &["good.tar.gz"]);
    app.rt.update(|s, _| crate::actions::extract_to_dialog(s));
    app.tick(FRAMES[1]);
    wait_for(app, "extract dialog", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::ExtractTo { .. }))
    });
}

fn set_extract_path(app: &mut App, text: &str) {
    let text = text.to_owned();
    app.rt.update(move |s, _| {
        if let Some(Dialog::ExtractTo { path, .. }) = &mut s.dialog {
            path.replace_text(text);
        }
    });
    app.tick(FRAMES[1]);
}

fn extract_to_destination(input: &str, expected: PathBuf) {
    let _ = fs::remove_dir_all(&expected);
    let mut app = window_app(false);
    open_extract_dialog(&mut app);
    let baseline_jobs: BTreeSet<u64> = app.rt.state.jobs.iter().map(|job| job.id).collect();
    set_extract_path(&mut app, input);
    press(&mut app, Key::Enter, Mods::default());
    let deadline = Instant::now() + crate::patience::PATIENCE;
    let id = loop {
        app.tick(FRAMES[1]);
        if app.rt.state.dialog.is_some() {
            assert!(
                Instant::now() < deadline,
                "extract dialog did not submit {input:?}"
            );
            std::thread::sleep(crate::patience::REST);
            continue;
        }
        let job = app
            .rt
            .state
            .jobs
            .iter()
            .rev()
            .find(|job| !baseline_jobs.contains(&job.id));
        if let Some(job) = job
            && !job.running
            && job.report.is_some()
        {
            break job.id;
        }
        assert!(
            Instant::now() < deadline,
            "extract job did not finish for {input:?}"
        );
        std::thread::sleep(crate::patience::REST);
    };
    let job = app.rt.state.jobs.iter().find(|job| job.id == id).unwrap();
    let report = job.report.as_ref().unwrap();
    assert!(
        report.failed.is_empty(),
        "extract failed for {input:?}: {:?}",
        report.failed
    );
    assert!(
        expected.join("top.txt").is_file(),
        "extract for {input:?} did not land in {}",
        expected.display()
    );
    assert!(
        !std::env::current_dir()
            .map(|dir| dir.join("~").exists())
            .unwrap_or(false),
        "extract created a literal ~ folder for {input:?}"
    );
}

#[test]
fn extract_dialog_keeps_empty_path_and_resolves_typed_folders() {
    sealed(
        "fuzz::asking::extract_dialog_keeps_empty_path_and_resolves_typed_folders",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            open_extract_dialog(&mut app);
            let before = snapshot(&work());
            let baseline_jobs: BTreeSet<u64> = app.rt.state.jobs.iter().map(|job| job.id).collect();
            let baseline_toasts: BTreeSet<u64> = app
                .rt
                .state
                .toasts
                .entries()
                .iter()
                .map(|entry| entry.id)
                .collect();
            set_extract_path(&mut app, "   ");
            press(&mut app, Key::Enter, Mods::default());
            for _ in 0..6 {
                app.tick(FRAMES[1]);
            }
            assert!(
                matches!(app.rt.state.dialog, Some(Dialog::ExtractTo { .. })),
                "empty extract path closed the dialog silently"
            );
            assert!(
                new_notice(&app, &baseline_toasts).is_some(),
                "empty extract path gave no message"
            );
            assert!(
                app.rt
                    .state
                    .jobs
                    .iter()
                    .all(|job| baseline_jobs.contains(&job.id)),
                "empty extract path started a job"
            );
            assert_eq!(snapshot(&work()), before, "empty extract path changed disk");
            press(&mut app, Key::Escape, Mods::default());
            app.tick(FRAMES[1]);
            assert!(app.rt.state.dialog.is_none());

            fixture();
            reset_config();
            extract_to_destination("~/tilde-out", home().join("tilde-out"));
            fixture();
            reset_config();
            extract_to_destination("relative-out", work().join("relative-out"));
        },
    );
}

const SEARCHES: [&str; 10] = [
    "a",
    "txt",
    "zzzz",
    "[",
    "*?{",
    "line\nbreak",
    "👩‍👩‍👧",
    "\u{202e}",
    " ",
    "café",
];

fn search_restore_sequence(cx: &mut PropCx<'_>, dark: bool, query_at: u8) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    select(&mut app, &["a.txt"]);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let before_paths: Vec<PathBuf> = app
        .rt
        .state
        .pane()
        .visible_entries()
        .map(|entry| entry.path())
        .collect();
    let before_selection = app.rt.state.pane().selection.clone();
    let before_cursor = app.rt.state.pane().cursor.clone();
    let pane = pane_focus_key(app.rt.state.pane().id);
    press(&mut app, Key::Command('f'), ctrl());
    assert!(app.rt.state.search_open, "search did not open");
    let query = SEARCHES[usize::from(query_at) % SEARCHES.len()];
    cx.collect(if query.is_empty() { "empty" } else { "query" });
    app.rt.paste(query);
    app.tick(FRAMES[1]);
    let deadline = Instant::now() + crate::patience::PATIENCE;
    loop {
        app.tick(FRAMES[1]);
        let done = app
            .rt
            .state
            .pane()
            .search
            .as_ref()
            .is_none_or(|search| search.done);
        if done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "search never finished for {query:?}"
        );
        std::thread::sleep(crate::patience::REST);
    }
    let presses = close_with_escape(&mut app);
    prop_assert!(
        all_closed(&app),
        "search stayed open after {presses} escapes"
    );
    wait_for(&mut app, "listing restore", |app| {
        !app.rt.state.pane().loading
    });
    let after_paths: Vec<PathBuf> = app
        .rt
        .state
        .pane()
        .visible_entries()
        .map(|entry| entry.path())
        .collect();
    prop_assert_eq!(after_paths, before_paths, "search clear lost listing order");
    let restored: BTreeSet<PathBuf> = after_paths.iter().cloned().collect();
    prop_assert!(
        app.rt
            .state
            .pane()
            .selection
            .iter()
            .all(|path| restored.contains(&path)),
        "search clear left a selected path outside the listing"
    );
    if let Some(cursor) = &app.rt.state.pane().cursor {
        prop_assert!(
            restored.contains(cursor),
            "search clear left a cursor outside the listing"
        );
    }
    let _ = (before_selection, before_cursor);
    prop_assert_eq!(app.rt.state.pane().filter, None, "filter stayed active");
    prop_assert_eq!(snapshot(&work()), before_disk, "search changed files");
    prop_assert_eq!(config_text(), before_config, "search changed settings");
    prop_assert_eq!(focused_key(&app), Some(pane), "search clear lost focus");
}

#[test]
fn search_clear_restores_the_exact_listing() {
    sealed(
        "fuzz::asking::search_clear_restores_the_exact_listing",
        || {
            property((gens::bool(), u8::arbitrary()), |cx, (dark, query_at)| {
                search_restore_sequence(cx, dark, query_at)
            })
            .id("asking-search-restore")
            .runs(5)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

const LOCATION_INPUTS: [&str; 9] = [
    "~/w",
    "~/",
    "/tm",
    "~/missing/",
    "~/.c",
    " ",
    "./w",
    "~/w/",
    "\u{202e}~/",
];

fn set_location_text(app: &mut App, text: &str) {
    let text = text.to_owned();
    app.rt.update(move |s, _| {
        if let Some(edit) = s.location_edit.as_mut() {
            edit.replace_text(text);
        }
    });
    app.tick(FRAMES[1]);
}

#[test]
fn location_suggestions_are_sorted_directories_and_apply_cleanly() {
    sealed(
        "fuzz::asking::location_suggestions_are_sorted_directories_and_apply_cleanly",
        || {
            fixture();
            reset_config();
            fs::create_dir_all(home().join("alpha")).unwrap();
            fs::create_dir_all(home().join("zeta")).unwrap();
            fs::write(home().join("alpha-file.txt"), b"").unwrap();
            let mut app = window_app(true);
            let before_disk = snapshot(&work());
            let before_config = config_text();
            let pane = pane_focus_key(app.rt.state.pane().id);
            press(&mut app, Key::Command('l'), ctrl());
            wait_for(&mut app, "location edit", |app| {
                app.rt.state.location_edit.is_some()
            });
            for input in LOCATION_INPUTS {
                set_location_text(&mut app, input);
                wait_for(&mut app, "suggestions", |app| {
                    let s = &app.rt.state;
                    s.location_suggest_query.as_deref() == Some(input)
                        && s.location_suggestion.as_ref() == s.location_suggestions.first()
                });
                for _ in 0..4 {
                    app.tick(FRAMES[1]);
                }
                let suggestions = app.rt.state.location_suggestions.clone();
                let first = app.rt.state.location_suggestion.clone();
                let hidden_prefix = input.rsplit('/').next().unwrap_or("").starts_with('.');
                assert!(suggestions.len() <= 8, "too many suggestions for {input:?}");
                assert_eq!(
                    first,
                    suggestions.first().cloned(),
                    "first suggestion mismatch"
                );
                let mut sorted = suggestions.clone();
                sorted.sort();
                sorted.dedup();
                assert_eq!(sorted, suggestions, "suggestions not sorted for {input:?}");
                for suggestion in &suggestions {
                    let path = Path::new(suggestion.trim_end_matches('/'));
                    assert!(
                        suggestion.ends_with('/'),
                        "suggestion lacks slash: {suggestion:?}"
                    );
                    assert!(path.is_dir(), "suggestion is not a folder: {suggestion:?}");
                    if !hidden_prefix
                        && path
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                    {
                        assert!(
                            input.contains("/."),
                            "hidden folder suggested for {input:?}: {suggestion:?}"
                        );
                    }
                }
            }
            set_location_text(&mut app, "~/w");
            wait_for(&mut app, "work suggestion", |app| {
                app.rt.state.location_suggestion.is_some()
            });
            let suggestion = app.rt.state.location_suggestion.clone().unwrap();
            press(&mut app, Key::Tab, Mods::default());
            let accepted = app
                .rt
                .state
                .location_edit
                .as_ref()
                .map(|edit| edit.text.clone());
            assert_eq!(accepted.as_deref(), Some(suggestion.as_str()));
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "location navigate", |app| {
                app.rt.state.location_edit.is_none()
            });
            assert_eq!(
                app.rt.state.pane().location.native_path(),
                Some(work().as_path())
            );
            assert_eq!(focused_key(&app), Some(pane), "location enter lost focus");
            assert_eq!(snapshot(&work()), before_disk, "location bar changed files");
            assert_eq!(
                config_text(),
                before_config,
                "location bar changed settings"
            );
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
        },
    );
}

fn error_report_notice_sequence(cx: &mut PropCx<'_>, dark: bool, title: u8, detail: u8, item: u8) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    app.rt.update(|s, _| {
        let now = s.toast_clock.elapsed().as_secs_f64();
        let _ = s
            .toasts
            .step(rune_kit::ToastEvent::Dismissed { id: None, now });
    });
    app.tick(FRAMES[1]);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let pane = pane_focus_key(app.rt.state.pane().id);
    let title_text = text_at(title);
    let detail_text = text_at(detail);
    let item_text = text_at(item);
    let path = work().join(text_at(item.wrapping_add(1)));
    let target = title_text.clone();
    cx.collect(if title_text.is_empty() {
        "empty"
    } else {
        "error"
    });
    app.rt.update(move |s, _| {
        let mut report = crate::diagnostics::ErrorReport::new(title_text, detail_text)
            .operation("Open")
            .target(target)
            .location(&Location::local(work()));
        report.push_item(Some(&path), item_text);
        crate::actions::error_toast(s, report);
    });
    for _ in 0..4 {
        app.tick(FRAMES[1]);
    }
    assert!(
        !app.rt.state.toasts.entries().is_empty(),
        "error toast missing"
    );
    assert!(
        app.rt.state.toasts.entries().len() <= 4,
        "toast limit exceeded"
    );
    assert!(
        click_matching(&mut app, "button", "More Info"),
        "More Info missing on error toast"
    );
    wait_for(&mut app, "error details", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::ErrorDetails { .. }))
    });
    assert!(
        app.rt.state.toasts.entries().is_empty(),
        "error toast stayed after opening details: {:?}",
        app.rt
            .state
            .toasts
            .entries()
            .iter()
            .map(|entry| (entry.id, entry.options.title.clone()))
            .collect::<Vec<_>>()
    );
    let presses = close_with_escape(&mut app);
    assert!(
        all_closed(&app),
        "error details stayed after {presses} escapes"
    );
    assert_eq!(focused_key(&app), Some(pane), "error details lost focus");
    assert_eq!(
        snapshot(&work()),
        before_disk,
        "error details changed files"
    );
    assert_eq!(
        config_text(),
        before_config,
        "error details changed settings"
    );
    for index in 0..8 {
        app.rt.update(move |s, _| {
            crate::actions::toast(s, &format!("notice {index}"), None);
        });
    }
    app.tick(FRAMES[1]);
    assert_eq!(
        app.rt.state.toasts.entries().len(),
        4,
        "toast limit not kept"
    );
}

#[test]
fn error_notifications_open_clean_details_and_stay_bounded() {
    sealed(
        "fuzz::asking::error_notifications_open_clean_details_and_stay_bounded",
        || {
            property(
                (
                    gens::bool(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                    u8::arbitrary(),
                ),
                |cx, (dark, title, detail, item)| {
                    error_report_notice_sequence(cx, dark, title, detail, item)
                },
            )
            .id("asking-error-notifications")
            .runs(5)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

const COMPRESS_NAMES: [&str; 12] = [
    "archive",
    "archive.zip",
    "another.tar.gz",
    "folder",
    "  archive  ",
    "café 👩‍👩‍👧",
    "line\nbreak",
    "",
    " ",
    ".",
    "..",
    "a/b",
];

fn compress_confirm_sequence(cx: &mut PropCx<'_>, dark: bool, name_at: u8) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    select(&mut app, &["a.txt"]);
    app.rt.update(|s, _| crate::actions::compress_dialog(s));
    app.tick(FRAMES[1]);
    wait_for(&mut app, "compress dialog", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::Compress { .. }))
    });
    let name = COMPRESS_NAMES[usize::from(name_at) % COMPRESS_NAMES.len()].to_owned();
    let typed = name.clone();
    app.rt.update(move |s, _| {
        if let Some(Dialog::Compress { name, error, .. }) = &mut s.dialog {
            name.replace_text(typed);
            *error = None;
        }
    });
    app.tick(FRAMES[1]);
    let before = snapshot(&work());
    let baseline_jobs: BTreeSet<u64> = app.rt.state.jobs.iter().map(|job| job.id).collect();
    let baseline_toasts: BTreeSet<u64> = app
        .rt
        .state
        .toasts
        .entries()
        .iter()
        .map(|entry| entry.id)
        .collect();
    press(&mut app, Key::Enter, Mods::default());
    let trimmed = name.trim();
    let valid = !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains('/')
        && !trimmed.contains('\0');
    cx.collect(if valid { "valid" } else { "invalid" });
    if !valid {
        for _ in 0..4 {
            app.tick(FRAMES[1]);
        }
        let error = match &app.rt.state.dialog {
            Some(Dialog::Compress { error, .. }) => error.clone(),
            _ => panic!("compress dialog closed for invalid name {name:?}"),
        };
        assert!(
            error.is_some(),
            "invalid compress name {name:?} got no error"
        );
        assert_eq!(snapshot(&work()), before, "invalid compress changed disk");
        assert!(
            app.rt
                .state
                .jobs
                .iter()
                .all(|job| baseline_jobs.contains(&job.id)),
            "invalid compress started a job"
        );
        return;
    }
    let suffix = ".zip";
    let file_name = if trimmed.ends_with(suffix) {
        trimmed.to_owned()
    } else {
        format!("{trimmed}{suffix}")
    };
    let dest = work().join(file_name);
    let deadline = Instant::now() + crate::patience::PATIENCE;
    let id = loop {
        app.tick(FRAMES[1]);
        if app.rt.state.dialog.is_some() {
            assert!(
                Instant::now() < deadline,
                "compress dialog did not submit {name:?}"
            );
            std::thread::sleep(crate::patience::REST);
            continue;
        }
        let job = app
            .rt
            .state
            .jobs
            .iter()
            .rev()
            .find(|job| !baseline_jobs.contains(&job.id));
        if let Some(job) = job
            && !job.running
            && job.report.is_some()
        {
            break job.id;
        }
        assert!(
            Instant::now() < deadline,
            "compress job did not finish for {name:?}"
        );
        std::thread::sleep(crate::patience::REST);
    };
    let job = app.rt.state.jobs.iter().find(|job| job.id == id).unwrap();
    let report = job.report.as_ref().unwrap();
    assert!(
        report.failed.is_empty(),
        "compress failed for {name:?}: {:?}",
        report.failed
    );
    assert!(dest.is_file(), "compress did not create {}", dest.display());
    assert!(
        before.0.contains_key(Path::new("a.txt")),
        "source vanished before compress"
    );
    assert_eq!(
        snapshot(&work()).0.get(Path::new("a.txt")),
        before.0.get(Path::new("a.txt")),
        "compress changed its source"
    );
    assert!(
        new_notice(&app, &baseline_toasts).is_none(),
        "successful compress raised a notice"
    );
}

#[test]
fn compress_dialog_validates_names_and_creates_the_named_archive() {
    sealed(
        "fuzz::asking::compress_dialog_validates_names_and_creates_the_named_archive",
        || {
            property((gens::bool(), u8::arbitrary()), |cx, (dark, name_at)| {
                compress_confirm_sequence(cx, dark, name_at)
            })
            .id("asking-compress-confirm")
            .runs(6)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

fn open_chooser_expect(
    save: bool,
    multiple: bool,
    directory: bool,
    files: Vec<String>,
    selected: &[&str],
    clear: bool,
) -> PortalResponse {
    fixture();
    reset_config();
    let request = PortalRequest {
        id: 55_000,
        save,
        multiple,
        directory,
        title: if save { "Save" } else { "Open" }.into(),
        current_folder: Some(location::file_uri(&work())),
        current_name: save.then(|| "untitled.txt".to_owned()),
        filters: Vec::new(),
        current_filter: None,
        choices: Vec::new(),
        show_hidden: None,
        accept_label: None,
        parent_window: None,
        modal: true,
        files,
    };
    let (reply, rx) = crossbeam_channel::unbounded();
    let ui = Ui::new_chooser(request, reply);
    let mut app = build_app(true, ui);
    wait_for(&mut app, "chooser", |app| !app.rt.state.pane().loading);
    if !selected.is_empty() {
        let paths: Vec<String> = selected
            .iter()
            .map(|name| work().join(name).to_string_lossy().into_owned())
            .collect();
        command(&mut app, "select", json!({ "paths": paths }));
    } else if clear {
        app.rt.update(|s, _| s.pane_mut().clear_selection());
        app.tick(FRAMES[1]);
    }
    let label = match (save, directory) {
        (true, _) => "Save",
        (_, true) => "Select",
        _ => "Open",
    };
    assert!(
        click_matching(&mut app, "button", label),
        "could not press {label}"
    );
    let deadline = Instant::now() + crate::patience::PATIENCE;
    loop {
        app.tick(FRAMES[1]);
        if let Ok(response) = rx.try_recv() {
            assert!(app.rt.state.chooser.is_none());
            return response;
        }
        assert!(Instant::now() < deadline, "chooser did not answer {label}");
        std::thread::sleep(crate::patience::REST);
    }
}

fn response_paths(response: &PortalResponse) -> BTreeSet<PathBuf> {
    response
        .uris
        .iter()
        .map(|uri| location::uri_to_path(uri).unwrap())
        .collect()
}

#[test]
fn chooser_modes_return_the_selected_files_and_folders() {
    sealed(
        "fuzz::asking::chooser_modes_return_the_selected_files_and_folders",
        || {
            let response =
                open_chooser_expect(false, true, false, Vec::new(), &["a.txt", "b.txt"], false);
            assert!(!response.cancelled);
            assert_eq!(
                response_paths(&response),
                BTreeSet::from([work().join("a.txt"), work().join("b.txt")])
            );

            let response =
                open_chooser_expect(false, false, false, Vec::new(), &["a.txt", "b.txt"], false);
            assert_eq!(response.uris.len(), 1);
            assert!(
                response_paths(&response).contains(&work().join("a.txt"))
                    || response_paths(&response).contains(&work().join("b.txt"))
            );

            let response = open_chooser_expect(false, false, true, Vec::new(), &["folder"], false);
            assert_eq!(
                response_paths(&response),
                BTreeSet::from([work().join("folder")])
            );

            let response = open_chooser_expect(false, false, true, Vec::new(), &[], false);
            assert_eq!(response_paths(&response), BTreeSet::from([work()]));

            let response =
                open_chooser_expect(false, true, true, Vec::new(), &["folder", "sub"], false);
            assert_eq!(
                response_paths(&response),
                BTreeSet::from([work().join("folder"), work().join("sub")])
            );

            let response = open_chooser_expect(false, false, true, Vec::new(), &["a.txt"], false);
            assert_eq!(response_paths(&response), BTreeSet::from([work()]));

            let response = open_chooser_expect(
                true,
                false,
                false,
                vec!["fresh one.txt".into(), "fresh two.txt".into()],
                &[],
                false,
            );
            assert!(!response.cancelled);
            assert_eq!(
                response_paths(&response),
                BTreeSet::from([work().join("fresh one.txt"), work().join("fresh two.txt")])
            );
        },
    );
}

#[test]
fn settings_text_fields_commit_and_reload() {
    sealed(
        "fuzz::asking::settings_text_fields_commit_and_reload",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            app.rt
                .update(|s, _| crate::actions::show_settings(s, Some(0)));
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("Terminal");
                }
            });
            app.tick(FRAMES[1]);
            assert!(
                click_key(&mut app, "settings-terminal"),
                "terminal field missing"
            );
            press(&mut app, Key::Command('a'), ctrl());
            app.rt.paste("my-terminal --flag");
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "terminal commit", |_app| {
                Services::global().config().general.terminal_command == "my-terminal --flag"
            });
            assert!(config_roundtrips());
            press(&mut app, Key::Escape, Mods::default());
            press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "settings close", |app| {
                app.rt.state.settings.is_none()
            });
            app.rt.update(|s, _| {
                crate::actions::show_settings(s, Some(crate::settings::ADVANCED_TAB))
            });
            app.tick(FRAMES[1]);
            assert_eq!(
                app.rt.state.settings.as_ref().unwrap().terminal.text,
                "my-terminal --flag"
            );
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("Log level");
                }
            });
            app.tick(FRAMES[1]);
            assert!(click_matching(&mut app, "radio", "Debug"));
            wait_for(&mut app, "log level commit", |_app| {
                Services::global().config().advanced.log_level == "debug"
            });
            assert!(config_roundtrips());
        },
    );
}

fn all_effective_chords(config: &Config) -> BTreeMap<String, Vec<String>> {
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for command in crate::actions::COMMANDS {
        let raw: Vec<String> = match config.keybinds.get(command.id) {
            Some(chords) => chords.clone(),
            None => crate::actions::default_shortcut(command.id)
                .map(|chord| vec![chord.to_owned()])
                .unwrap_or_default(),
        };
        for chord in raw {
            if let Ok(parsed) = chord.parse::<rune::Shortcut>() {
                let text = parsed.keycaps().join(" ");
                seen.entry(text).or_default().push(command.id.to_owned());
            }
        }
    }
    seen
}

#[test]
fn settings_keybind_conflict_checks_every_saved_chord() {
    sealed(
        "fuzz::asking::settings_keybind_conflict_checks_every_saved_chord",
        || {
            fixture();
            reset_config();
            Services::global().update_config_silent(|config| {
                config
                    .keybinds
                    .insert("back".into(), vec!["Alt+Left".into(), "F11".into()]);
            });
            let mut app = window_app(true);
            open_shortcuts(&mut app);
            assert!(start_recorder(&mut app, "forward"), "recorder missing");
            physical_press(&mut app, Key::Function(11), Mods::default());
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            let config = Services::global().config();
            let chords = all_effective_chords(&config);
            let duplicates: Vec<_> = chords
                .iter()
                .filter(|(_, commands)| commands.len() > 1)
                .collect();
            assert!(
                duplicates.is_empty(),
                "accepted a shortcut already used by a later chord: {duplicates:?}"
            );
            assert_eq!(
                config.keybinds.get("forward"),
                None,
                "conflicting shortcut was saved"
            );
        },
    );
}

fn fake_apps() -> Vec<tally_core::xdg::AppEntry> {
    vec![
        tally_core::xdg::AppEntry {
            id: "alpha.desktop".into(),
            name: "Alpha Editor".into(),
            icon: None,
            comment: Some("Edit text".into()),
        },
        tally_core::xdg::AppEntry {
            id: "beta.desktop".into(),
            name: "Beta Viewer".into(),
            icon: None,
            comment: Some("Read files".into()),
        },
        tally_core::xdg::AppEntry {
            id: "gamma.desktop".into(),
            name: "Gamma Tool".into(),
            icon: None,
            comment: None,
        },
    ]
}

fn show_open_with(app: &mut App) {
    let apps = fake_apps();
    let paths = vec![work().join("a.txt")];
    app.rt.update(move |s, _| {
        s.open_with_apps = apps.clone();
        s.open_with_default = Some("alpha.desktop".into());
        s.open_with_filter.replace_text("");
        s.open_with_selected = 0;
        s.dialog = Some(Dialog::OpenWith {
            paths: paths.clone(),
        });
    });
    app.tick(FRAMES[1]);
    wait_for(app, "open with dialog", |app| {
        matches!(app.rt.state.dialog, Some(Dialog::OpenWith { .. }))
    });
}

#[test]
fn open_with_filters_launches_and_resets_cleanly() {
    sealed(
        "fuzz::asking::open_with_filters_launches_and_resets_cleanly",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            let before = snapshot(&work());
            let config_before = config_text();
            let pane = pane_focus_key(app.rt.state.pane().id);
            show_open_with(&mut app);
            app.rt.paste("no such tool");
            app.tick(FRAMES[1]);
            press(&mut app, Key::Enter, Mods::default());
            assert!(
                matches!(app.rt.state.dialog, Some(Dialog::OpenWith { .. })),
                "Return launched with zero matches"
            );
            press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "open with close", |app| {
                app.rt.state.dialog.is_none()
            });
            assert!(app.rt.state.open_with_filter.text.is_empty());
            assert_eq!(app.rt.state.open_with_selected, 0);
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert_eq!(focused_key(&app), Some(pane.clone()));

            show_open_with(&mut app);
            app.rt.paste("edit");
            app.tick(FRAMES[1]);
            assert_eq!(app.rt.state.open_with_filter.text, "edit");
            press(&mut app, Key::Down, Mods::default());
            press(&mut app, Key::PageDown, Mods::default());
            assert_eq!(app.rt.state.open_with_selected, 0);
            press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "open with close", |app| {
                app.rt.state.dialog.is_none()
            });

            app.rt.update(|s, _| {
                let now = s.toast_clock.elapsed().as_secs_f64();
                let _ = s
                    .toasts
                    .step(rune_kit::ToastEvent::Dismissed { id: None, now });
            });
            app.tick(FRAMES[1]);
            let baseline: BTreeSet<u64> = app
                .rt
                .state
                .toasts
                .entries()
                .iter()
                .map(|entry| entry.id)
                .collect();
            show_open_with(&mut app);
            app.rt.paste("beta");
            app.tick(FRAMES[1]);
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "open with close", |app| {
                app.rt.state.dialog.is_none()
            });
            assert!(app.rt.state.open_with_filter.text.is_empty());
            let deadline = Instant::now() + crate::patience::PATIENCE;
            loop {
                app.tick(FRAMES[1]);
                if new_notice(&app, &baseline).is_some() {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "launching a missing app gave no message"
                );
                std::thread::sleep(crate::patience::REST);
            }
            assert_eq!(snapshot(&work()), before, "open with changed files");
            assert_eq!(config_text(), config_before, "open with changed settings");
        },
    );
}

#[test]
fn password_dialog_applies_only_on_confirm() {
    sealed(
        "fuzz::asking::password_dialog_applies_only_on_confirm",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            let pane_id = app.rt.state.pane().id;
            let archive = work().join("pack.zip");
            let before = snapshot(&work());
            let config_before = config_text();
            let open = |app: &mut App| {
                let archive = archive.clone();
                app.rt.update(move |s, _| {
                    s.navigate(Location::Archive(tally_core::location::ArchiveLocation {
                        source: archive.clone(),
                        inner: Vec::new(),
                    }));
                    s.pane_mut().archive_password = None;
                    s.dialog = Some(Dialog::Password {
                        action: PendingArchive::Browse {
                            pane: pane_id,
                            source: archive.clone(),
                        },
                        edit: rune::TextEdit::new(""),
                        wrong: false,
                    });
                });
                app.tick(FRAMES[1]);
            };
            open(&mut app);
            app.rt.update(|s, _| {
                if let Some(Dialog::Password { edit, .. }) = &mut s.dialog {
                    edit.replace_text("cancel-me");
                }
            });
            press(&mut app, Key::Escape, Mods::default());
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(app.rt.state.dialog.is_none());
            assert_eq!(
                app.rt.state.pane().archive_password,
                None,
                "cancel stored the password"
            );
            wait_for(&mut app, "the archive", |app| !app.rt.state.pane().loading);
            open(&mut app);
            app.rt.update(|s, _| {
                if let Some(Dialog::Password { edit, .. }) = &mut s.dialog {
                    edit.replace_text("s3cret");
                }
            });
            press(&mut app, Key::Enter, Mods::default());
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(app.rt.state.dialog.is_none());
            assert_eq!(
                app.rt.state.pane().archive_password.as_deref(),
                Some("s3cret")
            );
            assert_eq!(snapshot(&work()), before, "password dialog changed files");
            assert_eq!(
                config_text(),
                config_before,
                "password dialog changed settings"
            );
        },
    );
}

#[test]
fn location_bar_empty_relative_and_uri_entries_are_safe() {
    sealed(
        "fuzz::asking::location_bar_empty_relative_and_uri_entries_are_safe",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            let before = snapshot(&work());
            let config_before = config_text();
            let pane = pane_focus_key(app.rt.state.pane().id);

            press(&mut app, Key::Command('l'), ctrl());
            set_location_text(&mut app, "   ");
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "empty location close", |app| {
                app.rt.state.location_edit.is_none()
            });
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert_eq!(
                app.rt.state.pane().location.native_path(),
                Some(work().as_path())
            );
            assert_eq!(focused_key(&app), Some(pane.clone()));

            press(&mut app, Key::Command('l'), ctrl());
            set_location_text(&mut app, "sub");
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "relative location", |app| {
                app.rt.state.location_edit.is_none()
                    && app.rt.state.pane().location.native_path()
                        == Some(work().join("sub").as_path())
                    && !app.rt.state.pane().loading
            });
            assert_eq!(focused_key(&app), Some(pane.clone()));

            let folder = work().join("folder");
            let uri = location::file_uri(&folder);
            press(&mut app, Key::Command('l'), ctrl());
            set_location_text(&mut app, &uri);
            press(&mut app, Key::Enter, Mods::default());
            wait_for(&mut app, "uri location", |app| {
                app.rt.state.location_edit.is_none()
                    && app.rt.state.pane().location.native_path() == Some(folder.as_path())
                    && !app.rt.state.pane().loading
            });
            press(&mut app, Key::Command('l'), ctrl());
            set_location_text(&mut app, "zzzz");
            press(&mut app, Key::Tab, Mods::default());
            assert!(
                app.rt.state.location_edit.is_some(),
                "Tab closed the location editor"
            );
            press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "unfocused location close", |app| {
                app.rt.state.location_edit.is_none()
            });
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert_eq!(focused_key(&app), Some(pane));
            assert_eq!(
                app.rt.state.pane().location.native_path(),
                Some(folder.as_path())
            );
            assert_eq!(snapshot(&work()), before, "location entries changed files");
            assert_eq!(
                config_text(),
                config_before,
                "location entries changed settings"
            );
        },
    );
}

#[test]
fn context_menu_new_folder_cancels_cleanly_and_preserves_focus() {
    sealed(
        "fuzz::asking::context_menu_new_folder_cancels_cleanly_and_preserves_focus",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            let before = snapshot(&work());
            let config_before = config_text();
            let pane = pane_focus_key(app.rt.state.pane().id);
            let pane_id = app.rt.state.pane().id;
            app.rt.update(move |s, _| {
                crate::actions::context_for(
                    s,
                    pane_id,
                    None,
                    rune::PointerPress { x: 420.0, y: 320.0 },
                );
            });
            app.tick(FRAMES[1]);
            wait_for(&mut app, "context menu", |app| {
                app.rt.state.context_menu.is_some()
            });
            assert!(
                click_matching(&mut app, "menuitem", "New Folder"),
                "New Folder missing from background menu"
            );
            wait_for(&mut app, "inline draft", |app| {
                app.rt.state.inline_edit.is_some()
            });
            assert!(app.rt.state.context_menu.is_none());
            app.rt.paste("draft");
            app.tick(FRAMES[1]);
            press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "inline close", |app| {
                app.rt.state.inline_edit.is_none()
            });
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(all_closed(&app));
            assert_eq!(focused_key(&app), Some(pane));
            assert_eq!(
                snapshot(&work()),
                before,
                "cancelled new folder changed files"
            );
            assert_eq!(
                config_text(),
                config_before,
                "cancelled new folder changed settings"
            );
        },
    );
}

#[test]
fn a_refused_shortcut_says_why_and_keeps_listening() {
    sealed(
        "fuzz::asking::a_refused_shortcut_says_why_and_keeps_listening",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            open_shortcuts(&mut app);
            assert!(start_recorder(&mut app, "back"));
            let ctrl = Mods {
                ctrl: true,
                cmd: true,
                ..Default::default()
            };
            for (key, mods, words) in [
                (Key::Tab, Mods::default(), "Add Ctrl, Alt or Super."),
                (
                    Key::Text(" ".into()),
                    ctrl,
                    "Ctrl Space is used by file selection.",
                ),
                (Key::Enter, Mods::default(), "Add Ctrl, Alt or Super."),
                (Key::Function(5), Mods::default(), "F5 is used by Refresh."),
            ] {
                physical_press(&mut app, key, mods);
                for _ in 0..4 {
                    app.tick(FRAMES[1]);
                }
                let settings = app.rt.state.settings.as_ref().unwrap();
                assert!(settings.recorders["back"].is_recording(), "{words}");
                let shown: Vec<String> = app
                    .rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.text)
                    .collect();
                assert!(shown.iter().any(|text| text == words), "{words} {shown:?}");
            }
            physical_press(&mut app, Key::Function(7), Mods::default());
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            let config = Services::global().config();
            assert_eq!(config.keybinds["back"], ["f7"]);
        },
    );
}

#[test]
fn settings_shortcut_clear_backspace_and_reset_work() {
    sealed(
        "fuzz::asking::settings_shortcut_clear_backspace_and_reset_work",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            open_shortcuts(&mut app);
            assert!(start_recorder(&mut app, "back"));
            physical_press(&mut app, Key::Backspace, Mods::default());
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            let config = Services::global().config();
            assert_eq!(
                config.keybinds.get("back").map(Vec::as_slice),
                Some(&[][..]),
                "Backspace did not clear the shortcut"
            );
            let recorder = app
                .rt
                .state
                .settings
                .as_ref()
                .unwrap()
                .recorders
                .get("back")
                .unwrap();
            assert!(
                !recorder.is_recording(),
                "recorder kept recording after clear"
            );
            assert!(
                recorder.keycaps().is_empty(),
                "cleared recorder still shows keys"
            );
            assert!(config_roundtrips());
            physical_press(&mut app, Key::Escape, Mods::default());
            wait_for(&mut app, "settings close", |app| {
                app.rt.state.settings.is_none()
            });
            open_shortcuts(&mut app);
            assert!(click_key(&mut app, "reset-back"), "reset button missing");
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            let config = Services::global().config();
            assert!(!config.keybinds.contains_key("back"), "reset kept override");
            let default_command = crate::actions::COMMANDS
                .iter()
                .find(|command| command.id == "back")
                .unwrap();
            let expected = crate::settings::command_keycaps(&Config::default(), default_command);
            let shown = app
                .rt
                .state
                .settings
                .as_ref()
                .unwrap()
                .recorders
                .get("back")
                .unwrap()
                .keycaps();
            assert_eq!(shown, expected, "reset did not restore default keys");
            assert!(config_roundtrips());
        },
    );
}

#[test]
fn chooser_external_close_answers_cancelled_once() {
    sealed(
        "fuzz::asking::chooser_external_close_answers_cancelled_once",
        || {
            fixture();
            reset_config();
            let request = save_chooser_request("b.txt");
            let id = request.id;
            let (reply, rx) = crossbeam_channel::unbounded();
            let ui = Ui::new_chooser(request, reply);
            let mut app = build_app(true, ui);
            wait_for(&mut app, "chooser", |app| !app.rt.state.pane().loading);
            let window = app.rt.state.id;
            app.rt.update(move |s, tx| {
                if let Some(chooser) = s.chooser.as_mut() {
                    chooser.name.replace_text("b.txt");
                }
                tx.focus(crate::view::CHOOSER_NAME_KEY, true);
            });
            app.tick(FRAMES[1]);
            press(&mut app, Key::Enter, Mods::default());
            assert!(wait_save_state(&mut app, &rx).is_none());
            assert!(matches!(app.rt.state.dialog, Some(Dialog::ReplaceSave(_))));
            app.rt
                .state
                .services
                .push_command(crate::services::AppCommand::CloseChooser { window, id });
            for _ in 0..4 {
                app.tick(FRAMES[1]);
            }
            let response = rx.try_recv().expect("external close reply");
            assert!(response.cancelled);
            assert!(response.uris.is_empty());
            assert!(app.rt.state.chooser.is_none());
            assert!(app.rt.state.dialog.is_none());
            for _ in 0..3 {
                app.tick(FRAMES[1]);
            }
            assert!(rx.try_recv().is_err(), "external close answered twice");
        },
    );
}

#[test]
fn settings_search_clears_when_switching_tabs() {
    sealed(
        "fuzz::asking::settings_search_clears_when_switching_tabs",
        || {
            fixture();
            reset_config();
            let mut app = window_app(true);
            app.rt
                .update(|s, _| crate::actions::show_settings(s, Some(0)));
            app.tick(FRAMES[1]);
            app.rt.update(|s, _| {
                if let Some(settings) = s.settings.as_mut() {
                    settings.search.replace_text("sidebar");
                }
            });
            app.tick(FRAMES[1]);
            assert_eq!(
                app.rt.state.settings.as_ref().unwrap().search.text,
                "sidebar"
            );
            assert!(click_key(&mut app, "settings-tab-3"), "Views tab missing");
            let settings = app.rt.state.settings.as_ref().unwrap();
            assert_eq!(settings.tab, 3);
            assert!(settings.search.text.is_empty(), "tab switch kept search");
        },
    );
}
