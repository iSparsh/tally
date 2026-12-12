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
        choose(server, handle, false, parent_window, title, options).await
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
        choose(server, handle, true, parent_window, title, options).await
    }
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

async fn choose(
    server: &zbus::ObjectServer,
    handle: OwnedObjectPath,
    save: bool,
    parent_window: String,
    title: String,
    options: HashMap<String, OwnedValue>,
) -> (u32, HashMap<String, OwnedValue>) {
    let request = PortalRequest {
        id: next_request_id(),
        save,
        multiple: option_bool(&options, "multiple").unwrap_or(false),
        directory: option_bool(&options, "directory").unwrap_or(false),
        title: if title.is_empty() {
            if save { "Save".into() } else { "Open".into() }
        } else {
            title
        },
        current_folder: option_bytes(&options, "current_folder").and_then(|mut bytes| {
            use std::os::unix::ffi::OsStringExt;
            if bytes.last() == Some(&0) {
                bytes.pop();
            }
            if bytes.contains(&0) {
                return None;
            }
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
            path.is_absolute()
                .then(|| tally_core::location::file_uri(&path))
        }),
        current_name: option_string(&options, "current_name"),
        filters: options
            .get("filters")
            .and_then(|v| Vec::<PortalFilter>::try_from(v.clone()).ok())
            .unwrap_or_default(),
        current_filter: options
            .get("current_filter")
            .and_then(|v| PortalFilter::try_from(v.clone()).ok()),
        choices: options
            .get("choices")
            .and_then(|v| Vec::<PortalChoice>::try_from(v.clone()).ok())
            .unwrap_or_default(),
        accept_label: option_string(&options, "accept_label"),
        parent_window: (!parent_window.is_empty()).then_some(parent_window),
        modal: option_bool(&options, "modal").unwrap_or(true),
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
    std::process::Command::new(exe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("starting Tally")?;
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
