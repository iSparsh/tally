use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gio::glib::{MainContext, MainLoop, Variant};
use gio::prelude::*;
use gio::{DBusConnection, DBusMethodInvocation, DBusNodeInfo};
use tally_core::bus;
use tally_core::location::Location;

use crate::services::PortalRequest;

static ANSWERING: Mutex<Option<MainLoop>> = Mutex::new(None);
static ANSWERER: Mutex<()> = Mutex::new(());
pub const HOST_FLAG: &str = "--file-dialogs";
const CLOSE_POLL: Duration = Duration::from_millis(500);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_RETRY_INITIAL: Duration = Duration::from_millis(2);
const CONNECT_RETRY_MAX: Duration = Duration::from_millis(50);

const FILE_MANAGER: &str = "org.freedesktop.FileManager1";
const FILE_MANAGER_PATH: &str = "/org/freedesktop/FileManager1";
const FILE_MANAGER_METHODS: &str = r#"<node>
<interface name="org.freedesktop.FileManager1">
<method name="ShowItems"><arg name="URIs" type="as" direction="in"/><arg name="StartupId" type="s" direction="in"/></method>
<method name="ShowFolders"><arg name="URIs" type="as" direction="in"/><arg name="StartupId" type="s" direction="in"/></method>
<method name="ShowItemProperties"><arg name="URIs" type="as" direction="in"/><arg name="StartupId" type="s" direction="in"/></method>
</interface>
</node>"#;

const CHOOSER_NAME: &str = "org.freedesktop.impl.portal.desktop.tally";
const CHOOSER_PATH: &str = "/org/freedesktop/portal/desktop";
const CHOOSER_VERSION: u32 = 4;
const CHOOSER_METHODS: &str = r#"<node>
<interface name="org.freedesktop.impl.portal.FileChooser">
<method name="OpenFile"><arg name="handle" type="o" direction="in"/><arg name="app_id" type="s" direction="in"/><arg name="parent_window" type="s" direction="in"/><arg name="title" type="s" direction="in"/><arg name="options" type="a{sv}" direction="in"/><arg name="response" type="u" direction="out"/><arg name="results" type="a{sv}" direction="out"/></method>
<method name="SaveFile"><arg name="handle" type="o" direction="in"/><arg name="app_id" type="s" direction="in"/><arg name="parent_window" type="s" direction="in"/><arg name="title" type="s" direction="in"/><arg name="options" type="a{sv}" direction="in"/><arg name="response" type="u" direction="out"/><arg name="results" type="a{sv}" direction="out"/></method>
<method name="SaveFiles"><arg name="handle" type="o" direction="in"/><arg name="app_id" type="s" direction="in"/><arg name="parent_window" type="s" direction="in"/><arg name="title" type="s" direction="in"/><arg name="options" type="a{sv}" direction="in"/><arg name="response" type="u" direction="out"/><arg name="results" type="a{sv}" direction="out"/></method>
<property name="version" type="u" access="read"/>
</interface>
</node>"#;
const REQUEST_METHODS: &str = r#"<node>
<interface name="org.freedesktop.impl.portal.Request">
<method name="Close"/>
</interface>
</node>"#;

const CHOSEN: u32 = 0;
const CANCELLED: u32 = 1;
const FAILED: u32 = 2;

type Values = HashMap<String, Variant>;

pub fn answer_for_files(on: bool) {
    let mut answering = ANSWERING.lock().unwrap_or_else(PoisonError::into_inner);
    if on == answering.is_some() {
        return;
    }
    if let Some(serving) = answering.take() {
        serving.context().invoke(move || serving.quit());
        return;
    }
    let serving = MainLoop::new(Some(&MainContext::new()), false);
    *answering = Some(serving.clone());
    std::thread::Builder::new()
        .name("tally-portal".into())
        .spawn(move || {
            let _turn = ANSWERER.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(e) = serve(&serving, true) {
                tracing::debug!("FileManager1 service: {e}");
            }
            let mut answering = ANSWERING.lock().unwrap_or_else(PoisonError::into_inner);
            if answering.as_ref() == Some(&serving) {
                *answering = None;
            }
        })
        .ok();
}

