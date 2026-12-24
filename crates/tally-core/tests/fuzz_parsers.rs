mod own_home;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tally_core::agent::{PaneDef, TabDef, WindowDef, parse_group, parse_sort, parse_view};
use tally_core::config::{Config, INTERFACE_SCALE_LIMITS};
use tally_core::entry::{GroupKey, SortKey};
use tally_core::ipc::{self, Request, Response};
use tally_core::journal::{self, Journal};
use tally_core::location::{ArchiveLocation, Location, file_uri, uri_to_path};
use tally_core::session::Session;
use tally_core::state::{FolderView, State};
use tally_core::task::Task;
use tally_core::trash;
use tally_core::xdg::{self, Bookmark};
use tear_pbt::prelude::*;

const FAST_RUNS: usize = 300;
const IO_RUNS: usize = 120;
const SEED_LOCATION_URI: u64 = 0x7a11_3001;
const SEED_LOCATION_INPUT: u64 = 0x7a11_3002;
const SEED_CONFIG: u64 = 0x7a11_3003;
const SEED_STATE: u64 = 0x7a11_3004;
const SEED_SESSION: u64 = 0x7a11_3005;
const SEED_WINDOW_DEF: u64 = 0x7a11_3006;
const SEED_IPC: u64 = 0x7a11_3007;
const SEED_BOOKMARKS: u64 = 0x7a11_3008;
const SEED_SCRIPTS: u64 = 0x7a11_3009;
const SEED_JOURNAL: u64 = 0x7a11_300a;
const SEED_TRASH_ROUNDTRIP: u64 = 0x7a11_300b;
const MAX_UNIX_NAME: usize = 255;
const IPC_TIMEOUT: Duration = Duration::from_secs(2);
const SECRET_CANARY: &str = "CANARY_SECRET_991";

const UNIX_EDGE_BYTES: &[u8] =
    b"ab09._-~ %#?\\/'\"*!@:;\n\r\t\x01\x1f\x7f\x80\xc3\xa9\xf0\x9f\x98\x80\xfe\xff";

const TOML_EDGE_VALUES: &[&str] = &[
    "nan",
    "+nan",
    "-nan",
    "inf",
    "+inf",
    "-inf",
    "0.0",
    "-0.0",
    "1e308",
    "-1e308",
    "1e-45",
    "9223372036854775807",
    "-9223372036854775808",
    "0",
    "-1",
    "true",
    "false",
    "\"\"",
    "\"invalid\"",
    "[]",
    "{}",
    "[\"a\", 1, true]",
];

const CONFIG_KEYS: &[&str] = &[
    "schema_version",
    "general.activation",
    "general.typing",
    "general.drop_action",
    "general.palette_search",
    "general.terminal_command",
    "appearance.background_opacity",
    "appearance.corner_radius_scale",
    "appearance.interface_scale",
    "appearance.sidebar_width",
    "appearance.window_width",
    "appearance.window_height",
    "appearance.preview_width",
    "appearance.toolbar_order",
    "views.grid_icon_size",
    "views.list_icon_size",
    "views.miller_icon_size",
    "views.miller_column_width",
    "views.folder_size_limit",
    "views.sort_by",
    "views.group_by",
    "columns.name_width",
    "columns.type_width",
    "columns.order",
    "thumbnails.max_file_mib",
    "thumbnails.cache_mib",
    "chooser.grid_icon_size",
    "advanced.listing_workers",
    "advanced.recent_locations",
];

const STATE_KEYS: &[&str] = &[
    "schema_version",
    "sidebar_order",
    "sidebar_hidden",
    "recent_locations",
    "recent_commands",
    "last_chooser_folder",
    "recent_visits.\"file:///tmp/a\"",
    "recent_visits.\"sftp://u:p@h/x\"",
    "column_widths.name",
    "column_widths.size",
    "folder_views.\"file:///tmp\".miller_width",
    "folder_views.\"file:///tmp\".sort_by",
    "folder_views.\"file:///tmp\".group_by",
];

