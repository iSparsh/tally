use super::*;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tally_core::location::ArchiveLocation;
use tally_core::thumbnails::MediaInfo;

use crate::services::{Event, Services};
use crate::state::GlanceContent;

const SHOW_RUNS: usize = 8;
const SHOW_ACTS: usize = 12;
const SETTLE_LIMIT: Duration = Duration::from_secs(6);
const SHOW_PLACES: [&str; 15] = [
    "~",
    "/",
    "trash:///",
    "recent:///",
    "~/odd",
    "~/broken",
    "~/good",
    "~/many",
    "~/locked",
    "~/loop",
    "~/deep/a/b/c/d/e/f",
    "~/missing",
    "~/odd/plain.txt",
    "~/good/pack.tar.gz",
    "archive:///tmp/cell/home/good/pack.tar.gz!inner",
];
const SHOW_COMMANDS: [&str; 24] = [
    "refresh",
    "back",
    "forward",
    "up",
    "home",
    "new-tab",
    "close-tab",
    "next-tab",
    "previous-tab",
    "split",
    "close-pane",
    "switch-pane",
    "glance",
    "grid",
    "list",
    "miller",
    "preview",
    "hidden",
    "select-all",
    "invert-selection",
    "clear-selection",
    "zoom-in",
    "zoom-out",
    "sidebar",
];
const WORK_RUNS: usize = 6;
const WORK_LIMIT: Duration = Duration::from_secs(3);
const WORK_SETTLE: Duration = Duration::from_millis(60);
const ARCHIVE_RUNS: usize = 8;
const ARCHIVE_WAIT: Duration = Duration::from_secs(5);
const ARCHIVE_MEMBER: &str = "wide.bin";
const WIDE_BYTES: usize = 256 * 1024;
const IPC_RUNS: usize = 8;
const IPC_WAIT: Duration = Duration::from_secs(5);
const MEDIA_RUNS: usize = 8;
const MEDIA_WAIT: Duration = Duration::from_secs(5);
const STATE_RUNS: usize = 5;
const STATE_PLACES: [&str; 4] = ["~/odd", "~/good", "~/broken", "~/many"];
const PREVIEW_ROUNDS: usize = 120;
const PREVIEW_WARMUP: usize = 12;
const IDLE_WAIT: Duration = Duration::from_millis(700);
const HANDLES_SLACK: usize = 8;
const WATCH_RUNS: usize = 4;
const WATCH_WAIT: Duration = Duration::from_secs(5);
const GARBAGE: [&[u8]; 7] = [
    b"not json\n",
    b"{\n",
    b"[]\n",
    b"null\n",
    b"\n",
    b"\xff\xfe\n",
    b"{} trailing\n",
];

const SHOWING_NAME: &str =
    "fuzz::showing::a_window_under_random_use_settles_every_pane_to_content_or_error";
const WORK_NAME: &str = "fuzz::showing::answers_after_a_window_closes_leave_nothing_queued";
const ARCHIVE_NAME: &str =
    "fuzz::showing::two_windows_opening_the_same_archived_member_both_get_an_answer";
const IPC_NAME: &str = "fuzz::showing::every_socket_message_gets_one_reply_and_the_server_stays_up";
const MEDIA_NAME: &str = "fuzz::showing::a_named_pipe_and_damaged_media_never_hang_the_preview";
const STATE_NAME: &str = "fuzz::showing::saved_state_and_settings_load_back_after_navigation";
const PREVIEW_NAME: &str =
    "fuzz::showing::opening_and_closing_previews_repeatedly_keeps_handles_bounded";
const WATCH_NAME: &str = "fuzz::showing::external_changes_reach_an_open_folder";

static SEAL_GATE: Mutex<()> = Mutex::new(());

fn sealed(name: &str) -> bool {
    let _gate = SEAL_GATE.lock().unwrap_or_else(|held| held.into_inner());
    seal(name)
}

fn begin() {
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
}

fn no_panics(what: &str) {
    let panics = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|held| held.into_inner()));
    prop_assert!(panics.is_empty(), "{what}: {}", panics.join("\n"));
}

