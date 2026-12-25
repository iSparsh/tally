use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime};
use serde_json::{Value, json};
use tally_core::agent::{PaneDef, TabDef, WindowDef};
use tally_core::config::PaletteSearch;
use tally_core::location::Location;
use tear_pbt::prelude::*;

use crate::services::{AppCommand, PortalRequest};
use crate::state::Ui;

mod journey;
mod moving;
mod showing;

const SEALED: &str = "TALLY_FUZZ_SEALED";
const TRACE: &str = "TALLY_FUZZ_TRACE";
const CELL: &str = "/tmp/cell";
const FORWARDED: [&str; 8] = [
    "TALLY_TEST_LAG",
    "PBT_REPLAY",
    "PBT_SEED",
    "PBT_MAX_RUNS",
    "PBT_STATS",
    "PBT_PROFILE",
    "RUST_BACKTRACE",
    TRACE,
];
const HIDDEN: [&str; 13] = [
    "/home",
    "/root",
    "/run",
    "/tmp",
    "/var",
    "/media",
    "/mnt",
    "/opt",
    "/srv",
    "/snap",
    "/boot",
    "/usr/local",
    "/usr/share/applications",
];
const VIEWER: &[u8] = b"[Desktop Entry]\nType=Application\nName=Viewer\nExec=/usr/bin/true %U\nMimeType=text/plain;image/png;application/pdf;\n";
const DEFAULTS: &[u8] =
    b"[Default Applications]\ntext/plain=viewer.desktop\nimage/png=viewer.desktop\n";

const SIZES: [(f32, f32); 6] = [
    (1280.0, 800.0),
    (560.0, 380.0),
    (1920.0, 1080.0),
    (700.0, 900.0),
    (120.0, 80.0),
    (3840.0, 2160.0),
];
const RUNS: usize = 24;
const MAX_ACTS: usize = 40;
const MANY_FILES: usize = 600;
const DEADLOCK: Duration = Duration::from_secs(180);
const FRAMES: [f64; 4] = [0.0, 1.0 / 60.0, 0.25, 2.0];
const SIDEBAR_EDGE: f32 = 260.0;

mod asking;

const NAMES: [&[u8]; 18] = [
    b"plain.txt",
    b"-rf",
    b"caf\xc3\xa9.md",
    b"not utf8 \xff\xfe.bin",
    b"line\nbreak.txt",
    b"tab\there.csv",
    b"100%25 #1?.txt",
    b" leading and trailing ",
    b".hidden",
    b"backup~",
    b"\xd8\xb3\xd9\x84\xd8\xa7\xd9\x85.txt",
    b"\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa9\xe2\x80\x8d\xf0\x9f\x91\xa7.txt",
    b"a\xcc\x80\xcc\x81\xcc\x82\xcc\x83.txt",
    b"quote\"'`$(x);&.sh",
    b"back\\slash",
    b"no-extension",
    b"UPPER.TXT",
    b"\xe2\x80\xaeevil.txt",
];
const BROKEN: [&str; 14] = [
    "photo.png",
    "photo.jpg",
    "photo.webp",
    "drawing.svg",
    "moving.gif",
    "paper.pdf",
    "song.mp3",
    "song.ogg",
    "film.mp4",
    "pack.zip",
    "pack.tar.gz",
    "pack.7z",
    "font.ttf",
    "program.desktop",
];
const TEXTS: [&str; 14] = [
    "a",
    "file",
    "",
    " ",
    "../..",
    "/",
    "a/b",
    "[",
    "*?{",
    "\u{202e}abc",
    "👩‍👩‍👧",
    "line\nbreak",
    "0123456789012345678901234567890123456789012345678901234567890123456789",
    "%00%zz",
];
const PLACES: [&str; 20] = [
    "~",
    "/",
    "trash:///",
    "recent:///",
    "network:///",
    "~/odd",
    "~/broken",
    "~/many",
    "~/locked",
    "~/loop",
    "~/deep/a/b/c/d/e/f",
    "~/missing",
    "~/odd/plain.txt",
    "~/good/pack.tar.gz",
    "archive:///tmp/cell/home/good/pack.tar.gz!inner",
    "sftp://nobody:secret@offline.invalid/x",
    "smb://",
    "file:///%00",
    "file:///tmp/%ff%fe",
    "::://\u{0}",
];