#[derive(Clone, Debug, Arbitrary)]
enum ByteEdit {
    #[arbitrary(weight = 3)]
    Truncate(u16),
    #[arbitrary(weight = 3)]
    Flip(u16, u8),
    #[arbitrary(weight = 2)]
    Delete(u16, u8),
    #[arbitrary(weight = 2)]
    Insert(u16, u8),
    #[arbitrary(weight = 1)]
    Splice(u16, u8),
}

impl ByteEdit {
    fn apply(&self, bytes: &mut Vec<u8>) {
        let len = bytes.len();
        let pos = |at: u16| usize::from(at) % len.max(1);
        match *self {
            Self::Truncate(at) => bytes.truncate(pos(at)),
            Self::Flip(at, val) => {
                if let Some(slot) = bytes.get_mut(pos(at)) {
                    *slot = val;
                }
            }
            Self::Delete(at, count) => {
                if !bytes.is_empty() {
                    let start = pos(at);
                    let end = bytes.len().min(start + usize::from(count).max(1));
                    bytes.drain(start..end);
                }
            }
            Self::Insert(at, val) => {
                if bytes.len() < 8192 {
                    let at = pos(at).min(bytes.len());
                    bytes.insert(at, val);
                }
            }
            Self::Splice(at, count) => {
                if !bytes.is_empty() && bytes.len() < 4096 {
                    let start = pos(at);
                    let end = bytes.len().min(start + usize::from(count).min(64));
                    let piece = bytes[start..end].to_vec();
                    bytes.splice(start..start, piece);
                }
            }
        }
    }
}

fn mutate(base: &[u8], edits: &[ByteEdit]) -> Vec<u8> {
    let mut bytes = base.to_vec();
    for edit in edits {
        edit.apply(&mut bytes);
    }
    bytes
}

fn unix_segment() -> Gen<Vec<u8>> {
    let edge = gens::vec(gens::usize_range(0..=UNIX_EDGE_BYTES.len() - 1), 1..=24).map(|picks| {
        picks
            .into_iter()
            .map(|i| UNIX_EDGE_BYTES[i])
            .filter(|&b| b != 0 && b != b'/')
            .collect::<Vec<u8>>()
    });
    let raw = gens::bytes_len(1..=48)
        .map(|bytes| bytes.into_iter().filter(|&b| b != 0 && b != b'/').collect());
    let long = gens::u8_range(1..=255).map(|b| {
        let b = if b == b'/' { b'a' } else { b };
        vec![b; MAX_UNIX_NAME]
    });
    gens::frequency([
        (5, edge),
        (3, raw),
        (1, long),
        (1, gens::constant(b"%2F%2f%00#? \n\r".to_vec())),
    ])
    .map(|mut seg| {
        if seg.is_empty() || seg == b"." || seg == b".." {
            seg = b"x".to_vec();
        }
        seg.truncate(MAX_UNIX_NAME);
        seg
    })
}

fn unix_abs_path() -> Gen<PathBuf> {
    gens::vec(unix_segment(), 0..=4).map(|segments| {
        let mut raw = vec![b'/'];
        for (i, seg) in segments.into_iter().enumerate() {
            if i > 0 {
                raw.push(b'/');
            }
            raw.extend_from_slice(&seg);
        }
        PathBuf::from(OsString::from_vec(raw))
    })
}