fn manage(
    services: &Arc<crate::services::Services>,
    method: &str,
    call: Option<(Vec<String>, String)>,
) {
    let Some((uris, startup_id)) = call else {
        return;
    };
    match method {
        "ShowItems" => show(services, &uris, false, &startup_id),
        "ShowFolders" => show(services, &uris, true, &startup_id),
        "ShowItemProperties" => {
            for command in item_properties(&uris) {
                services.push_command(command);
            }
            services.activate(&startup_id);
        }
        _ => (),
    }
}

fn show(
    services: &Arc<crate::services::Services>,
    uris: &[String],
    folders: bool,
    startup_id: &str,
) {
    for (folder, selection) in grouped_locations(uris, folders) {
        services.push_command(crate::services::AppCommand::Reveal {
            folder,
            selection,
            properties: false,
        });
    }
    services.activate(startup_id);
}

fn item_properties(uris: &[String]) -> Vec<crate::services::AppCommand> {
    if let [uri] = uris
        && let Some(path) = tally_core::location::uri_to_path(uri)
    {
        return vec![crate::services::AppCommand::Properties(path)];
    }
    grouped_locations(uris, false)
        .into_iter()
        .enumerate()
        .rev()
        .map(
            |(index, (folder, selection))| crate::services::AppCommand::Reveal {
                folder,
                selection,
                properties: index == 0,
            },
        )
        .collect()
}

fn grouped_locations(uris: &[String], folders: bool) -> Vec<(Location, Vec<PathBuf>)> {
    let mut groups: Vec<(Location, Vec<PathBuf>)> = Vec::new();
    let mut index_by_folder: HashMap<Location, usize> = HashMap::new();
    for item in uris
        .iter()
        .filter_map(|uri| Location::from_desktop_uri(uri))
    {
        let parent = (!folders).then(|| item.parent()).flatten();
        let selection = parent.as_ref().and_then(|_| item.transfer_destination());
        let folder = parent.unwrap_or(item);
        let index = match index_by_folder.get(&folder) {
            Some(&index) => index,
            None => {
                let index = groups.len();
                index_by_folder.insert(folder.clone(), index);
                groups.push((folder, Vec::new()));
                index
            }
        };
        if let Some(path) = selection {
            groups[index].1.push(path);
        }
    }
    groups
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Open,
    Save,
    SaveFiles,
}

impl Kind {
    fn of(method: &str) -> Self {
        match method {
            "SaveFile" => Self::Save,
            "SaveFiles" => Self::SaveFiles,
            _ => Self::Open,
        }
    }
}

fn parse_request(
    kind: Kind,
    parent_window: String,
    title: String,
    options: &Values,
) -> Result<PortalRequest, String> {
    let save = kind != Kind::Open;
    let current_file = if kind == Kind::Save {
        option(options, "current_file").and_then(absolute_path)
    } else {
        None
    };
    let files = if kind == Kind::SaveFiles {
        save_file_names(options)?
    } else {
        Vec::new()
    };
    let current_folder = option(options, "current_folder")
        .and_then(absolute_path)
        .or_else(|| {
            current_file
                .as_ref()
                .and_then(|p| p.parent().map(PathBuf::from))
        })
        .map(|path| tally_core::location::file_uri(&path));
    let current_name = option(options, "current_name").or_else(|| {
        current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    });
    Ok(PortalRequest {
        id: next_request_id(),
        save,
        multiple: kind == Kind::Open && option(options, "multiple").unwrap_or(false),
        directory: kind == Kind::SaveFiles
            || (kind == Kind::Open && option(options, "directory").unwrap_or(false)),
        title: if title.is_empty() {
            if save { "Save".into() } else { "Open".into() }
        } else {
            title
        },
        current_folder,
        current_name: (kind == Kind::Save).then_some(current_name).flatten(),
        filters: if kind == Kind::SaveFiles {
            Vec::new()
        } else {
            option(options, "filters").unwrap_or_default()
        },
        current_filter: if kind == Kind::SaveFiles {
            None
        } else {
            option(options, "current_filter")
        },
        choices: option(options, "choices").unwrap_or_default(),
        show_hidden: option(options, "show_hidden"),
        accept_label: option(options, "accept_label"),
        parent_window: (!parent_window.is_empty()).then_some(parent_window),
        modal: option(options, "modal").unwrap_or(true),
        files,
    })
}