static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static TESTER: OnceLock<std::thread::ThreadId> = OnceLock::new();
static STEP: Mutex<Option<(Instant, String)>> = Mutex::new(None);

#[derive(Clone, Debug, Arbitrary)]
enum Act {
    #[arbitrary(weight = 12)]
    Click(u16),
    #[arbitrary(weight = 5)]
    Sidebar(u16),
    #[arbitrary(weight = 4)]
    Double(u16),
    #[arbitrary(weight = 5)]
    Secondary(u16),
    #[arbitrary(weight = 6)]
    Menu(u16),
    #[arbitrary(weight = 4)]
    Drag(u16, u16),
    #[arbitrary(weight = 2)]
    HalfDrag(u16, u16),
    #[arbitrary(weight = 3)]
    Point(u8, u8),
    #[arbitrary(weight = 3)]
    Hover(u16),
    #[arbitrary(weight = 3)]
    Wheel(u16, i8, i8),
    #[arbitrary(weight = 12)]
    Press(u8, u8),
    #[arbitrary(weight = 5)]
    Type(u8),
    #[arbitrary(weight = 2)]
    Paste(u8),
    #[arbitrary(weight = 2)]
    Compose(u8),
    #[arbitrary(weight = 2)]
    Resize(u8, bool),
    #[arbitrary(weight = 7)]
    Run(u8),
    #[arbitrary(weight = 6)]
    Go(u8),
    #[arbitrary(weight = 2)]
    DropFiles(u16, u8),
    #[arbitrary(weight = 2)]
    Restore(u8, u8, i8),
    #[arbitrary(weight = 2)]
    Remote(u8, u8),
    #[arbitrary(weight = 4)]
    Disturb(u8, u8),
    #[arbitrary(weight = 6)]
    Settle,
}

fn pick<T>(from: &[T], at: impl Into<usize>) -> &T {
    &from[at.into() % from.len()]
}

fn keys() -> Vec<Key> {
    let mut keys = vec![
        Key::Enter,
        Key::Backspace,
        Key::Delete,
        Key::Left,
        Key::Right,
        Key::Up,
        Key::Down,
        Key::Home,
        Key::End,
        Key::PageUp,
        Key::PageDown,
        Key::Insert,
        Key::Escape,
        Key::Escape,
        Key::Tab,
        Key::ContextMenu,
        Key::Text(" ".into()),
        Key::Text("a".into()),
        Key::Text("/".into()),
        Key::Text("~".into()),
    ];
    keys.extend((1..=12).map(Key::Function));
    keys.extend(
        "abcdefghijklmnopqrstuvwxyz0123456789,.=-+/"
            .chars()
            .map(Key::Command),
    );
    keys
}

fn mods(bits: u8) -> Mods {
    Mods {
        shift: bits & 1 != 0,
        ctrl: bits & 6 == 6,
        alt: bits & 24 == 24,
        ..Mods::default()
    }
}

fn home() -> PathBuf {
    Path::new(CELL).join("home")
}

fn put(path: &Path, bytes: &[u8]) {
    let _ = fs::write(path, bytes);
}

