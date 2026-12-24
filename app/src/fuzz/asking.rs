use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
const SETTLE_MS: u64 = 1200;
const ESC_LIMIT: usize = 6;
const MAX_NOISE: usize = 6;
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

fn build_app(dark: bool, ui: Ui) -> App {
    let mut rt = Runtime::new(ui, crate::view::view, SIZE, rune::Env::new(dark, 1.0));
    rt.on_key = Some(crate::keys::on_key);
    rt.poll = Some(crate::runtime::poll);
    rt.update(|s, _| crate::runtime::setup(s, std::sync::Arc::new(|| ())));
    let mut app = App { rt, size: SIZE };
    app.frame(FRAMES[1]);
    app
}

fn wait_for(app: &mut App, what: &str, ms: u64, mut done: impl FnMut(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        app.frame(FRAMES[1]);
        if done(app) {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
    app.frame(FRAMES[1]);
}

fn focus_pane(app: &mut App) {
    let key = pane_focus_key(app.rt.state.pane().id);
    app.rt.update(|s, tx| {
        s.focus = FocusArea::View;
        tx.focus(key, true);
    });
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
}

fn window_app(dark: bool) -> App {
    let ui = Ui::new(Some(Location::local(work())), None);
    let mut app = build_app(dark, ui);
    wait_for(&mut app, "the work folder", SETTLE_MS, |app| {
        let pane = app.rt.state.pane();
        !pane.loading && pane.entries.position(&work().join("a.txt")).is_some()
    });
    focus_pane(&mut app);
    app
}

fn press(app: &mut App, key: Key, mods: Mods) {
    app.rt.key(KeyEvent { key, mods });
    app.frame(FRAMES[1]);
}

fn command(app: &mut App, action: &str, args: Value) {
    app.command(action, args);
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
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
            app.frame(FRAMES[1]);
            app.rt.ime(rune::Ime::Commit(text));
        }
    }
    app.frame(FRAMES[1]);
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
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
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
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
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
            app.frame(FRAMES[1]);
        }
        OpenKind::ExtractTo => {
            select(app, &["pack.zip"]);
            app.rt.update(|s, _| crate::actions::extract_to_dialog(s));
            app.frame(FRAMES[1]);
        }
        OpenKind::Properties => {
            select(app, &["a.txt"]);
            let path = work().join("a.txt");
            app.rt
                .update(move |s, _| crate::actions::open_properties(s, path));
            app.frame(FRAMES[1]);
        }
        OpenKind::DeleteConfirm => {
            select(app, &["a.txt"]);
            press(app, Key::Delete, shift());
        }
        OpenKind::OpenWith => {
            select(app, &["a.txt"]);
            app.rt.update(|s, _| crate::actions::open_with_dialog(s));
            app.frame(FRAMES[1]);
        }
        OpenKind::EmptyTrash => {
            let target = DeleteTarget::local(work().join("a.txt")).unwrap();
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::EmptyTrash {
                    targets: vec![target],
                    size: 12,
                });
            });
            app.frame(FRAMES[1]);
        }
        OpenKind::ErrorDetails => {
            app.rt.update(|s, _| {
                let report =
                    crate::diagnostics::ErrorReport::new("Could not copy", "Permission denied")
                        .operation("Copy")
                        .location(&Location::local(work()));
                crate::actions::open_error_report(s, report);
            });
            app.frame(FRAMES[1]);
        }
        OpenKind::Scripts => {
            let paths = vec![work().join("a.txt")];
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::Scripts {
                    paths: paths.clone(),
                    scripts: Vec::new(),
                });
            });
            app.frame(FRAMES[1]);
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
            app.frame(FRAMES[1]);
        }
        OpenKind::Quit => {
            app.rt.update(|s, _| s.dialog = Some(Dialog::Quit));
            app.frame(FRAMES[1]);
        }
        OpenKind::Password => {
            let archive = work().join("pack.zip");
            let dest = work().join("out");
            app.rt.update(move |s, _| {
                s.dialog = Some(Dialog::Password {
                    action: PendingArchive::Extract {
                        archive: archive.clone(),
                        members: None,
                        dest: dest.clone(),
                    },
                    edit: rune::TextEdit::new(""),
                });
            });
            app.frame(FRAMES[1]);
        }
        OpenKind::ReplaceSave => {
            let path = work().join("a.txt");
            app.rt
                .update(move |s, _| s.dialog = Some(Dialog::ReplaceSave(vec![path])));
            app.frame(FRAMES[1]);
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
            app.frame(FRAMES[1]);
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
        OpenKind::ErrorDetails => matches!(s.dialog, Some(Dialog::ErrorDetails { .. })),
        OpenKind::Scripts => matches!(s.dialog, Some(Dialog::Scripts { .. })),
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
        Noise::Type(at) => feed_text(app, *at, 0),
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
        app.frame(FRAMES[1]);
        presses += 1;
    }
    presses
}

