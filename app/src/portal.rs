use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tally_core::location::Location;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::services::{PortalChoice, PortalFilter, PortalRequest};

static STARTED: OnceLock<()> = OnceLock::new();
const CLOSE_POLL: Duration = Duration::from_millis(500);

pub fn start(_services: Arc<crate::services::Services>) {
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("tally-portal".into())
        .spawn(move || {
            if let Err(e) = serve(true) {
                tracing::debug!("FileManager1 service: {e}");
            }
        })
        .ok();
}

struct FileChooser;

struct FileManager {
    services: Arc<crate::services::Services>,
}

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FileManager {
    fn show_items(&self, uris: Vec<String>, startup_id: String) {
        show(&self.services, &uris, false, &startup_id);
    }

    fn show_folders(&self, folders: Vec<String>, startup_id: String) {
        show(&self.services, &folders, true, &startup_id);
    }

    fn show_item_properties(&self, uris: Vec<String>, startup_id: String) {
        if let Some(path) = uris
            .iter()
            .find_map(|u| tally_core::location::uri_to_path(u))
        {
            self.services
                .push_command(crate::services::AppCommand::Properties(path));
        }
        self.services.activate(&startup_id);
    }
}

fn show(
    services: &Arc<crate::services::Services>,
    uris: &[String],
    folders: bool,
    startup_id: &str,
) {
    for (folder, selection) in grouped_locations(uris, folders) {
        services.push_command(crate::services::AppCommand::Reveal { folder, selection });
    }
    services.activate(startup_id);
}