fn picture() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(24, 16, image::Rgba([200, 40, 90, 255]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

fn tarball() -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for name in ["inner/one.txt", "inner/two.txt", "top.txt"] {
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, name, &b"data"[..]).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn furnish() {
    let home = home();
    if let Ok(read) = fs::read_dir(&home) {
        for entry in read.flatten() {
            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(entry.path()).or_else(|_| fs::remove_file(entry.path()));
        }
    }
    for folder in [
        "odd",
        "broken",
        "good/folder",
        "many",
        "locked",
        "deep/a/b/c/d/e/f",
        "Documents",
        ".local/share/Trash/files",
        ".local/share/Trash/info",
        ".local/share/applications",
        ".local/state/tally",
        ".config/tally",
        ".config/gtk-3.0",
    ] {
        fs::create_dir_all(home.join(folder)).unwrap();
    }
    for name in NAMES {
        put(&home.join("odd").join(OsStr::from_bytes(name)), b"words\n");
    }
    put(&home.join("odd").join("n".repeat(255)), b"");
    let (png, tar) = (picture(), tarball());
    for (at, name) in BROKEN.iter().enumerate() {
        let source = if at % 2 == 0 { &png } else { &tar };
        put(&home.join("broken").join(name), &source[..source.len() / 2]);
    }
    let apps = home.join(".local/share/applications");
    put(&apps.join("viewer.desktop"), VIEWER);
    put(&apps.join("mimeapps.list"), DEFAULTS);
    put(&home.join("good/photo.png"), &png);
    put(&home.join("good/pack.tar.gz"), &tar);
    put(
        &home.join("good/notes.txt"),
        "héllo\n".repeat(40).as_bytes(),
    );
    for at in 0..MANY_FILES {
        put(&home.join(format!("many/item {at}.txt")), b"");
    }
    let _ = symlink(home.join("loop"), home.join("loop"));
    let _ = symlink(&home, home.join("good/back home"));
    let _ = symlink("nowhere", home.join("odd/broken link"));
    let _ = Command::new("mkfifo").arg(home.join("odd/pipe")).status();
    put(&home.join("locked/secret.txt"), b"x");
    let _ = fs::set_permissions(home.join("locked"), fs::Permissions::from_mode(0o000));
    let trash = home.join(".local/share/Trash");
    for (name, info) in [
        (
            "good",
            "[Trash Info]\nPath=/tmp/cell/home/good.txt\nDeletionDate=2026-01-01T00:00:00\n",
        ),
        ("odd", "[Trash Info]\nPath=%ff%00\nDeletionDate=yesterday\n"),
        ("empty", ""),
    ] {
        put(&trash.join("files").join(name), b"trashed");
        put(
            &trash.join("info").join(format!("{name}.trashinfo")),
            info.as_bytes(),
        );
    }
    put(&trash.join("files/orphan"), b"no info");
    let good = tally_core::location::file_uri(&home.join("good/photo.png"));
    let odd = tally_core::location::file_uri(&home.join("odd").join(OsStr::from_bytes(NAMES[3])));
    put(
        &home.join(".local/share/recently-used.xbel"),
        format!(
            r#"<?xml version="1.0"?><xbel version="1.0"><bookmark href="{good}"/><bookmark href="{odd}" visited="x"><title/></bookmark><bookmark href="file:///gone"/><bookmark/></xbel>"#
        )
        .as_bytes(),
    );
    put(
        &home.join(".config/gtk-3.0/bookmarks"),
        format!("{good}\nfile:///gone Gone\nsftp://offline.invalid/ Far\n\n%%%\n").as_bytes(),
    );
}

fn record_panic(info: &std::panic::PanicHookInfo<'_>) {
    if TESTER.get() == Some(&std::thread::current().id()) {
        eprintln!("{info}");
        return;
    }
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let text = format!("[{name}] {info}");
    if std::env::var_os("RUST_BACKTRACE").is_some() {
        eprintln!("{text}\n{}", std::backtrace::Backtrace::force_capture());
    }
    PANICS
        .lock()
        .unwrap_or_else(|held| held.into_inner())
        .push(text);
}

fn watch_for_deadlock() {
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let stuck = STEP
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(since, _)| since.elapsed() > DEADLOCK)
                .map(|(_, what)| what.clone());
            if let Some(what) = stuck {
                eprintln!("stuck for {DEADLOCK:?} in {what}");
                std::process::abort();
            }
        }
    });
}

struct App {
    rt: Runtime<Ui>,
    size: (f32, f32),
}