fn absolute_path(mut bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.contains(&0) {
        return None;
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
    path.is_absolute().then_some(path)
}

fn save_file_names(options: &Values) -> Result<Vec<String>, String> {
    let raw: Vec<Vec<u8>> = option(options, "files").unwrap_or_default();
    if raw.is_empty() {
        return Err("no files to save".into());
    }
    let mut names: Vec<String> = Vec::with_capacity(raw.len());
    for mut bytes in raw {
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        let name = String::from_utf8(bytes).map_err(|_| "a file name is not valid text")?;
        let name = std::path::Path::new(&name)
            .file_name()
            .filter(|n| n.len() == name.len())
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.chars().any(char::is_control))
            .ok_or_else(|| "a file name is not valid".to_string())?;
        if names.contains(&name) {
            return Err("two files share a name".into());
        }
        names.push(name);
    }
    Ok(names)
}

async fn choose(bus: DBusConnection, kind: Kind, call: Variant) -> (u32, Values) {
    let Some((handle, _, parent_window, title, options)) =
        call.get::<(String, String, String, String, Values)>()
    else {
        return (FAILED, Values::new());
    };
    let request = match parse_request(kind, parent_window, title, &options) {
        Ok(request) => request,
        Err(e) => {
            tracing::warn!("file chooser: {e}");
            return (FAILED, Values::new());
        }
    };
    let id = request.id;
    let closed = Arc::new(AtomicBool::new(false));
    let close = {
        let closed = closed.clone();
        move |_: &DBusConnection, _: &str, _: Variant, invocation: DBusMethodInvocation| {
            closed.store(true, Ordering::Release);
            crate::services::detached(move || request_close(id));
            invocation.return_value(None);
        }
    };
    let Ok(registered) = export(&bus, &handle, REQUEST_METHODS, close) else {
        return (FAILED, Values::new());
    };
    let cancel = closed.clone();
    let response = gio::spawn_blocking(move || forward(request, &cancel)).await;
    let _ = bus.unregister_object(registered);
    if closed.load(Ordering::Acquire) {
        return (CANCELLED, Values::new());
    }
    match response {
        Ok(Ok(response)) if !response.cancelled => {
            let mut results = Values::from([("uris".into(), response.uris.to_variant())]);
            if let Some(filter) = response.current_filter {
                results.insert("current_filter".into(), filter.to_variant());
            }
            if !response.choices.is_empty() {
                results.insert("choices".into(), response.choices.to_variant());
            }
            (CHOSEN, results)
        }
        Ok(Ok(_)) => (CANCELLED, Values::new()),
        Ok(Err(e)) => {
            tracing::warn!("file chooser: {e}");
            (FAILED, Values::new())
        }
        Err(_) => (FAILED, Values::new()),
    }
}

static LAST_REQUEST_ID: AtomicU64 = AtomicU64::new(0);

fn next_request_id() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let mut last = LAST_REQUEST_ID.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST_REQUEST_ID.compare_exchange_weak(
            last,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(current) => last = current,
        }
    }
}

fn option<T: FromVariant>(options: &Values, key: &str) -> Option<T> {
    options.get(key)?.get()
}