fn settle(app: &mut App, limit: Duration) -> bool {
    let started = Instant::now();
    let mut frame: usize = 0;
    loop {
        app.frame(*pick(&FRAMES, frame));
        frame += 1;
        let ready = app
            .rt
            .state
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .all(|pane| {
                !pane.loading
                    && !pane.filling()
                    && (pane.view != tally_core::config::ViewMode::Miller
                        || pane.miller.iter().all(|column| !column.loading))
                    && pane.search.as_ref().is_none_or(|search| search.done)
            });
        if ready {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum ShowingAct {
    #[arbitrary(weight = 5)]
    Go(u8),
    #[arbitrary(weight = 4)]
    Click(u16),
    #[arbitrary(weight = 2)]
    Double(u16),
    #[arbitrary(weight = 3)]
    Key(u8),
    #[arbitrary(weight = 3)]
    Run(u8),
    #[arbitrary(weight = 3)]
    Glance,
    #[arbitrary(weight = 2)]
    Step(i8),
    #[arbitrary(weight = 2)]
    Close,
    #[arbitrary(weight = 2)]
    Preview,
    #[arbitrary(weight = 2)]
    Resize(u8, bool),
    #[arbitrary(weight = 2)]
    Restore(u8, u8, i8),
    #[arbitrary(weight = 2)]
    Wait(u8),
    #[arbitrary(weight = 1)]
    Disturb(u8, u8),
}

impl ShowingAct {
    fn perform(&self, app: &mut App) {
        match *self {
            Self::Go(place) => {
                app.command("navigate", json!({ "path": *pick(&SHOW_PLACES, place) }))
            }
            Self::Click(at) => app.act(&Act::Click(at)),
            Self::Double(at) => app.act(&Act::Double(at)),
            Self::Key(key) => app.act(&Act::Press(key, 0)),
            Self::Run(command) => app.command(pick(&SHOW_COMMANDS, command), Value::Null),
            Self::Glance => {
                if app.rt.state.pane().cursor.is_some() {
                    crate::actions::open_glance(&mut app.rt.state);
                }
            }
            Self::Step(delta) => crate::glance::step_to(&mut app.rt.state, isize::from(delta)),
            Self::Close => {
                app.rt.state.glance = None;
            }
            Self::Preview => crate::actions::toggle_preview(&mut app.rt.state),
            Self::Resize(size, sharp) => app.act(&Act::Resize(size, sharp)),
            Self::Restore(place, view, far) => app.act(&Act::Restore(place, view, far)),
            Self::Wait(how) => app.act(&Act::Wait(how)),
            Self::Disturb(how, name) => app.act(&Act::Disturb(how, name)),
        }
    }
}

fn showing_property() {
    property(
        (
            gens::bool(),
            gens::vec(ShowingAct::arbitrary(), 1..=SHOW_ACTS),
        ),
        |cx, (dark, acts)| {
            furnish();
            no_panics("before");
            let services = Services::global();
            *services.state.lock() = tally_core::state::State::default();
            *services.config.write() = Arc::new(tally_core::config::Config::default());
            let mut app = App::new(dark, None, 0);
            app.check("start");
            cx.collect(if dark { "dark" } else { "light" });
            for (at, act) in acts.iter().enumerate() {
                act.perform(&mut app);
                app.frame(*pick(&FRAMES, at));
                app.frame(FRAMES[1]);
                app.check(&format!("step {at} {act:?}"));
                no_panics(&format!("step {at} {act:?}"));
                if app.rt.quitted() {
                    break;
                }
            }
            if !app.rt.quitted() {
                let mut settled = settle(&mut app, SETTLE_LIMIT);
                let mut cancelled = false;
                if !settled {
                    app.rt.update(|s, _| {
                        let ids: Vec<u64> = s
                            .tabs
                            .iter()
                            .flat_map(|tab| &tab.panes)
                            .filter(|pane| pane.search.is_some())
                            .map(|pane| pane.id)
                            .collect();
                        for id in ids {
                            cancelled = true;
                            s.services.cancel_search(id);
                            if let Some(pane) = s.find_pane_mut(id) {
                                pane.clear_search_state();
                                pane.filter = None;
                            }
                        }
                    });
                    if cancelled {
                        settled = settle(&mut app, SETTLE_LIMIT);
                    }
                }
                let stuck: Vec<_> = app
                    .rt
                    .state
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .map(|pane| {
                        (
                            pane.id,
                            pane.loading,
                            pane.filling(),
                            pane.error.clone(),
                            pane.view,
                            pane.miller
                                .iter()
                                .map(|column| column.loading)
                                .collect::<Vec<_>>(),
                            pane.search
                                .as_ref()
                                .map(|search| (search.loading, search.done)),
                        )
                    })
                    .collect();
                prop_assert!(settled, "panes never stopped loading: {stuck:?}");
                app.check("settled");
                cx.collect(if cancelled {
                    "cancelled-search"
                } else {
                    "settled"
                });
            }
            no_panics("end");
        },
    )
    .id(SHOWING_NAME)
    .runs(SHOW_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn a_window_under_random_use_settles_every_pane_to_content_or_error() {
    if !sealed(SHOWING_NAME) {
        return;
    }
    begin();
    showing_property();
}

#[derive(Clone, Debug, Arbitrary)]
enum WorkReq {
    #[arbitrary(weight = 3)]
    Text,
    #[arbitrary(weight = 2)]
    Picture,
    #[arbitrary(weight = 3)]
    Thumb,
    #[arbitrary(weight = 3)]
    FolderSize,
    #[arbitrary(weight = 2)]
    Media,
    #[arbitrary(weight = 2)]
    Member,
    #[arbitrary(weight = 2)]
    Offload,
}

fn work_property() {
    property(gens::vec(WorkReq::arbitrary(), 1..=8), |cx, requests| {
        furnish();
        no_panics("before");
        let app = App::new(true, None, 0);
        let window = app.rt.state.id;
        let pane = app.rt.state.pane().id;
        let services = app.rt.state.services.clone();
        let mut offload: Option<Arc<AtomicBool>> = None;
        for request in &requests {
            match request {
                WorkReq::Text => {
                    let reader = services.clone();
                    services.offload(
                        window,
                        move || reader.read_text(&home().join("good/notes.txt"), 4096),
                        |_, _, read| assert!(read.is_ok()),
                    );
                }
                WorkReq::Picture => {
                    let reader = services.clone();
                    services.offload(
                        window,
                        move || reader.read_picture(&home().join("good/photo.png"), 256),
                        |_, _, read| assert!(read.is_ok()),
                    );
                }
                WorkReq::Thumb => {
                    let path = home().join("good/photo.png");
                    let stamp = std::fs::metadata(&path)
                        .map(|meta| (meta.len(), meta.modified().ok()))
                        .unwrap_or((0, None));
                    let settings = services.config().thumbnails.clone();
                    services.request_thumbnail(window, path, false, &settings, stamp);
                }
                WorkReq::FolderSize => {
                    services.request_folder_size(window, pane, home().join("many"), 0)
                }
                WorkReq::Media => {
                    services.request_media_info(window, home().join("good/photo.png"))
                }
                WorkReq::Member => services.request_member(
                    window,
                    ArchiveLocation {
                        source: home().join("good/pack.tar.gz"),
                        inner: Vec::new(),
                    },
                    "top.txt".into(),
                    None,
                ),
                WorkReq::Offload => {
                    let done = Arc::new(AtomicBool::new(false));
                    let flag = done.clone();
                    services.offload(
                        window,
                        move || {
                            std::thread::sleep(Duration::from_millis(15));
                            flag.store(true, Ordering::Release);
                        },
                        |_, _, _| {},
                    );
                    offload = Some(done);
                }
            }
        }
        services.wake();
        drop(app);
        services.push(
            window,
            Event::FolderSize {
                path: home().join("good/folder"),
                found: tally_core::entry::Measured::whole(1, 1),
            },
        );
        services.push(
            window,
            Event::Media {
                path: home().join("good/photo.png"),
                info: MediaInfo::default(),
            },
        );
        services.push(
            window,
            Event::Member {
                location: tally_core::location::ArchiveLocation {
                    source: PathBuf::from("/pack.zip"),
                    inner: Vec::new(),
                },
                name: "a.txt".into(),
                result: Err("late".into()),
            },
        );
        let deadline = Instant::now() + WORK_LIMIT;
        while Instant::now() < deadline
            && (services.pending_jobs() > 0
                || offload
                    .as_ref()
                    .is_some_and(|done| !done.load(Ordering::Acquire)))
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(WORK_SETTLE);
        cx.collect(match requests.len() {
            1..=3 => "few",
            4..=5 => "some",
            _ => "many",
        });
        prop_assert!(
            !services.inbox_open(window),
            "late answers were queued for a closed window"
        );
        prop_assert!(
            !services.is_dirty(window),
            "a closed window stayed marked dirty"
        );
        prop_assert!(
            !services.is_visited(pane),
            "folder size work stayed registered for a closed window"
        );
        no_panics("after");
        tally_core::archive::cleanup_temp();
    })
    .id(WORK_NAME)
    .runs(WORK_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn answers_after_a_window_closes_leave_nothing_queued() {
    if !sealed(WORK_NAME) {
        return;
    }
    begin();
    work_property();
}

fn wide_archive(path: &std::path::Path) {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(WIDE_BYTES as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(
        &mut header,
        ARCHIVE_MEMBER,
        std::io::repeat(0).take(WIDE_BYTES as u64),
    )
    .unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn archive_property() {
    furnish();
    wide_archive(&home().join("good/wide.tar.gz"));
    let services = Services::global();
    property((gens::bool(), u8::arbitrary()), |cx, (swap, _)| {
        let source = home().join("good/wide.tar.gz");
        let first = services.registry.next_id();
        let second = services.registry.next_id();
        for id in [first, second] {
            services.attach(id, Arc::new(|| {}));
        }
        let archive = ArchiveLocation {
            source: source.clone(),
            inner: Vec::new(),
        };
        for id in if swap {
            [second, first]
        } else {
            [first, second]
        } {
            services.request_member(id, archive.clone(), ARCHIVE_MEMBER.into(), None);
        }
        let deadline = Instant::now() + ARCHIVE_WAIT;
        let mut answers: [Option<Result<std::path::PathBuf, String>>; 2] = [None, None];
        loop {
            for (at, id) in [first, second].into_iter().enumerate() {
                for event in services.drain(id) {
                    if let Event::Member { result, .. } = event {
                        prop_assert!(answers[at].is_none(), "one window got two answers");
                        answers[at] = Some(result);
                    }
                }
            }
            if answers.iter().all(Option::is_some) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let both = answers.iter().all(Option::is_some);
        for (at, answer) in answers.into_iter().enumerate() {
            let answer = answer.unwrap_or_else(|| panic!("window {at} got no answer"));
            let path = answer.expect("archived member did not open");
            let bytes = std::fs::read(&path).unwrap();
            prop_assert_eq!(bytes.len(), WIDE_BYTES, "wrong member bytes");
            cx.collect(if swap { "swapped" } else { "ordered" });
        }
        cx.collect(if both { "both" } else { "missing" });
        for id in [first, second] {
            services.detach(id);
        }
        tally_core::archive::cleanup_temp();
        no_panics("archive");
    })
    .id(ARCHIVE_NAME)
    .runs(ARCHIVE_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn two_windows_opening_the_same_archived_member_both_get_an_answer() {
    if !sealed(ARCHIVE_NAME) {
        return;
    }
    begin();
    archive_property();
}

#[derive(Clone, Debug, Arbitrary)]
enum Wire {
    #[arbitrary(weight = 3)]
    Ping(u64),
    #[arbitrary(weight = 2)]
    Unknown(u64, u8),
    #[arbitrary(weight = 2)]
    FocusMissing(u64),
    #[arbitrary(weight = 2)]
    Garbage(u8),
    #[arbitrary(weight = 1)]
    NoNewline(u64),
}

fn exchange(request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(tally_core::ipc::socket_path()).unwrap();
    stream.set_read_timeout(Some(IPC_WAIT)).unwrap();
    stream.set_write_timeout(Some(IPC_WAIT)).unwrap();
    stream.write_all(request).unwrap();
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut reply = Vec::new();
    let _ = BufReader::new(stream).read_until(b'\n', &mut reply);
    reply
}

fn ipc_reply(raw: &[u8]) -> tally_core::ipc::Response {
    let reply = exchange(raw);
    prop_assert!(!reply.is_empty(), "the socket closed without a reply");
    serde_json::from_slice(&reply).unwrap_or_else(|error| {
        panic!(
            "reply was not JSON ({error}): {:?}",
            String::from_utf8_lossy(&reply)
        )
    })
}

fn wire_property() {
    services_ready();
    property(gens::vec(Wire::arbitrary(), 1..=8), |cx, wires| {
        for wire in wires {
            let response = match wire {
                Wire::Ping(id) => {
                    let request = tally_core::ipc::Request::new(id, "ping", Value::Null);
                    let raw = format!("{}\n", serde_json::to_string(&request).unwrap());
                    let response = ipc_reply(raw.as_bytes());
                    prop_assert!(response.ok, "ping failed: {:?}", response.error);
                    prop_assert_eq!(response.id, id, "ping reply id");
                    prop_assert!(
                        response
                            .result
                            .as_ref()
                            .and_then(|v| v.get("tally"))
                            .is_some(),
                        "ping reply has no version"
                    );
                    "ping"
                }
                Wire::Unknown(id, method) => {
                    let name = format!("unknown-{method}");
                    let request = tally_core::ipc::Request::new(id, &name, Value::Null);
                    let raw = format!("{}\n", serde_json::to_string(&request).unwrap());
                    let response = ipc_reply(raw.as_bytes());
                    prop_assert!(!response.ok, "unknown method succeeded");
                    prop_assert_eq!(response.id, id, "unknown reply id");
                    prop_assert!(
                        response
                            .error
                            .as_deref()
                            .is_some_and(|e| e.contains("unknown method")),
                        "unknown method error: {:?}",
                        response.error
                    );
                    "unknown-method"
                }
                Wire::FocusMissing(id) => {
                    let request = tally_core::ipc::Request::new(
                        id,
                        "window.focus",
                        json!({ "window": u64::MAX }),
                    );
                    let raw = format!("{}\n", serde_json::to_string(&request).unwrap());
                    let response = ipc_reply(raw.as_bytes());
                    prop_assert!(!response.ok, "focusing a missing window succeeded");
                    prop_assert_eq!(response.id, id, "focus reply id");
                    prop_assert!(
                        response
                            .error
                            .as_deref()
                            .is_some_and(|e| e.contains("no such window")),
                        "missing window error: {:?}",
                        response.error
                    );
                    "missing-window"
                }
                Wire::Garbage(which) => {
                    let raw = *pick(&GARBAGE, which);
                    let response = ipc_reply(raw);
                    prop_assert!(!response.ok, "garbage was accepted");
                    prop_assert_eq!(response.id, 0, "garbage reply id");
                    "garbage"
                }
                Wire::NoNewline(id) => {
                    let request = tally_core::ipc::Request::new(id, "ping", Value::Null);
                    let raw = serde_json::to_string(&request).unwrap();
                    let response = ipc_reply(raw.as_bytes());
                    prop_assert!(response.ok, "unterminated ping failed");
                    prop_assert_eq!(response.id, id, "unterminated ping id");
                    "no-newline"
                }
            };
            cx.collect(response);
        }
        let request = tally_core::ipc::Request::new(1, "ping", Value::Null);
        let raw = format!("{}\n", serde_json::to_string(&request).unwrap());
        let response = ipc_reply(raw.as_bytes());
        prop_assert!(response.ok, "the server stopped answering after bad input");
        no_panics("socket");
    })
    .id(IPC_NAME)
    .runs(IPC_RUNS)
    .failure_dir("none")
    .check();
}

fn services_ready() {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let ping = tally_core::ipc::Request::new(1, "ping", Value::Null);
        if tally_core::ipc::send_request(&ping, Duration::from_millis(200)).is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "ipc socket did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn every_socket_message_gets_one_reply_and_the_server_stays_up() {
    if !sealed(IPC_NAME) {
        return;
    }
    begin();
    furnish();
    let app = App::new(true, None, 0);
    services_ready();
    wire_property();
    drop(app);
}

fn media_property(app: &mut App) {
    let pipes = 2;
    property(gens::usize_range(0..=BROKEN.len() + pipes), |cx, choice| {
        let (folder, name) = if choice == 0 {
            (home().join("odd"), std::ffi::OsString::from("pipe"))
        } else if choice <= BROKEN.len() {
            (
                home().join("broken"),
                std::ffi::OsString::from(BROKEN[choice - 1]),
            )
        } else if choice == BROKEN.len() + 1 {
            (home().join("broken"), std::ffi::OsString::from("pipe.png"))
        } else {
            (home().join("broken"), std::ffi::OsString::from("pipe.mp3"))
        };
        let target = folder.join(name);
        let started = Instant::now();
        app.rt
            .update(|s, _| s.navigate(Location::local(folder.clone())));
        let settled = settle(app, MEDIA_WAIT);
        prop_assert!(settled, "folder did not settle before showing {target:?}");
        prop_assert!(
            app.rt.state.pane().entries.find(&target).is_some(),
            "fixture missing: {target:?}"
        );
        app.rt.state.pane_mut().select_only(target.clone());
        crate::actions::open_glance(&mut app.rt.state);
        let deadline = Instant::now() + MEDIA_WAIT;
        while app.rt.state.glance.is_none() && Instant::now() < deadline {
            app.frame(FRAMES[1]);
            std::thread::sleep(Duration::from_millis(2));
        }
        prop_assert!(
            app.rt.state.glance.is_some(),
            "preview never opened: {target:?}"
        );
        if choice == 0 || choice > BROKEN.len() {
            let deadline = Instant::now() + MEDIA_WAIT;
            while Instant::now() < deadline {
                let ready = app
                    .rt
                    .state
                    .glance
                    .as_ref()
                    .is_some_and(|glance| !matches!(glance.content, GlanceContent::Loading));
                if ready {
                    break;
                }
                app.frame(FRAMES[1]);
                std::thread::sleep(Duration::from_millis(2));
            }
            prop_assert!(
                app.rt
                    .state
                    .glance
                    .as_ref()
                    .is_some_and(|glance| { matches!(glance.content, GlanceContent::Error(_)) }),
                "a pipe preview stayed loading: {target:?}"
            );
        } else {
            for _ in 0..12 {
                app.frame(FRAMES[1]);
                if app.rt.quitted() {
                    break;
                }
            }
        }
        app.check("media");
        prop_assert!(
            app.rt
                .state
                .glance
                .as_ref()
                .is_some_and(|glance| glance.entry.path() == target),
            "preview changed to another file"
        );
        prop_assert!(
            started.elapsed() < MEDIA_WAIT,
            "preview of {target:?} blocked for {:?}",
            started.elapsed()
        );
        app.rt.state.glance = None;
        app.frame(FRAMES[1]);
        no_panics("media");
        cx.collect(if choice == 0 { "pipe" } else { "broken" });
    })
    .id(MEDIA_NAME)
    .runs(MEDIA_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn a_named_pipe_and_damaged_media_never_hang_the_preview() {
    if !sealed(MEDIA_NAME) {
        return;
    }
    begin();
    furnish();
    let _ = std::process::Command::new("mkfifo")
        .arg(home().join("broken/pipe.png"))
        .status();
    let _ = std::process::Command::new("mkfifo")
        .arg(home().join("broken/pipe.mp3"))
        .status();
    let mut app = App::new(true, None, 0);
    app.frame(FRAMES[1]);
    media_property(&mut app);
}

fn state_property(app: &mut App) {
    let services = app.rt.state.services.clone();
    property(gens::vec(gens::usize_range(0..=3), 1..=6), |cx, places| {
        furnish();
        *services.state.lock() = tally_core::state::State::default();
        let mut last = Location::home().uri();
        let count = places.len();
        for place in places {
            let location = Location::from_input(pick(&STATE_PLACES, place), None);
            last = location.uri();
            app.rt.update(move |s, _| s.navigate(location));
            app.frame(FRAMES[1]);
        }
        let asked = Instant::now();
        while app.rt.state.pane().loading && asked.elapsed() < MEDIA_WAIT {
            app.frame(FRAMES[1]);
            std::thread::sleep(Duration::from_millis(1));
        }
        prop_assert!(!app.rt.state.pane().loading, "{last:?} never opened");
        services.flush_saves();
        let saved = tally_core::state::State::load_from(&tally_core::state::State::path());
        prop_assert!(
            saved.recent_locations.contains(&last),
            "saved locations {:?} lost {last:?}",
            saved.recent_locations
        );
        let loaded = tally_core::config::Config::load();
        prop_assert!(
            loaded.error.is_none(),
            "saved settings broke: {:?}",
            loaded.error
        );
        cx.collect(match count {
            1..=2 => "short",
            3..=4 => "medium",
            _ => "long",
        });
    })
    .id(STATE_NAME)
    .runs(STATE_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn saved_state_and_settings_load_back_after_navigation() {
    if !sealed(STATE_NAME) {
        return;
    }
    begin();
    furnish();
    let mut app = App::new(true, None, 0);
    app.frame(FRAMES[1]);
    state_property(&mut app);
}

fn handle_count(path: &str) -> usize {
    std::fs::read_dir(path)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

#[test]
fn opening_and_closing_previews_repeatedly_keeps_handles_bounded() {
    if !sealed(PREVIEW_NAME) {
        return;
    }
    begin();
    furnish();
    let mut app = App::new(true, None, 0);
    let folder = home().join("good");
    let photo = folder.join("photo.png");
    app.rt.update(|s, _| s.navigate(Location::local(folder)));
    assert!(settle(&mut app, SETTLE_LIMIT), "folder did not settle");
    app.rt.state.pane_mut().select_only(photo.clone());
    for _ in 0..PREVIEW_WARMUP {
        crate::actions::open_glance(&mut app.rt.state);
        app.frame(FRAMES[1]);
        app.rt.state.glance = None;
        app.frame(FRAMES[1]);
    }
    std::thread::sleep(IDLE_WAIT);
    let threads = handle_count("/proc/self/task");
    let files = handle_count("/proc/self/fd");
    for _ in 0..PREVIEW_ROUNDS {
        app.rt.state.pane_mut().select_only(photo.clone());
        crate::actions::open_glance(&mut app.rt.state);
        app.frame(FRAMES[1]);
        app.rt.state.glance = None;
        app.frame(FRAMES[1]);
    }
    std::thread::sleep(IDLE_WAIT);
    let later_threads = handle_count("/proc/self/task");
    let later_files = handle_count("/proc/self/fd");
    no_panics("previews");
    assert!(
        later_threads <= threads + HANDLES_SLACK,
        "threads grew from {threads} to {later_threads}"
    );
    assert!(
        later_files <= files + HANDLES_SLACK,
        "open files grew from {files} to {later_files}"
    );
}

#[test]
fn file_listing_ids_never_collide_with_window_pane_ids() {
    let name = "fuzz::showing::file_listing_ids_never_collide_with_window_pane_ids";
    if !sealed(name) {
        return;
    }
    begin();
    furnish();
    let services = Services::global();
    for _ in 0..128 {
        services.registry.next_id();
    }
    let mut app = App::new(true, None, 0);
    let pane = app.rt.state.pane().id;
    let target = home().join("deep/a/b/c/d/e/f");
    app.rt
        .update(move |s, _| s.navigate(Location::local(target)));
    assert!(
        settle(&mut app, SETTLE_LIMIT),
        "target folder did not settle"
    );
    while crate::services::NEXT_ID.load(Ordering::Relaxed) < pane {
        let _ = crate::services::next_id();
    }
    app.rt.update(|s, _| {
        s.pane_mut().view = tally_core::config::ViewMode::Miller;
        s.reload_current();
    });
    assert!(
        settle(&mut app, SETTLE_LIMIT),
        "miller columns stayed loading"
    );
    assert!(!app.rt.state.pane().loading);
    assert!(
        app.rt
            .state
            .pane()
            .miller
            .iter()
            .all(|column| !column.loading),
        "a miller column stayed loading"
    );
    no_panics("miller");
}

fn pane_names(ui: &crate::state::Ui) -> BTreeSet<String> {
    ui.pane()
        .entries
        .iter()
        .map(|entry| entry.name.to_string())
        .collect()
}

fn disk_names(folder: &std::path::Path) -> BTreeSet<String> {
    std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn external_changes_reach_an_open_folder() {
    if !sealed(WATCH_NAME) {
        return;
    }
    begin();
    furnish();
    let mut trial = 0u64;
    property(gens::vec(gens::usize_range(0..=4), 1..=4), |cx, ops| {
        let base = format!("outside-{}", trial);
        trial += 1;
        let folder = home().join("good");
        let mut app = App::new(true, None, 0);
        app.rt.update({
            let folder = folder.clone();
            move |s, _| s.navigate(Location::local(folder))
        });
        prop_assert!(settle(&mut app, SETTLE_LIMIT), "folder did not settle");
        let deadline = Instant::now() + Duration::from_secs(1);
        while app.rt.state.changes.is_none() && Instant::now() < deadline {
            app.frame(FRAMES[1]);
            std::thread::sleep(Duration::from_millis(2));
        }
        prop_assert!(app.rt.state.changes.is_some(), "watcher did not start");
        for _ in 0..3 {
            app.frame(FRAMES[1]);
            std::thread::sleep(Duration::from_millis(10));
        }
        let a = folder.join(format!("{base}-a.txt"));
        let b = folder.join(format!("{base}-b.txt"));
        let d = folder.join(format!("{base}-dir"));
        std::fs::write(&a, b"start").unwrap();
        for op in &ops {
            match op {
                0 => {
                    let _ = std::fs::write(&a, b"changed");
                }
                1 => {
                    let _ = std::fs::rename(&a, &b);
                }
                2 => {
                    let _ = std::fs::create_dir_all(d.join("inner"));
                }
                3 => {
                    let _ = std::fs::write(&b, b"again");
                }
                _ => {
                    let _ = std::fs::remove_file(&b);
                    let _ = std::fs::remove_file(&a);
                }
            }
        }
        let expected = disk_names(&folder);
        let deadline = Instant::now() + WATCH_WAIT;
        let mut matched = false;
        while Instant::now() < deadline {
            app.frame(FRAMES[1]);
            if pane_names(&app.rt.state) == expected {
                matched = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        prop_assert!(
            matched,
            "open folder missed outside changes: expected {expected:?}, saw {:?}",
            pane_names(&app.rt.state)
        );
        no_panics("watch");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        cx.collect(match ops.len() {
            1..=2 => "few",
            _ => "more",
        });
    })
    .id(WATCH_NAME)
    .runs(WATCH_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn concurrent_socket_clients_each_get_their_own_reply() {
    let name = "fuzz::showing::concurrent_socket_clients_each_get_their_own_reply";
    if !sealed(name) {
        return;
    }
    begin();
    furnish();
    let app = App::new(true, None, 0);
    services_ready();
    let mut clients = Vec::new();
    for client in 0..16u64 {
        clients.push(std::thread::spawn(move || {
            for round in 0..4u64 {
                let id = client * 1000 + round + 1;
                let (request, ok) = match client % 3 {
                    0 => (tally_core::ipc::Request::new(id, "ping", Value::Null), true),
                    1 => (
                        tally_core::ipc::Request::new(id, format!("unknown-{client}"), Value::Null),
                        false,
                    ),
                    _ => (
                        tally_core::ipc::Request::new(
                            id,
                            "window.focus",
                            json!({ "window": u64::MAX }),
                        ),
                        false,
                    ),
                };
                let raw = format!("{}\n", serde_json::to_string(&request).unwrap());
                let reply = exchange(raw.as_bytes());
                assert!(!reply.is_empty(), "client {client} got no reply");
                let response: tally_core::ipc::Response =
                    serde_json::from_slice(&reply).expect("reply JSON");
                assert_eq!(response.id, id, "client {client} got another reply");
                assert_eq!(
                    response.ok,
                    ok,
                    "client {client} got {}",
                    response.error.clone().unwrap_or_default()
                );
            }
        }));
    }
    for client in clients {
        client.join().expect("socket client thread");
    }
    let ping = tally_core::ipc::Request::new(1, "ping", Value::Null);
    let raw = format!("{}\n", serde_json::to_string(&ping).unwrap());
    let response = ipc_reply(raw.as_bytes());
    assert!(response.ok, "server stopped after concurrent clients");
    no_panics("clients");
    drop(app);
}