impl App {
    fn new(dark: bool, chooser: Option<PortalRequest>, start: u8) -> Self {
        let home = home();
        let ui = match chooser {
            Some(request) => Ui::new_chooser(request, crossbeam_channel::unbounded().0),
            None => Ui::new(
                Some(Location::from_input(pick(&PLACES, start), Some(&home))),
                None,
            ),
        };
        let size = SIZES[0];
        let mut rt = Runtime::new(ui, crate::view::view, size, Env::new(dark, 1.0));
        rt.on_key = Some(crate::keys::on_key);
        rt.poll = Some(crate::runtime::poll);
        rt.update(|s, _| crate::runtime::setup(s, std::sync::Arc::new(|| ())));
        let mut app = Self { rt, size };
        app.frame(FRAMES[1]);
        app
    }

    fn frame(&mut self, step: f64) {
        self.rt.frame(step);
    }

    fn quiet(&mut self) -> bool {
        self.stop_searches_beyond_home();
        self.rt.state.services.quiet(self.rt.state.id)
    }

    fn stop_searches_beyond_home(&mut self) {
        let beyond = |place: &Location| {
            place
                .native_path()
                .is_some_and(|path| !path.starts_with(home()))
        };
        let state = &self.rt.state;
        let far: Vec<u64> = state
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .filter(|pane| pane.search.as_ref().is_some_and(|search| !search.done))
            .filter(|pane| beyond(&pane.location))
            .map(|pane| pane.id)
            .collect();
        let palette_is_far = state.palette.as_ref().is_some_and(|palette| {
            palette.scope == PaletteSearch::Computer
                || palette.scope == PaletteSearch::Folder && beyond(&state.pane().location)
        });
        if palette_is_far && let Some(search) = state.services.palette_search_control(state.id) {
            search.cancel();
        }
        if far.is_empty() {
            return;
        }
        self.rt.update(|s, _| {
            for id in far {
                s.services.cancel_search(id);
                if let Some(pane) = s.find_pane_mut(id) {
                    pane.clear_search_state();
                    pane.filter = None;
                }
            }
        });
    }

    fn settle(&mut self) {
        crate::patience::wait_shown("the window to rest", || {
            self.frame(FRAMES[1]);
            self.quiet()
        });
    }

    fn targets(&self, wanted: impl Fn(&ElementInfo) -> bool) -> Vec<(f32, f32)> {
        let (width, height) = self.size;
        self.rt
            .elements()
            .iter()
            .filter(|e| !e.inert && e.opacity > 0.0 && wanted(e))
            .map(|e| (e.rect[0] + e.rect[2] / 2.0, e.rect[1] + e.rect[3] / 2.0))
            .filter(|(x, y)| (0.0..width).contains(x) && (0.0..height).contains(y))
            .collect()
    }

    fn targets_of(&self, wanted: impl Fn(&str) -> bool) -> Vec<(f32, f32)> {
        self.targets(|e| e.key.as_deref().is_some_and(&wanted))
    }

    fn spot(&self, at: u16) -> Option<(f32, f32)> {
        let targets = self.targets(|e| e.role != "generic");
        (!targets.is_empty()).then(|| *pick(&targets, at))
    }

    fn click(&mut self, at: Option<(f32, f32)>, times: usize) {
        let Some((x, y)) = at else { return };
        self.rt.pointer_move(x, y);
        for _ in 0..times {
            self.rt.pointer_down(x, y);
            self.rt.pointer_up(x, y);
        }
    }

    fn drag(&mut self, from: u16, to: u16, release: bool) {
        let (Some((x, y)), Some((to_x, to_y))) = (self.spot(from), self.spot(to)) else {
            return;
        };
        self.rt.pointer_move(x, y);
        self.rt.pointer_down(x, y);
        for part in [0.1, 0.5, 1.0] {
            self.rt
                .pointer_move(x + (to_x - x) * part, y + (to_y - y) * part);
            self.frame(FRAMES[1]);
        }
        if release {
            self.rt.pointer_up(to_x, to_y);
        }
    }