fn forward(request: PortalRequest, closed: &AtomicBool) -> Result<crate::services::PortalResponse> {
    let mut stream = connect_or_launch()?;
    stream.set_read_timeout(Some(CLOSE_POLL))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let id = request.id;
    let line = serde_json::json!({ "id": id, "method": "chooser.open", "params": request });
    let mut text = serde_json::to_string(&line)?;
    text.push('\n');
    use std::io::Write;
    if closed.load(Ordering::Acquire) {
        bail!("request cancelled")
    }
    stream.write_all(text.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut reply = Vec::new();
    loop {
        if closed.load(Ordering::Acquire) {
            request_close(id);
            bail!("request cancelled")
        }
        match tally_core::ipc::read_message(&mut reader, &mut reply) {
            Ok(()) if reply.is_empty() => bail!("the chooser connection closed"),
            Ok(()) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let response: tally_core::ipc::Response =
        serde_json::from_slice(&reply).context("reading the chooser reply")?;
    if !response.ok {
        bail!(
            "{}",
            response.error.unwrap_or_else(|| "chooser failed".into())
        );
    }
    let value = response.result.unwrap_or(serde_json::Value::Null);
    serde_json::from_value(value).context("reading the chooser result")
}

fn request_close(id: u64) {
    let request = tally_core::ipc::Request::new(id, "chooser.close", serde_json::Value::Null);
    let _ = tally_core::ipc::send_request(&request, Duration::from_secs(2));
}

fn connect_or_launch() -> Result<UnixStream> {
    if let Ok(stream) = tally_core::ipc::connect() {
        return Ok(stream);
    }
    let exe = std::env::current_exe().context("locating Tally")?;
    let mut command = std::process::Command::new(exe);
    command.arg(HOST_FLAG);
    tally_core::process::spawn_detached(&mut command).context("starting Tally")?;
    connect_with_retry(CONNECT_TIMEOUT, tally_core::ipc::connect)
}

fn connect_with_retry<T>(timeout: Duration, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let mut delay = CONNECT_RETRY_INITIAL;
    loop {
        if let Ok(stream) = attempt() {
            return Ok(stream);
        }
        let elapsed = start.elapsed();
        if elapsed >= timeout {
            bail!("Tally did not start");
        }
        let remaining = timeout.saturating_sub(elapsed);
        std::thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(CONNECT_RETRY_MAX);
    }
}

fn export(
    bus: &DBusConnection,
    path: &str,
    methods: &str,
    handle: impl Fn(&DBusConnection, &str, Variant, DBusMethodInvocation) + 'static,
) -> Result<gio::RegistrationId> {
    let node = DBusNodeInfo::for_xml(methods)?;
    let interface = node.interfaces().first().context("no interface")?;
    Ok(bus
        .register_object(path, interface)
        .method_call(move |bus, _, _, _, method, call, invocation| {
            handle(&bus, method, call, invocation)
        })
        .property(|_, _, _, _, _| CHOOSER_VERSION.to_variant())
        .build()?)
}

fn serve(serving: &MainLoop, with_file_manager: bool) -> Result<()> {
    serving.context().with_thread_default(|| {
        let bus = bus::session().context("connecting to the session bus")?;
        let (name, exported) = if with_file_manager {
            let services = crate::services::Services::global();
            let exported = export(
                &bus,
                FILE_MANAGER_PATH,
                FILE_MANAGER_METHODS,
                move |_, method, call, invocation| {
                    manage(&services, method, call.get());
                    invocation.return_value(None);
                },
            )?;
            (FILE_MANAGER, exported)
        } else {
            let exported = export(
                &bus,
                CHOOSER_PATH,
                CHOOSER_METHODS,
                |bus, method, call, invocation| {
                    let answer = choose(bus.clone(), Kind::of(method), call);
                    invocation.return_future_local(async { Ok(Some(answer.await.to_variant())) });
                },
            )?;
            (CHOOSER_NAME, exported)
        };
        let closed = bus.connect_closed({
            let serving = serving.clone();
            move |_, _, _| serving.quit()
        });
        let owned = bus::own_name(&bus, name);
        if owned.is_ok() {
            serving.run();
        }
        bus.disconnect(closed);
        let _ = bus.unregister_object(exported);
        if owned.is_ok() && !bus.is_closed() {
            bus::release_name(&bus, name)?;
        }
        owned
    })?
}

pub fn run_daemon() -> Result<()> {
    serve(&MainLoop::new(Some(&MainContext::new()), false), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{PortalChoice, PortalFilter};

    #[test]
    fn reveal_keeps_first_seen_folder_order_across_many_folders() {
        let order: Vec<usize> = (0..256).map(|i| (i * 37) % 256).collect();
        let mut uris = Vec::new();
        for &folder in &order {
            uris.push(format!("file:///tmp/many/folder-{folder}/item-0"));
        }
        for &folder in order.iter().rev() {
            uris.push(format!("file:///tmp/many/folder-{folder}/item-1"));
        }
        let groups = grouped_locations(&uris, false);
        assert_eq!(groups.len(), order.len());
        for (index, (folder, selection)) in groups.iter().enumerate() {
            let wanted = order[index];
            assert_eq!(
                folder,
                &Location::local(format!("/tmp/many/folder-{wanted}"))
            );
            assert_eq!(
                selection,
                &[
                    PathBuf::from(format!("/tmp/many/folder-{wanted}/item-0")),
                    PathBuf::from(format!("/tmp/many/folder-{wanted}/item-1")),
                ]
            );
        }
    }

    #[test]
    fn reveal_preserves_remote_uris_and_refuses_foreign_file_hosts() {
        let uris = vec![
            "sftp://host/docs/a%20b".into(),
            "sftp://host/docs/c".into(),
            "file://foreign/tmp".into(),
            "trash:///".into(),
        ];
        let groups = grouped_locations(&uris, false);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0.uri(), "sftp://host/docs/");
        assert_eq!(
            groups[0].1,
            [
                PathBuf::from("sftp://host/docs/a%20b"),
                PathBuf::from("sftp://host/docs/c")
            ]
        );
        assert_eq!(groups[1].0, Location::Trash);
    }

    #[test]
    fn reveal_groups_items_by_parent_including_directories() {
        let uris = vec![
            "file:///tmp".into(),
            "file:///home/a/b".into(),
            "file:///home/a/c".into(),
        ];
        assert_eq!(
            grouped_locations(&uris, false),
            vec![
                (Location::local("/"), vec![PathBuf::from("/tmp")]),
                (
                    Location::local("/home/a"),
                    vec![PathBuf::from("/home/a/b"), PathBuf::from("/home/a/c")]
                )
            ]
        );
        assert_eq!(grouped_locations(&uris, true).len(), 3);
    }

    #[test]
    fn item_properties_reaches_remote_and_multiple_items() {
        use crate::services::AppCommand;
        let commands = item_properties(&["sftp://host/docs/a".into()]);
        assert!(matches!(
            commands.as_slice(),
            [AppCommand::Reveal { selection, properties: true, .. }]
                if selection == &[PathBuf::from("sftp://host/docs/a")]
        ));
        let commands = item_properties(&[
            "file:///home/a/b".into(),
            "file:///home/a/c".into(),
            "file:///srv/d".into(),
        ]);
        assert!(matches!(
            commands.as_slice(),
            [
                AppCommand::Reveal { properties: false, .. },
                AppCommand::Reveal { selection, properties: true, .. },
            ] if selection.len() == 2
        ));
    }

    fn options(pairs: Vec<(&str, Variant)>) -> Values {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn bytes(text: &str) -> Variant {
        let mut raw = text.as_bytes().to_vec();
        raw.push(0);
        raw.to_variant()
    }

    fn names(list: &[&str]) -> Variant {
        list.iter()
            .map(|n| {
                let mut raw = n.as_bytes().to_vec();
                raw.push(0);
                raw
            })
            .collect::<Vec<Vec<u8>>>()
            .to_variant()
    }

    #[test]
    fn save_files_requests_choose_a_folder_for_every_name() {
        let request = parse_request(
            Kind::SaveFiles,
            "wayland:abc".into(),
            String::new(),
            &options(vec![
                ("files", names(&["a.txt", "b c.png"])),
                ("current_folder", bytes("/tmp/out")),
                ("accept_label", "_Export".to_variant()),
                ("multiple", true.to_variant()),
            ]),
        )
        .unwrap();
        assert!(request.save && request.directory && !request.multiple);
        assert_eq!(request.files, ["a.txt", "b c.png"]);
        assert_eq!(request.current_folder.as_deref(), Some("file:///tmp/out"));
        assert_eq!(request.current_name, None);
        assert_eq!(request.title, "Save");
        assert!(request.filters.is_empty());
    }

    #[test]
    fn save_files_refuses_missing_unsafe_and_duplicate_names() {
        for list in [
            &[][..],
            &["a", "a"][..],
            &["../escape"][..],
            &["dir/file"][..],
            &[".."][..],
            &["."][..],
            &[""][..],
            &["line\nbreak"][..],
        ] {
            assert!(
                parse_request(
                    Kind::SaveFiles,
                    String::new(),
                    String::new(),
                    &options(vec![("files", names(list))]),
                )
                .is_err(),
                "{list:?}"
            );
        }
        let mut invalid = b"bad\xff".to_vec();
        invalid.push(0);
        assert!(
            parse_request(
                Kind::SaveFiles,
                String::new(),
                String::new(),
                &options(vec![("files", vec![invalid].to_variant())]),
            )
            .is_err()
        );
    }

    #[test]
    fn save_file_uses_current_file_for_folder_and_name() {
        let request = parse_request(
            Kind::Save,
            String::new(),
            "Export".into(),
            &options(vec![("current_file", bytes("/tmp/out/report.pdf"))]),
        )
        .unwrap();
        assert_eq!(request.current_folder.as_deref(), Some("file:///tmp/out"));
        assert_eq!(request.current_name.as_deref(), Some("report.pdf"));
        let explicit = parse_request(
            Kind::Save,
            String::new(),
            String::new(),
            &options(vec![
                ("current_file", bytes("/tmp/out/report.pdf")),
                ("current_folder", bytes("/srv")),
                ("current_name", "draft.pdf".to_variant()),
            ]),
        )
        .unwrap();
        assert_eq!(explicit.current_folder.as_deref(), Some("file:///srv"));
        assert_eq!(explicit.current_name.as_deref(), Some("draft.pdf"));
        let relative = parse_request(
            Kind::Save,
            String::new(),
            String::new(),
            &options(vec![("current_file", bytes("report.pdf"))]),
        )
        .unwrap();
        assert_eq!(relative.current_folder, None);
        assert_eq!(relative.current_name, None);
    }

    #[test]
    fn open_requests_keep_filters_choices_and_ignore_save_fields() {
        let filters: Vec<PortalFilter> = vec![
            ("Text".into(), vec![(0, "*.txt".into())]),
            ("Images".into(), vec![(1, "image/*".into())]),
        ];
        let choices: Vec<PortalChoice> = vec![(
            "enc".into(),
            "_Encoding".into(),
            vec![("utf8".into(), "UTF-8".into())],
            "utf8".into(),
        )];
        let request = parse_request(
            Kind::Open,
            String::new(),
            String::new(),
            &options(vec![
                ("filters", filters.to_variant()),
                ("current_filter", filters[1].to_variant()),
                ("choices", choices.to_variant()),
                ("multiple", true.to_variant()),
                ("directory", false.to_variant()),
                ("current_name", "ignored".to_variant()),
                ("files", names(&["ignored"])),
                ("modal", false.to_variant()),
            ]),
        )
        .unwrap();
        assert!(!request.save && request.multiple && !request.directory && !request.modal);
        assert_eq!(request.filters, filters);
        assert_eq!(request.current_filter.as_ref(), Some(&filters[1]));
        assert_eq!(request.choices, choices);
        assert_eq!(request.current_name, None);
        assert!(request.files.is_empty());
        assert_eq!(request.title, "Open");
    }

    #[test]
    fn choosers_keep_hidden_file_preferences_separate() {
        crate::isolated_test::run(
            "portal::tests::choosers_keep_hidden_file_preferences_separate",
            || {
                use crate::keys::tests::{Fixture, until};
                use crate::state::Ui;

                let mut f = Fixture::new(&[".private", "public"]);
                f.rt.state.services.update_config(|c| {
                    c.chooser.show_hidden = true;
                    c.views.remember_folder_views = true;
                });
                f.rt.state.pane_mut().show_hidden = false;
                crate::actions::persist_view(&f.rt.state);
                for hidden in [Some(true), Some(false), None] {
                    let folder = f.dir.path().to_str().unwrap();
                    let mut opts = options(vec![
                        ("current_folder", bytes(folder)),
                        ("accept_label", "_Open __copy".to_variant()),
                    ]);
                    if let Some(value) = hidden {
                        opts.insert("show_hidden".into(), value.to_variant());
                    }
                    let request =
                        parse_request(Kind::Open, String::new(), String::new(), &opts).unwrap();
                    let (tx, _rx) = crossbeam_channel::bounded(1);
                    f.rt.state = Ui::new_chooser(request, tx);
                    until(&mut f, |s| !s.pane().loading);
                    let listed = |name: &str| {
                        f.rt.state
                            .pane()
                            .visible_entries()
                            .any(|entry| entry.path() == f.path(name))
                    };
                    assert!(listed("public"));
                    assert!(f.rt.elements().iter().any(|e| e.role == "button" && e.label.as_deref() == Some("Open _copy")));
                    assert_eq!(listed(".private"), hidden.unwrap_or(true));
                }
            },
        );
    }

    #[test]
    fn request_ids_are_unique_and_increasing() {
        let mut threads = Vec::new();
        for _ in 0..8 {
            threads.push(std::thread::spawn(|| {
                (0..64).map(|_| next_request_id()).collect::<Vec<u64>>()
            }));
        }
        let mut ids: Vec<u64> = threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("request id thread"))
            .collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn chooser_requests_default_new_fields_for_older_clients() {
        let request: crate::services::PortalRequest = serde_json::from_value(serde_json::json!({
            "id": 7,
            "save": false,
            "multiple": false,
            "directory": false,
            "title": "Open",
            "current_folder": null,
            "current_name": null,
            "filters": [],
            "unknown_future_field": 1
        }))
        .expect("older chooser request");
        assert_eq!(request.parent_window, None);
        assert!(!request.modal);
    }

    #[test]
    fn chooser_requests_carry_parent_and_modal() {
        let request = crate::services::PortalRequest {
            id: 11,
            save: true,
            multiple: false,
            directory: false,
            title: "Save".into(),
            current_folder: Some("file:///tmp".into()),
            current_name: None,
            filters: Vec::new(),
            current_filter: None,
            choices: Vec::new(),
            show_hidden: None,
            accept_label: None,
            parent_window: Some("wayland:handle".into()),
            modal: true,
            files: Vec::new(),
        };
        let value = serde_json::to_value(&request).expect("chooser request json");
        assert_eq!(value["parent_window"], "wayland:handle");
        assert_eq!(value["modal"], true);
        let wire: crate::services::PortalRequest = serde_json::from_value(serde_json::json!({
            "id": 11,
            "save": true,
            "multiple": false,
            "directory": false,
            "title": "Save",
            "filters": [],
            "parent_window": "wayland:handle",
            "modal": true
        }))
        .expect("newer chooser request");
        assert_eq!(wire.parent_window.as_deref(), Some("wayland:handle"));
        assert!(wire.modal);
    }

    #[test]
    fn connect_with_retry_detects_readiness_quickly_and_respects_timeout() {
        let mut attempts = 0u32;
        let started = Instant::now();
        let value = connect_with_retry(Duration::from_secs(1), || {
            attempts += 1;
            if attempts >= 3 {
                Ok(42)
            } else {
                bail!("not ready")
            }
        })
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);
        assert!(started.elapsed() < Duration::from_millis(40));

        let timeout_started = Instant::now();
        let err =
            connect_with_retry::<()>(Duration::from_millis(30), || bail!("down")).unwrap_err();
        assert!(err.to_string().contains("Tally did not start"));
        assert!(timeout_started.elapsed() >= Duration::from_millis(30));
        assert!(timeout_started.elapsed() < Duration::from_millis(120));
    }
}