fn location_input() -> Gen<String> {
    let schemes = [
        "file://",
        "file://localhost",
        "file://other",
        "sftp://",
        "smb://",
        "ftp://",
        "archive://",
        "trash://",
        "recent://",
        "network://",
        "~/",
        "/",
        "",
    ];
    let structured = gens::tuple((
        gens::usize_range(0..=schemes.len() - 1),
        gens::string().max_len(80),
        gens::string().max_len(40),
    ))
    .map(move |(scheme, body, tail)| format!("{}{body}/{tail}", schemes[scheme]));
    let with_secret = gens::tuple((
        gens::constant_from(["sftp", "smb", "ftp", "davs"]),
        gens::alphanumeric().max_len(12),
        gens::alphanumeric().max_len(12),
        gens::string().max_len(40),
    ))
    .map(|(scheme, user, host, tail)| {
        let host = if host.is_empty() { "h".into() } else { host };
        format!("{scheme}://{user}:{SECRET_CANARY}@{host}/{tail}")
    });
    gens::frequency([
        (4, structured),
        (3, gens::string().max_len(128)),
        (2, with_secret),
        (
            1,
            gens::constant_from([
                "trash",
                "trash:",
                "trash:///",
                "recent",
                "recent:",
                "recent:///",
                "~",
                "",
                "   ",
                "archive:///tmp/a.zip!x/y",
                "file:///%00",
                "file:///%2f",
                "file:///%ZZ",
                "file:///a?b#c",
            ])
            .map(str::to_owned),
        ),
    ])
}

fn float_edge() -> Gen<f32> {
    gens::f32().allow_nan(true).allow_infinity(true)
}

fn gen_toml_snippet(keys: &'static [&'static str]) -> Gen<String> {
    gens::vec(
        gens::tuple((
            gens::usize_range(0..=keys.len() - 1),
            gens::usize_range(0..=TOML_EDGE_VALUES.len() - 1),
        )),
        1..=8,
    )
    .map(move |pairs| {
        pairs
            .into_iter()
            .map(|(k, v)| format!("{} = {}\n", keys[k], TOML_EDGE_VALUES[v]))
            .collect()
    })
}

fn gen_pane_def() -> Gen<PaneDef> {
    gens::tuple((
        gens::string().max_len(32),
        gens::option(gens::string().max_len(16)),
        gens::option(gens::string().max_len(16)),
        gens::option(gens::bool()),
        gens::option(gens::string().max_len(16)),
        gens::option(gens::bool()),
        gens::vec(gens::string().max_len(16), 0..=3),
        gens::tuple((
            gens::option(float_edge()),
            gens::option(gens::usize_range(0..=usize::MAX)),
        )),
    ))
    .map(
        |(
            location,
            view,
            sort,
            descending,
            group,
            show_hidden,
            selection,
            (scroll, miller_depth),
        )| PaneDef {
            location,
            view,
            sort,
            descending,
            group,
            show_hidden,
            selection,
            scroll,
            miller_depth,
        },
    )
}

fn gen_tab_def() -> Gen<TabDef> {
    gens::tuple((
        gens::vec(gen_pane_def(), 0..=4),
        gens::usize_range(0..=usize::MAX),
        gens::option(float_edge()),
    ))
    .map(|(panes, active_pane, split)| TabDef {
        panes,
        active_pane,
        split,
    })
}

fn gen_window_def() -> Gen<WindowDef> {
    gens::tuple((
        gens::option(gens::string().max_len(24)),
        gens::option(gens::tuple((float_edge(), float_edge())).map(|(w, h)| [w, h])),
        gens::vec(gen_tab_def(), 0..=4),
        gens::usize_range(0..=usize::MAX),
        gens::option(gens::bool()),
        gens::option(float_edge()),
        gens::option(gens::bool()),
        gens::option(float_edge()),
    ))
    .map(
        |(
            title,
            size,
            tabs,
            active_tab,
            show_sidebar,
            sidebar_width,
            show_preview,
            preview_width,
        )| WindowDef {
            title,
            size,
            tabs,
            active_tab,
            show_sidebar,
            sidebar_width,
            show_preview,
            preview_width,
        },
    )
}

fn safe_archive_segment() -> Gen<String> {
    gens::string()
        .max_len(24)
        .map(|s| s.replace(['/', '\0'], "_"))
        .map(|s| if s.is_empty() { "a".into() } else { s })
}