fn open_kind_sequence(cx: &mut PropCx<'_>, dark: bool, kind: OpenKind, noise: Vec<Noise>) {
    fixture();
    reset_config();
    let mut app = window_app(dark);
    let before_disk = snapshot(&work());
    let before_config = config_text();
    let pane = pane_focus_key(app.rt.state.pane().id);
    open_kind(&mut app, kind);
    wait_for(&mut app, "dialog", SETTLE_MS, |app| opened_kind(app, kind));
    prop_assert!(opened_kind(&app, kind), "{kind:?} did not open");
    let inline = matches!(
        kind,
        OpenKind::RenameInline | OpenKind::NewFolder | OpenKind::NewFile
    );
    cx.collect(if inline { "inline" } else { "dialog" });
    for noise in &noise {
        apply_noise(&mut app, noise, inline);
        app.check("noise");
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
    if !seal("fuzz::asking::escape_cancels_dialogs_and_inputs_without_touching_files") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    property(
        (
            gens::bool(),
            OpenKind::arbitrary(),
            gens::vec(Noise::arbitrary(), 0..=MAX_NOISE),
        ),
        |cx, (dark, kind, noise)| open_kind_sequence(cx, dark, kind, noise),
    )
    .id("asking-escape-cancels")
    .seed(0x7a11_a001)
    .runs(10)
    .failure_dir("none")
    .check();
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
            app.frame(FRAMES[1]);
        }
        Surface::Extract => {
            select(app, &["pack.zip"]);
            app.rt.update(|s, _| crate::actions::extract_to_dialog(s));
            app.frame(FRAMES[1]);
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
    wait_for(&mut app, "surface", SETTLE_MS, |app| {
        surface_opened(app, surface)
    });
    prop_assert!(surface_opened(&app, surface), "{surface:?} did not open");
    cx.collect(surface.name());
    let inline = surface_inline(surface);
    for noise in &noise {
        apply_noise(&mut app, noise, inline);
        app.check("surface noise");
    }
    let presses = close_with_escape(&mut app);
    prop_assert!(
        all_closed(&app),
        "still open after {presses} escapes on {surface:?}"
    );
    if matches!(surface, Surface::Search) {
        wait_for(&mut app, "search restore", SETTLE_MS, |app| {
            !app.rt.state.pane().loading
        });
    } else {
        app.frame(FRAMES[1]);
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
    if !seal("fuzz::asking::typed_text_and_escape_leave_files_and_settings_alone") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    property(
        (
            gens::bool(),
            Surface::arbitrary(),
            gens::vec(Noise::arbitrary(), 0..=MAX_NOISE),
        ),
        |cx, (dark, surface, noise)| surface_sequence(cx, dark, surface, noise),
    )
    .id("asking-typed-text-isolated")
    .seed(0x7a11_a002)
    .runs(12)
    .failure_dir("none")
    .check();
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
    wait_for(&mut app, "batch rename", SETTLE_MS, |app| {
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
        }) = &mut s.dialog
        {
            find.replace_text(f);
            replace.replace_text(r);
            *regex_flag = regex;
            *keep_flag = keep_ext;
        }
    });
    app.frame(FRAMES[1]);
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
    wait_for(&mut app, "rename dialog to close", SETTLE_MS, |app| {
        app.rt.state.dialog.is_none()
    });
    if expected.as_ref().is_ok_and(Vec::is_empty) {
        for _ in 0..6 {
            app.frame(FRAMES[1]);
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
    let deadline = Instant::now() + Duration::from_millis(SETTLE_MS);
    let mut done_job = None;
    let mut error_title = None;
    loop {
        app.frame(FRAMES[1]);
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
        if Instant::now() >= deadline {
            if let Some(job) = job {
                prop_assert!(
                    !job.running,
                    "rename job never finished after {find:?} -> {replace:?}"
                );
                done_job = Some(job.id);
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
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
    if !seal("fuzz::asking::batch_rename_finishes_what_it_reports") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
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
    .seed(0x7a11_a003)
    .runs(14)
    .failure_dir("none")
    .check();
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
    Wait(u8),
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
        ChooserAct::Wait(how) => app.act(&Act::Wait(how)),
    }
    app.frame(*super::pick(&FRAMES, at));
    app.frame(FRAMES[1]);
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
    let files = if save && kind & 8 != 0 {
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
    loop {
        match rx.try_recv() {
            Ok(response) => answered.push(response),
            Err(crossbeam_channel::TryRecvError::Empty)
            | Err(crossbeam_channel::TryRecvError::Disconnected) => break,
        }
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
    if !request.multiple {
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
        prop_assert!(
            path.exists(),
            "chooser returned missing path {}",
            path.display()
        );
        if request.directory {
            prop_assert!(
                path.is_dir(),
                "directory chooser returned file {}",
                path.display()
            );
        } else if request.save {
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
}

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
    wait_for(&mut app, "chooser listing", SETTLE_MS, |app| {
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
            app.frame(FRAMES[1]);
            drain_response(&rx, &mut answered);
            if !answered.is_empty() || app.rt.state.chooser.is_none() {
                break;
            }
        }
    }
    prop_assert_eq!(
        answered.len(),
        1,
        "chooser did not answer once (open: {}, save: {}, files: {})",
        app.rt.state.chooser.is_some(),
        original.save,
        original.files.len()
    );
    prop_assert!(
        app.rt.state.chooser.is_none(),
        "chooser stayed open after answering"
    );
    for _ in 0..3 {
        app.frame(FRAMES[1]);
        drain_response(&rx, &mut answered);
    }
    prop_assert_eq!(answered.len(), 1, "chooser answered again after closing");
    validate_chooser_response(&answered[0], &original);
}

#[test]
fn chooser_answers_its_caller_exactly_once() {
    if !seal("fuzz::asking::chooser_answers_its_caller_exactly_once") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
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
    .seed(0x7a11_a004)
    .runs(10)
    .failure_dir("none")
    .check();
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
    wait_for(app, "settings", SETTLE_MS, |app| {
        app.rt.state.settings.is_some()
    });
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
    app.frame(FRAMES[1]);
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
    app.frame(FRAMES[1]);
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
            app.frame(FRAMES[1]);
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
    if !seal("fuzz::asking::settings_keybinds_stay_unique_and_roundtrip") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    property(
        (gens::bool(), gens::vec(KeyStep::arbitrary(), 1..=8)),
        |cx, (dark, steps)| settings_keybind_sequence(cx, dark, steps),
    )
    .id("asking-settings-keybinds")
    .seed(0x7a11_a005)
    .runs(8)
    .failure_dir("none")
    .check();
}

#[test]
fn settings_restore_defaults_shows_defaults_and_escape_cancels_recording() {
    if !seal("fuzz::asking::settings_restore_defaults_shows_defaults_and_escape_cancels_recording")
    {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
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
    wait_for(&mut app, "custom shortcut", SETTLE_MS, |_app| {
        Services::global().config().keybinds.contains_key("back")
    });
    assert!(click_matching(&mut app, "button", "Restore defaults"));
    assert!(click_matching(&mut app, "button", "Restore all settings"));
    wait_for(&mut app, "defaults", SETTLE_MS, |_app| {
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
}

#[test]
fn main_menu_items_close_the_menu_and_search_focuses_search() {
    if !seal("fuzz::asking::main_menu_items_close_the_menu_and_search_focuses_search") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    fixture();
    reset_config();
    let mut app = window_app(true);
    assert!(click_matching(&mut app, "button", "Main menu"));
    wait_for(&mut app, "main menu", SETTLE_MS, |app| {
        app.rt.state.menus.main_open
    });
    assert!(
        click_matching(&mut app, "menuitem", "Search files…"),
        "could not pick Search files…"
    );
    assert!(
        app.rt.state.search_open,
        "Search files… did not open search"
    );
    assert_eq!(app.rt.state.focus, FocusArea::Search, "search focus area");
    assert!(
        !app.rt.state.menus.main_open,
        "main menu stayed open after Search files…"
    );
    press(&mut app, Key::Escape, Mods::default());
    assert!(!app.rt.state.search_open, "Escape did not clear search");
    assert!(click_matching(&mut app, "button", "Main menu"));
    wait_for(&mut app, "main menu again", SETTLE_MS, |app| {
        app.rt.state.menus.main_open
    });
    assert!(
        click_matching(&mut app, "menuitem", "Quit Tally"),
        "could not pick Quit Tally"
    );
    for _ in 0..3 {
        app.frame(FRAMES[1]);
    }
    assert!(
        !app.rt.state.menus.main_open,
        "main menu stayed open after Quit Tally"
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

fn confirm_queued_conflicts(dir_first: bool, apply: bool, pick: u8) {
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
        s.conflicts.push((2, second.clone(), second_tx, false));
        s.dialog = Some(Dialog::Conflict {
            conflict: shown,
            apply_to_all: apply,
        });
    });
    app.frame(FRAMES[1]);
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
        app.frame(FRAMES[1]);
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
    if apply && all_compatible {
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
    wait_for(&mut app, "second conflict dialog", SETTLE_MS, |app| {
        matches!(app.rt.state.dialog, Some(Dialog::Conflict { .. }))
    });
    assert!(
        click_matching(&mut app, "button", "Skip"),
        "could not answer second conflict"
    );
    for _ in 0..4 {
        app.frame(FRAMES[1]);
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

#[test]
fn conflict_dialog_answers_only_the_conflicts_it_means_to() {
    if !seal("fuzz::asking::conflict_dialog_answers_only_the_conflicts_it_means_to") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
    for dir_first in [false, true] {
        for apply in [false, true] {
            for pick in 0..3 {
                confirm_queued_conflicts(dir_first, apply, pick);
            }
        }
    }
}

#[test]
fn very_long_text_is_handled_in_every_field() {
    if !seal("fuzz::asking::very_long_text_is_handled_in_every_field") {
        return;
    }
    let _tester = super::TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(super::record_panic));
    super::watch_for_deadlock();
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
        wait_for(&mut app, "surface", SETTLE_MS, |app| {
            surface_opened(app, surface)
        });
        app.rt.paste(&long);
        app.frame(FRAMES[1]);
        app.rt.key(KeyEvent {
            key: Key::Text("👩‍👩‍👧".into()),
            mods: Mods::default(),
        });
        app.rt.key(KeyEvent {
            key: Key::Text("\u{202e}".into()),
            mods: Mods::default(),
        });
        app.frame(FRAMES[1]);
        app.check("long text");
        let presses = close_with_escape(&mut app);
        assert!(
            all_closed(&app),
            "still open after {presses} escapes for {surface:?}"
        );
        if matches!(surface, Surface::Search) {
            wait_for(&mut app, "search restore", SETTLE_MS, |app| {
                !app.rt.state.pane().loading
            });
        } else {
            app.frame(FRAMES[1]);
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
}