    fn act(&mut self, act: &Act) {
        match *act {
            Act::Click(at) => self.click(self.spot(at), 1),
            Act::Double(at) => self.click(self.spot(at), 2),
            Act::Sidebar(at) => {
                let targets =
                    self.targets(|e| e.role != "generic" && e.rect[0] + e.rect[2] < SIDEBAR_EDGE);
                self.click((!targets.is_empty()).then(|| *pick(&targets, at)), 1);
            }
            Act::Menu(at) => {
                let targets = self.targets(|e| e.role.starts_with("menuitem"));
                self.click((!targets.is_empty()).then(|| *pick(&targets, at)), 1);
            }
            Act::Secondary(at) => {
                if let Some((x, y)) = self.spot(at) {
                    self.rt.pointer_move(x, y);
                    self.rt.secondary_down(x, y);
                    self.rt.secondary_up(x, y);
                }
            }
            Act::Drag(from, to) => self.drag(from, to, true),
            Act::HalfDrag(from, to) => self.drag(from, to, false),
            Act::Point(x, y) => {
                let scale = |at: u8, side: f32| f32::from(at) / 255.0 * side;
                let at = (scale(x, self.size.0), scale(y, self.size.1));
                self.click(Some(at), 1);
            }
            Act::Hover(at) => match self.spot(at) {
                Some((x, y)) if at % 9 != 0 => self.rt.pointer_move(x, y),
                _ => self.rt.pointer_leave(),
            },
            Act::Wheel(at, dx, dy) => {
                if let Some((x, y)) = self.spot(at) {
                    let far = |by: i8| f32::from(by) * 20.0;
                    self.rt.wheel_xy(x, y, far(dx), far(dy));
                }
            }
            Act::Press(key, held) => {
                let (key, mods) = (pick(&keys(), key).clone(), mods(held));
                self.rt.key(KeyEvent { key, mods });
            }
            Act::Type(text) => {
                for letter in pick(&TEXTS, text).chars() {
                    self.rt.key(KeyEvent {
                        key: Key::Text(letter.to_string()),
                        mods: Mods::default(),
                    });
                }
            }
            Act::Paste(text) => self.rt.paste(*pick(&TEXTS, text)),
            Act::Compose(text) => {
                let text = pick(&TEXTS, text).to_string();
                let end = text.len();
                self.rt
                    .ime(rune::Ime::Preedit(text.clone(), Some((0, end)), Vec::new()));
                self.frame(FRAMES[1]);
                self.rt.ime(rune::Ime::Commit(text));
            }
            Act::Resize(size, sharp) => {
                self.size = *pick(&SIZES, size);
                let (size, scale) = (self.size, if sharp { 2.0 } else { 1.0 });
                self.rt.set_viewport(size, scale);
                self.rt.update(|s, _| s.window_size = [size.0, size.1]);
            }
            Act::Run(command) => {
                let id = pick(crate::actions::COMMANDS, command).id;
                self.command(id, Value::Null);
            }
            Act::Go(place) => self.command("navigate", json!({ "path": pick(&PLACES, place) })),
            Act::DropFiles(at, name) => {
                let path = home()
                    .join("odd")
                    .join(OsStr::from_bytes(pick(&NAMES, name)));
                let at = self.spot(at);
                self.rt.drop_files(vec![path], at);
            }
            Act::Restore(place, view, far) => self.restore(place, view, far),
            Act::Remote(action, place) => {
                let path = pick(&PLACES, place).replace('~', &home().to_string_lossy());
                let action = *pick(
                    &[
                        "select", "open", "trash", "copy", "move", "refresh", "describe",
                        "nonsense",
                    ],
                    action,
                );
                let dest = home().join("good/folder");
                self.command(
                    action,
                    json!({ "path": path, "paths": [path], "dest": dest }),
                );
            }
            Act::Disturb(how, name) => disturb(how, name),
            Act::Settle => self.settle(),
        }
    }

    fn command(&mut self, action: &str, args: Value) {
        let id = self.rt.state.id;
        self.rt.state.services.push_command(AppCommand::Action {
            window: Some(id),
            action: action.into(),
            args,
            reply: None,
        });
    }