#[test]
fn file_uri_and_uri_to_path_round_trip_for_arbitrary_unix_paths() {
    let raw_uris = gens::frequency([
        (3, gens::string().max_len(128)),
        (
            2,
            gens::tuple((unix_abs_path(), gens::vec(ByteEdit::arbitrary(), 1..=3))).map(
                |(path, edits)| {
                    String::from_utf8_lossy(&mutate(file_uri(&path).as_bytes(), &edits))
                        .into_owned()
                },
            ),
        ),
    ]);
    property((unix_abs_path(), raw_uris), |_, (path, raw_uri)| {
        let uri = file_uri(&path);
        prop_assert!(uri.starts_with("file:///"), "{uri}");
        let back = uri_to_path(&uri);
        prop_assert_eq!(back.as_deref(), Some(path.as_path()), "uri={uri}");
        if let Some(parsed) = uri_to_path(&raw_uri) {
            prop_assert!(parsed.is_absolute(), "{raw_uri:?} -> {parsed:?}");
            prop_assert!(
                !parsed.as_os_str().as_encoded_bytes().contains(&0),
                "nul in {parsed:?}"
            );
        }
    })
    .id("fuzz-location-file-uri-roundtrip")
    .seed(SEED_LOCATION_URI)
    .runs(FAST_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn location_from_input_and_desktop_uri_never_panic_or_leak_passwords() {
    let archive_loc = gens::tuple((unix_abs_path(), gens::vec(safe_archive_segment(), 0..=4)))
        .map(|(source, inner)| Location::Archive(ArchiveLocation { source, inner }));
    property((location_input(), archive_loc), |_, (input, archive)| {
        let cwd = Path::new("/tmp");
        for loc in [
            Some(Location::from_input(&input, Some(cwd))),
            Some(Location::from_input(&input, None)),
            Location::from_desktop_uri(&input),
        ]
        .into_iter()
        .flatten()
        {
            let uri = loc.uri();
            let title = loc.title();
            let display = loc.display_path();
            let _ = loc.transfer_destination();
            let _ = loc.parent();
            let crumbs = loc.breadcrumbs();
            let json = serde_json::to_string(&loc).unwrap();
            if input.contains(SECRET_CANARY) && loc.is_remote() {
                prop_assert!(!uri.contains(SECRET_CANARY), "{uri}");
                prop_assert!(!title.contains(SECRET_CANARY), "{title}");
                prop_assert!(!display.contains(SECRET_CANARY), "{display}");
                prop_assert!(!json.contains(SECRET_CANARY), "{json}");
                for (label, crumb) in crumbs {
                    prop_assert!(!label.contains(SECRET_CANARY), "{label}");
                    prop_assert!(!crumb.uri().contains(SECRET_CANARY));
                }
            }
        }
        let round = Location::from_input(&archive.uri(), None);
        prop_assert_eq!(round, archive);
    })
    .id("fuzz-location-from-input")
    .seed(SEED_LOCATION_INPUT)
    .runs(FAST_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn config_loading_handles_damaged_extreme_and_arbitrary_toml() {
    let baseline = toml::to_string_pretty(&Config::default()).unwrap();
    let payload = gens::frequency([
        (
            3,
            gens::vec(ByteEdit::arbitrary(), 1..=4)
                .map(move |edits| mutate(baseline.as_bytes(), &edits)),
        ),
        (3, gen_toml_snippet(CONFIG_KEYS).map(String::into_bytes)),
        (2, gens::bytes_len(0..=256)),
    ]);
    property((payload, float_edge()), |_, (bytes, sys_scale)| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, &bytes).unwrap();
        let loaded = Config::load_from(&path);
        prop_assert_eq!(fs::read(&path).unwrap(), bytes);
        let scale = loaded.config.appearance.effective_scale(sys_scale);
        prop_assert!(scale.is_finite(), "scale={scale}");
        let (min, max) = INTERFACE_SCALE_LIMITS;
        prop_assert!((min..=max).contains(&scale), "scale={scale}");
        let _ = loaded.config.appearance.step_interface_scale(1);
        let _ = loaded.config.appearance.step_interface_scale(-1);
        let _ = loaded.config.appearance.step_interface_scale(0);
        let _ = loaded.config.list_icon_size();
        let _ = loaded.config.miller_icon_size();
        let _ = loaded.config.columns.visible_columns();
        let _ = loaded.config.sort();
        let _ = Config::validate(&path);
        if loaded.error.is_none() {
            let out = dir.path().join("saved.toml");
            loaded.config.save_to(&out).unwrap();
            let again = Config::load_from(&out);
            prop_assert!(again.error.is_none(), "{:?}", again.error);
        }
    })
    .id("fuzz-config-load-and-save")
    .seed(SEED_CONFIG)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn state_loading_handles_damaged_extreme_and_arbitrary_toml() {
    let mut seed_state = State::default();
    seed_state.remember_location(&Location::local("/tmp/demo"), 10);
    seed_state.set_folder_view(
        &Location::local("/tmp/demo"),
        FolderView {
            view_mode: "grid".into(),
            sort_by: SortKey::Modified,
            descending: true,
            group_by: GroupKey::Type,
            show_hidden: true,
            miller_width: 240.0,
        },
    );
    let baseline = toml::to_string_pretty(&seed_state).unwrap();
    let payload = gens::frequency([
        (
            3,
            gens::vec(ByteEdit::arbitrary(), 1..=4)
                .map(move |edits| mutate(baseline.as_bytes(), &edits)),
        ),
        (3, gen_toml_snippet(STATE_KEYS).map(String::into_bytes)),
        (2, gens::bytes_len(0..=256)),
    ]);
    property(payload, |_, bytes| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        fs::write(&path, &bytes).unwrap();
        let state = State::load_from(&path);
        let _ = state.recent_folders();
        let _ = state.recent_decoded(16);
        let out = dir.path().join("round.toml");
        state.save_to(&out).unwrap();
        let _ = State::load_from(&out);
    })
    .id("fuzz-state-load-and-save")
    .seed(SEED_STATE)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn session_handles_damaged_and_arbitrary_json_and_round_trips() {
    let baseline = serde_json::to_vec(&Session::running(vec![WindowDef::single("~/a")])).unwrap();
    let payload = gens::frequency([
        (
            3,
            gens::vec(ByteEdit::arbitrary(), 1..=4).map(move |edits| mutate(&baseline, &edits)),
        ),
        (2, gens::bytes_len(0..=256)),
    ]);
    property((payload, gen_window_def()), |_, (bytes, mut win)| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        fs::write(&path, &bytes).unwrap();
        if let Some(session) = Session::take_from(&path) {
            let _ = session.crashed();
            for window in session.windows {
                let norm = window.normalized();
                prop_assert!(!norm.tabs.is_empty());
            }
        }
        prop_assert!(!path.exists());

        win.size = None;
        win.sidebar_width = None;
        win.preview_width = None;
        for tab in &mut win.tabs {
            tab.split = None;
            for pane in &mut tab.panes {
                pane.scroll = None;
            }
        }
        let session = Session::finished(vec![win]);
        session.save_to(&path).unwrap();
        let back = Session::take_from(&path).unwrap();
        prop_assert_eq!(back, session);
        prop_assert!(!back.crashed());
    })
    .id("fuzz-session-take-and-roundtrip")
    .seed(SEED_SESSION)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn window_def_normalized_and_agent_parsers_are_total() {
    let raw_json = gens::frequency([
        (2, gens::string().max_len(128)),
        (
            2,
            gens::constant_from([
                "{}",
                r#"{"tabs":[],"active_tab":999999999}"#,
                r#"{"tabs":[{"panes":[],"active_pane":999999999}]}"#,
                r#"{"size":[1e309,-1e309]}"#,
                r#"{"tabs":[{"panes":[{"location":"","miller_depth":18446744073709551615}]}]}"#,
            ])
            .map(str::to_owned),
        ),
    ]);
    property(
        (gen_window_def(), raw_json, gens::string().max_len(32)),
        |_, (def, json, text)| {
            let norm = def.normalized();
            prop_assert!(!norm.tabs.is_empty());
            prop_assert!(norm.active_tab < norm.tabs.len());
            for tab in &norm.tabs {
                prop_assert!(!tab.panes.is_empty());
                prop_assert!(tab.active_pane < tab.panes.len());
            }
            let again = norm.clone().normalized();
            prop_assert_eq!(again.tabs.len(), norm.tabs.len());
            prop_assert_eq!(again.active_tab, norm.active_tab);

            if let Ok(parsed) = serde_json::from_str::<WindowDef>(&json) {
                let parsed = parsed.normalized();
                prop_assert!(!parsed.tabs.is_empty());
                prop_assert!(parsed.active_tab < parsed.tabs.len());
                for tab in &parsed.tabs {
                    prop_assert!(!tab.panes.is_empty());
                    prop_assert!(tab.active_pane < tab.panes.len());
                }
            }
            let _ = parse_view(&text);
            let _ = parse_sort(&text);
            let _ = parse_group(&text);
        },
    )
    .id("fuzz-agent-window-def")
    .seed(SEED_WINDOW_DEF)
    .runs(FAST_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn ipc_messages_handle_arbitrary_bytes_and_round_trip() {
    let valid_req = serde_json::to_vec(&Request::new(
        7,
        "list",
        serde_json::json!({"window": 1, "path": "/tmp"}),
    ))
    .unwrap();
    let payload = gens::frequency([
        (
            3,
            gens::vec(ByteEdit::arbitrary(), 1..=4).map(move |edits| mutate(&valid_req, &edits)),
        ),
        (2, gens::bytes_len(0..=256)),
    ]);
    property(
        (
            payload,
            u64::arbitrary(),
            gens::string().max_len(32),
            gens::bool(),
            gens::string().max_len(64),
        ),
        |_, (raw, id, method, ok, message)| {
            let _ = serde_json::from_slice::<Request>(&raw);
            let _ = serde_json::from_slice::<Response>(&raw);
            let _ = serde_json::from_slice::<ipc::Target>(&raw);

            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.set_write_timeout(Some(IPC_TIMEOUT)).unwrap();
            rx.set_read_timeout(Some(IPC_TIMEOUT)).unwrap();
            let mut framed = raw.clone();
            framed.push(b'\n');
            let _ = tx.write_all(&framed);
            drop(tx);
            let _ = ipc::read_line(&rx);

            let req = Request::new(id, method.clone(), serde_json::json!({"msg": message}));
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.set_write_timeout(Some(IPC_TIMEOUT)).unwrap();
            rx.set_read_timeout(Some(IPC_TIMEOUT)).unwrap();
            ipc::write_line(&mut tx, &req).unwrap();
            let back = ipc::read_line(&rx).unwrap();
            prop_assert_eq!(back.id, id);
            prop_assert_eq!(back.method, method);
            prop_assert_eq!(back.params, req.params);

            let resp = if ok {
                Response::ok(id, serde_json::json!({"v": id}))
            } else {
                Response::err(id, message.clone())
            };
            let encoded = serde_json::to_string(&resp).unwrap();
            let decoded: Response = serde_json::from_str(&encoded).unwrap();
            prop_assert_eq!(decoded.id, id);
            prop_assert_eq!(decoded.ok, ok);
            prop_assert_eq!(decoded.error, resp.error);
        },
    )
    .id("fuzz-ipc-messages")
    .seed(SEED_IPC)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn xdg_bookmarks_handle_damaged_inputs_and_round_trip() {
    let valid_uri = gens::one_of([
        unix_abs_path().map(|p| file_uri(&p)),
        gens::alphanumeric()
            .min_len(1)
            .max_len(16)
            .map(|host| format!("sftp://user@{host}/dir")),
    ]);
    let valid_label = gens::ascii_printable()
        .min_len(1)
        .max_len(24)
        .map(|s| s.trim().to_owned())
        .map(|s| if s.is_empty() { "label".into() } else { s });
    let bookmark_list = gens::vec(
        gens::tuple((valid_uri, valid_label)).map(|(uri, label)| Bookmark { uri, label }),
        0..=8,
    );
    let raw_bytes = gens::frequency([
        (2, gens::bytes_len(0..=256)),
        (
            2,
            gens::vec(ByteEdit::arbitrary(), 1..=3).map(|edits| {
                mutate(
                    format!(
                        "file:///tmp/a My Label\nsftp://u:{SECRET_CANARY}@host/dir\ntrash:///\n"
                    )
                    .as_bytes(),
                    &edits,
                )
            }),
        ),
    ]);
    property((bookmark_list, raw_bytes), |_, (items, raw)| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        xdg::write_bookmarks_to(&path, &items).unwrap();
        let back = xdg::read_bookmarks_from(&path);
        prop_assert_eq!(back, items);
        for item in &back {
            let _ = xdg::location_for_bookmark(item);
        }

        fs::write(&path, &raw).unwrap();
        let parsed = xdg::read_bookmarks_from(&path);
        for item in &parsed {
            prop_assert!(!item.uri.is_empty());
            prop_assert!(!item.uri.starts_with("trash://"));
            let _ = xdg::location_for_bookmark(item);
        }
    })
    .id("fuzz-xdg-bookmarks")
    .seed(SEED_BOOKMARKS)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn xdg_scripts_filters_entries_safely() {
    let entry_spec = gens::tuple((
        gens::vec(gens::usize_range(0..=UNIX_EDGE_BYTES.len() - 1), 1..=12),
        gens::u8_range(0..=4),
        gens::bool(),
    ));
    property(gens::vec(entry_spec, 0..=80), |_, specs| {
        let scripts_dir = xdg::scripts_dir();
        let _ = fs::remove_dir_all(&scripts_dir);
        fs::create_dir_all(&scripts_dir).unwrap();
        for (idx, (bytes, kind, exec)) in specs.into_iter().enumerate() {
            let mut raw: Vec<u8> = bytes
                .into_iter()
                .map(|i| UNIX_EDGE_BYTES[i])
                .filter(|&b| b != 0 && b != b'/')
                .collect();
            if raw.is_empty() || raw == b"." || raw == b".." {
                raw = format!("s{idx}").into_bytes();
            }
            if kind == 1 {
                raw.extend_from_slice(b".desktop");
            }
            if kind == 2 && !raw.starts_with(b".") {
                raw.insert(0, b'.');
            }
            let path = scripts_dir.join(OsString::from_vec(raw));
            if path.symlink_metadata().is_ok() {
                continue;
            }
            match kind {
                3 => {
                    let _ = fs::create_dir(&path);
                }
                4 => {
                    let _ = symlink("/nonexistent/target", &path);
                }
                _ => {
                    if fs::write(&path, "#!/bin/sh\n").is_ok() {
                        let mode = if exec { 0o755 } else { 0o644 };
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                    }
                }
            }
        }
        let found = xdg::scripts();
        prop_assert!(found.len() <= 64);
        for pair in found.windows(2) {
            prop_assert!(pair[0].name <= pair[1].name);
        }
        for script in &found {
            prop_assert!(!script.name.starts_with('.'));
            prop_assert!(!script.name.ends_with(".desktop"));
        }
        let _ = fs::remove_dir_all(&scripts_dir);
    })
    .id("fuzz-xdg-scripts")
    .seed(SEED_SCRIPTS)
    .runs(40)
    .failure_dir("none")
    .check();
}

#[test]
fn journal_reads_damaged_and_arbitrary_records_without_panic() {
    let dir = tempfile::tempdir().unwrap();
    let sample_dir = dir.path().join("sample");
    let task = Task::Copy {
        paths: vec![dir.path().join("a")],
        dest: dir.path().join("b"),
    };
    let sample = Journal::begin_in(&sample_dir, &task).unwrap();
    sample.queued().unwrap();
    sample.done(&dir.path().join("a")).unwrap();
    sample.flushed().unwrap();
    sample.leave();
    let sample_path = fs::read_dir(&sample_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let baseline = fs::read(&sample_path).unwrap();

    let payload = gens::frequency([
        (
            3,
            gens::vec(ByteEdit::arbitrary(), 1..=4)
                .map(move |edits| mutate(&baseline, &edits)),
        ),
        (2, gens::bytes_len(0..=384)),
        (
            1,
            gens::constant_from([
                "{\"version\":999,\"boot\":\"\",\"started\":0}\n",
                "{\"version\":3,\"boot\":\"\",\"started\":18446744073709551615,\"order\":0}\n{\"Detached\":-1}\n",
                "{\"version\":3,\"boot\":\"\",\"started\":0}\n{\"Detached\":0}\n",
                "{}\n{}\n",
                "\n\n\n",
            ])
            .map(|s| s.as_bytes().to_vec()),
        ),
    ]);
    property(payload, |_, bytes| {
        let case = tempfile::tempdir().unwrap();
        let records = case.path().join("records");
        fs::create_dir(&records).unwrap();
        let record_path = records.join("case.jsonl");
        fs::write(&record_path, &bytes).unwrap();

        let running = journal::running_in(&records);
        prop_assert!(running.is_empty());
        let unfinished = journal::unfinished_in(&records);
        for record in unfinished {
            let _ = record.finished();
            record.forget();
        }
    })
    .id("fuzz-journal-records")
    .seed(SEED_JOURNAL)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn trash_round_trips_arbitrary_unix_filenames() {
    let dir_name = unix_segment().map(|mut seg| {
        if seg.len() > 180 {
            seg.truncate(180);
        }
        seg
    });
    property(
        (dir_name, gens::bytes_len(0..=64), gens::bool()),
        |_, (name, content, is_dir)| {
            let dir = tempfile::tempdir().unwrap();
            let trash_root = dir.path().join("Trash");
            fs::create_dir_all(trash_root.join("files")).unwrap();
            fs::create_dir_all(trash_root.join("info")).unwrap();
            let folder = dir.path().join("work");
            fs::create_dir(&folder).unwrap();
            let target = folder.join(OsString::from_vec(name));
            if is_dir {
                fs::create_dir(&target).unwrap();
                fs::write(target.join("inner"), &content).unwrap();
            } else {
                fs::write(&target, &content).unwrap();
            }

            let item = trash::trash_one_at(&target, &trash_root).unwrap();
            prop_assert!(target.symlink_metadata().is_err());
            prop_assert!(item.trashed_path.symlink_metadata().is_ok());
            prop_assert!(item.info_path.symlink_metadata().is_ok());

            let restored = trash::restore(&[item]).unwrap();
            prop_assert_eq!(restored, 1);
            if is_dir {
                prop_assert_eq!(fs::read(target.join("inner")).unwrap(), content);
            } else {
                prop_assert_eq!(fs::read(&target).unwrap(), content);
            }
        },
    )
    .id("fuzz-trash-unix-filename-roundtrip")
    .seed(SEED_TRASH_ROUNDTRIP)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn state_round_trips_valid_entries_without_passwords() {
    let visits = gens::vec(
        gens::tuple((
            unix_abs_path().map(|p| file_uri(&p)),
            gens::u64_range(0..=4_102_444_800),
        )),
        0..=5,
    );
    property(visits, |_, visits| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut map = BTreeMap::new();
        let mut locs = Vec::new();
        for (uri, ts) in visits {
            if let std::collections::btree_map::Entry::Vacant(slot) = map.entry(uri.clone()) {
                locs.push(uri);
                slot.insert(ts);
            }
        }
        let state = State {
            recent_locations: locs,
            recent_visits: map,
            ..State::default()
        };
        state.save_to(&path).unwrap();
        let loaded = State::load_from(&path);
        prop_assert_eq!(loaded.recent_locations, state.recent_locations);
        prop_assert_eq!(loaded.recent_visits, state.recent_visits);
    })
    .id("fuzz-state-valid-roundtrip")
    .seed(SEED_STATE ^ 1)
    .runs(IO_RUNS)
    .failure_dir("none")
    .check();
}