fn grouped_locations(uris: &[String], folders: bool) -> Vec<(Location, Vec<PathBuf>)> {
    let mut groups: Vec<(Location, Vec<PathBuf>)> = Vec::new();
    for item in uris
        .iter()
        .filter_map(|uri| Location::from_desktop_uri(uri))
    {
        let parent = (!folders).then(|| item.parent()).flatten();
        let selection = parent.as_ref().and_then(|_| item.transfer_destination());
        let folder = parent.unwrap_or(item);
        let index = groups
            .iter()
            .position(|(dir, _)| dir == &folder)
            .unwrap_or_else(|| {
                groups.push((folder, Vec::new()));
                groups.len() - 1
            });
        if let Some(path) = selection {
            groups[index].1.push(path);
        }
    }
    groups
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    async fn open_file(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        choose(server, handle, Kind::Open, parent_window, title, options).await
    }

    async fn save_file(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        choose(server, handle, Kind::Save, parent_window, title, options).await
    }

    async fn save_files(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        choose(
            server,
            handle,
            Kind::SaveFiles,
            parent_window,
            title,
            options,
        )
        .await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Open,
    Save,
    SaveFiles,
}

struct RequestHandle {
    id: u64,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestHandle {
    async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let id = self.id;
        blocking::unblock(move || request_close(id)).await;
    }
}

fn parse_request(
    kind: Kind,
    parent_window: String,
    title: String,
    options: &HashMap<String, OwnedValue>,
) -> Result<PortalRequest, String> {
    let save = kind != Kind::Open;
    let current_file = if kind == Kind::Save {
        option_bytes(options, "current_file").and_then(absolute_path)
    } else {
        None
    };
    let files = if kind == Kind::SaveFiles {
        save_file_names(options)?
    } else {
        Vec::new()
    };
    let current_folder = option_bytes(options, "current_folder")
        .and_then(absolute_path)
        .or_else(|| {
            current_file
                .as_ref()
                .and_then(|p| p.parent().map(PathBuf::from))
        })
        .map(|path| tally_core::location::file_uri(&path));
    let current_name = option_string(options, "current_name").or_else(|| {
        current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    });
    Ok(PortalRequest {
        id: next_request_id(),
        save,
        multiple: kind == Kind::Open && option_bool(options, "multiple").unwrap_or(false),
        directory: kind == Kind::SaveFiles
            || (kind == Kind::Open && option_bool(options, "directory").unwrap_or(false)),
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
            options
                .get("filters")
                .and_then(|v| Vec::<PortalFilter>::try_from(v.clone()).ok())
                .unwrap_or_default()
        },
        current_filter: if kind == Kind::SaveFiles {
            None
        } else {
            options
                .get("current_filter")
                .and_then(|v| PortalFilter::try_from(v.clone()).ok())
        },
        choices: options
            .get("choices")
            .and_then(|v| Vec::<PortalChoice>::try_from(v.clone()).ok())
            .unwrap_or_default(),
        accept_label: option_string(options, "accept_label"),
        parent_window: (!parent_window.is_empty()).then_some(parent_window),
        modal: option_bool(options, "modal").unwrap_or(true),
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

fn save_file_names(options: &HashMap<String, OwnedValue>) -> Result<Vec<String>, String> {
    let raw = options
        .get("files")
        .and_then(|v| Vec::<Vec<u8>>::try_from(v.clone()).ok())
        .unwrap_or_default();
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

async fn choose(
    server: &zbus::ObjectServer,
    handle: OwnedObjectPath,
    kind: Kind,
    parent_window: String,
    title: String,
    options: HashMap<String, OwnedValue>,
) -> (u32, HashMap<String, OwnedValue>) {
    let request = match parse_request(kind, parent_window, title, &options) {
        Ok(request) => request,
        Err(e) => {
            tracing::warn!("file chooser: {e}");
            return (2, HashMap::new());
        }
    };
    let mut results = HashMap::new();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let object = RequestHandle {
        id: request.id,
        closed: closed.clone(),
    };
    if !matches!(server.at(&handle, object).await, Ok(true)) {
        return (2, results);
    }
    let cancel = closed.clone();
    let response = blocking::unblock(move || forward(request, &cancel)).await;
    let _ = server.remove::<RequestHandle, _>(&handle).await;
    if closed.load(std::sync::atomic::Ordering::Acquire) {
        return (1, results);
    }
    match response {
        Ok(response) if !response.cancelled => {
            results.insert("uris".into(), strings_value(response.uris));
            if let Some(filter) = response.current_filter {
                results.insert(
                    "current_filter".into(),
                    OwnedValue::try_from(zbus::zvariant::Value::from(filter)).unwrap(),
                );
            }
            if !response.choices.is_empty() {
                results.insert(
                    "choices".into(),
                    OwnedValue::try_from(zbus::zvariant::Value::from(response.choices)).unwrap(),
                );
            }
            (0, results)
        }
        Ok(_) => (1, results),
        Err(e) => {
            tracing::warn!("file chooser: {e}");
            (2, results)
        }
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

fn option_bool(options: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    options
        .get(key)
        .and_then(|v| bool::try_from(v.clone()).ok())
}

fn option_string(options: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
}

fn option_bytes(options: &HashMap<String, OwnedValue>, key: &str) -> Option<Vec<u8>> {
    options
        .get(key)
        .and_then(|v| Vec::<u8>::try_from(v.clone()).ok())
}

fn strings_value(values: Vec<String>) -> OwnedValue {
    OwnedValue::try_from(zbus::zvariant::Value::from(values)).expect("owned URI strings")
}

fn forward(
    request: PortalRequest,
    closed: &std::sync::atomic::AtomicBool,
) -> Result<crate::services::PortalResponse> {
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
    let mut reply = String::new();
    loop {
        if closed.load(Ordering::Acquire) {
            request_close(id);
            bail!("request cancelled")
        }
        match reader.read_line(&mut reply) {
            Ok(0) => bail!("the chooser connection closed"),
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let response: tally_core::ipc::Response =
        serde_json::from_str(&reply).context("reading the chooser reply")?;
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
    tally_core::process::spawn_detached(&mut command).context("starting Tally")?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if let Ok(stream) = tally_core::ipc::connect() {
            return Ok(stream);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("Tally did not start")
}

fn serve(with_file_manager: bool) -> Result<()> {
    let connection =
        zbus::blocking::Connection::session().context("connecting to the session bus")?;
    if with_file_manager {
        let services = crate::services::Services::global();
        connection
            .object_server()
            .at("/org/freedesktop/FileManager1", FileManager { services })
            .context("exporting FileManager1")?;
        connection.request_name("org.freedesktop.FileManager1")?;
    } else {
        connection
            .object_server()
            .at("/org/freedesktop/portal/desktop", FileChooser)
            .context("exporting FileChooser")?;
        connection.request_name("org.freedesktop.impl.portal.desktop.tally")?;
    }
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

pub fn run_daemon() -> Result<()> {
    serve(false)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn options(pairs: Vec<(&str, zbus::zvariant::Value<'static>)>) -> HashMap<String, OwnedValue> {
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), OwnedValue::try_from(v).unwrap()))
            .collect()
    }

    fn bytes(text: &str) -> zbus::zvariant::Value<'static> {
        let mut raw = text.as_bytes().to_vec();
        raw.push(0);
        zbus::zvariant::Value::from(raw)
    }

    fn names(list: &[&str]) -> zbus::zvariant::Value<'static> {
        zbus::zvariant::Value::from(
            list.iter()
                .map(|n| {
                    let mut raw = n.as_bytes().to_vec();
                    raw.push(0);
                    raw
                })
                .collect::<Vec<Vec<u8>>>(),
        )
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
                ("accept_label", "_Export".into()),
                ("multiple", true.into()),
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
                &options(vec![("files", zbus::zvariant::Value::from(vec![invalid]))]),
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
                ("current_name", "draft.pdf".into()),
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
                ("filters", filters.clone().into()),
                ("current_filter", filters[1].clone().into()),
                ("choices", choices.clone().into()),
                ("multiple", true.into()),
                ("directory", false.into()),
                ("current_name", "ignored".into()),
                ("files", names(&["ignored"])),
                ("modal", false.into()),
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
}