    fn restore(&mut self, place: u8, view: u8, far: i8) {
        let view_name = *pick(&["list", "grid", "miller", "nonsense"], view);
        let number = *pick(&[f32::NAN, f32::INFINITY, -1.0, 0.0, 1e30], view);
        let pane = |at: u8| PaneDef {
            location: pick(&PLACES, at).to_string(),
            view: Some(view_name.into()),
            sort: Some(pick(&["name", "size", "modified", "type", "x"], view).to_string()),
            group: Some(pick(&["none", "type", "modified", "size", "x"], place).to_string()),
            show_hidden: Some(far > 0),
            selection: vec![home().join("odd/plain.txt").to_string_lossy().into()],
            scroll: Some(f32::from(far) * 1e6),
            miller_depth: Some(usize::from(view) * 1000),
            ..PaneDef::default()
        };
        let def = WindowDef {
            tabs: (0..far.unsigned_abs() % 4)
                .map(|tab| TabDef {
                    panes: (0..view % 4).map(|at| pane(place ^ tab ^ at)).collect(),
                    active_pane: usize::from(view),
                    split: Some(number),
                })
                .collect(),
            active_tab: usize::from(place),
            sidebar_width: Some(number),
            preview_width: Some(number),
            size: Some([number, number]),
            ..WindowDef::default()
        };
        let window = self.rt.state.id;
        self.rt.state.services.push_command(AppCommand::SetWindow {
            window,
            def,
            reply: None,
        });
    }

    fn check(&self, act: &str) {
        let panics = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|held| held.into_inner()));
        prop_assert!(panics.is_empty(), "{act}: {}", panics.join("\n"));
        let report = self.rt.panic_report().map(|report| format!("{report:?}"));
        prop_assert!(report.is_none(), "{act}: {report:?}");
        let ui = &self.rt.state;
        prop_assert!(!ui.tabs.is_empty(), "{act}: no tabs");
        prop_assert!(ui.active_tab < ui.tabs.len(), "{act}: active tab");
        for tab in &ui.tabs {
            prop_assert!(tab.active < tab.panes.len(), "{act}: active pane");
            prop_assert!(tab.split_ratio.is_finite(), "{act}: split");
        }
        for element in self.rt.elements() {
            prop_assert!(
                element.rect.iter().all(|side| side.is_finite()),
                "{act}: {} has no place: {:?}",
                element.path,
                element.rect
            );
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let ui = &mut self.rt.state;
        for job in &ui.jobs {
            ui.services.cancel_operation(job.id);
        }
        let _ = ui.services.drain(ui.id);
        ui.services.detach(ui.id);
        ui.services.registry.remove(ui.id);
    }
}

fn disturb(how: u8, name: u8) {
    let folder = home().join(pick(&["odd", "good", "many", "broken"], how));
    let path = folder.join(OsStr::from_bytes(pick(&NAMES, name)));
    match how / 4 % 6 {
        0 => put(&path, b"changed outside"),
        1 => drop(fs::remove_file(&path)),
        2 => drop(fs::rename(&path, folder.join("renamed outside"))),
        3 => drop(fs::remove_dir_all(&folder)),
        4 => drop(fs::create_dir_all(folder.join("new outside/inner"))),
        _ => {
            if let Ok(mut file) = fs::OpenOptions::new().append(true).open(&path) {
                let _ = file.write_all(b"more");
            }
        }
    }
}

fn chooser(kind: u8) -> Option<PortalRequest> {
    if !kind.is_multiple_of(5) {
        return None;
    }
    let name = pick(&TEXTS, kind / 5).to_string();
    serde_json::from_value(json!({
        "id": u64::from(kind) + 1,
        "save": kind & 8 != 0,
        "multiple": kind & 16 != 0,
        "directory": kind & 32 != 0,
        "title": name,
        "current_folder": pick(&PLACES, kind).replace('~', &home().to_string_lossy()),
        "current_name": name,
        "filters": [],
        "files": if kind & 64 != 0 { vec![name.clone(), "b".into()] } else { Vec::new() },
    }))
    .ok()
}

fn session(cx: &mut PropCx<'_>, dark: bool, kind: u8, start: u8, acts: Vec<Act>) {
    furnish();
    let _ = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|held| held.into_inner()));
    let request = chooser(kind);
    cx.collect(if request.is_some() {
        "chooser"
    } else {
        "window"
    });
    let mut app = App::new(dark, request, start);
    app.check("start");
    for (at, act) in acts.iter().enumerate() {
        let what = format!("step {at} {act:?}");
        if std::env::var_os(TRACE).is_some() {
            eprintln!("{what} in {:?}", app.rt.state.pane().location);
        }
        *STEP.lock().unwrap() = Some((Instant::now(), what.clone()));
        let done = catch_unwind(AssertUnwindSafe(|| {
            app.act(act);
            app.frame(*pick(&FRAMES, at));
            app.frame(FRAMES[1]);
        }));
        *STEP.lock().unwrap() = None;
        if let Err(cause) = done {
            resume_unwind(cause);
        }
        app.check(&what);
        if app.rt.quitted() {
            break;
        }
    }
}

fn seal(name: &str) -> bool {
    if std::env::var_os(SEALED).is_some() {
        return true;
    }
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new("bwrap");
    command.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
    for folder in HIDDEN.iter().filter(|folder| Path::new(folder).is_dir()) {
        command.args(["--tmpfs", folder]);
    }
    command
        .args(["--unshare-all", "--die-with-parent", "--clearenv"])
        .arg("--ro-bind")
        .args([&exe, Path::new("/tmp/tally-fuzz")])
        .args(["--dir", CELL, "--chdir", CELL]);
    let set = |command: &mut Command, name: &str, value: &OsStr| {
        command.arg("--setenv").arg(name).arg(value);
    };
    for name in [SEALED, crate::own_home::OWN_HOME] {
        set(&mut command, name, OsStr::new(CELL));
    }
    set(&mut command, "HOME", home().as_os_str());
    set(&mut command, "PATH", OsStr::new("/usr/bin:/bin"));
    set(&mut command, "XDG_RUNTIME_DIR", OsStr::new("/tmp/run"));
    set(&mut command, "GIO_USE_VFS", OsStr::new("local"));
    set(&mut command, "GST_PLUGIN_SYSTEM_PATH_1_0", OsStr::new(""));
    set(&mut command, "GST_REGISTRY", OsStr::new("/tmp/run/gst"));
    set(&mut command, "DBUS_SESSION_BUS_ADDRESS", OsStr::new(""));
    for name in FORWARDED {
        if let Some(value) = std::env::var_os(name) {
            set(&mut command, name, &value);
        }
    }
    command.args(["--dir", "/tmp/run", "--dir", "/tmp/cell/home", "--"]);
    command.args([
        "/tmp/tally-fuzz",
        "--exact",
        name,
        "--nocapture",
        "--include-ignored",
    ]);
    match command.output() {
        Ok(output) => {
            let text = [output.stdout, output.stderr].concat();
            println!("{}", String::from_utf8_lossy(&text));
            assert!(output.status.success(), "{name}: {}", output.status);
        }
        Err(error) => panic!("the sandbox did not start: {error}"),
    }
    false
}

#[test]
fn any_use_of_the_window_keeps_it_working() {
    if !seal("fuzz::any_use_of_the_window_keeps_it_working") {
        return;
    }
    assert!(fs::write("/usr/tally-fuzz", b"").is_err());
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    property(
        (
            gens::bool(),
            u8::arbitrary(),
            u8::arbitrary(),
            gens::vec(Act::arbitrary(), 1..=MAX_ACTS),
        ),
        |cx, (dark, kind, start, acts)| session(cx, dark, kind, start, acts),
    )
    .id("window-any-use")
    .runs(RUNS)
    .slow_case_ms(None)
    .failure_dir("none")
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}
