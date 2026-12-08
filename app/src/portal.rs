use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use zbus::zvariant::OwnedValue;

use crate::services::PortalRequest;

static STARTED: OnceLock<()> = OnceLock::new();

pub fn start(_services: Arc<crate::services::Services>) {
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("tally-portal".into())
        .spawn(move || {
            if let Err(e) = serve(true) {
                tracing::debug!("FileChooser portal backend: {e}");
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
    fn show_items(&self, uris: Vec<String>, _startup_id: String) {
        show(&self.services, &uris, false);
    }

    fn show_folders(&self, folders: Vec<String>, _startup_id: String) {
        show(&self.services, &folders, true);
    }

    fn show_item_properties(&self, uris: Vec<String>, _startup_id: String) {
        if let Some(path) = uris
            .iter()
            .find_map(|u| tally_core::location::uri_to_path(u))
        {
            self.services
                .push_command(crate::services::AppCommand::Action {
                    window: None,
                    action: "properties".into(),
                    args: serde_json::json!({ "path": path.display().to_string() }),
                    reply: None,
                });
        }
    }
}

fn show(services: &Arc<crate::services::Services>, uris: &[String], folders: bool) {
    let paths: Vec<PathBuf> = uris
        .iter()
        .filter_map(|u| tally_core::location::uri_to_path(u))
        .collect();
    let Some(first) = paths.first() else { return };
    let location = if folders || first.is_dir() {
        first.clone()
    } else {
        first
            .parent()
            .unwrap_or_else(|| std::path::Path::new("/"))
            .to_path_buf()
    };
    services.push_command(crate::services::AppCommand::Action {
        window: None,
        action: "navigate".into(),
        args: serde_json::json!({ "path": location.display().to_string() }),
        reply: None,
    });
    if !folders {
        services.push_command(crate::services::AppCommand::Action {
            window: None,
            action: "select".into(),
            args: serde_json::json!({ "paths": paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>() }),
            reply: None,
        });
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    fn open_file(
        &self,
        _parent_window: String,
        _handle_token: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        choose(false, title, options)
    }

    fn save_file(
        &self,
        _parent_window: String,
        _handle_token: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        choose(true, title, options)
    }
}

fn choose(
    save: bool,
    title: String,
    options: HashMap<String, OwnedValue>,
) -> (u32, HashMap<String, OwnedValue>) {
    let request = PortalRequest {
        id: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1),
        save,
        multiple: option_bool(&options, "multiple").unwrap_or(false),
        directory: option_bool(&options, "directory").unwrap_or(false),
        title: if title.is_empty() {
            if save { "Save".into() } else { "Open".into() }
        } else {
            title
        },
        current_folder: option_bytes(&options, "current_folder")
            .and_then(|b| String::from_utf8(b).ok()),
        current_name: option_string(&options, "current_name"),
        filters: filters(&options),
    };
    let mut results = HashMap::new();
    match forward(request) {
        Ok(response) if !response.cancelled => {
            results.insert("uris".into(), strings_value(response.uris));
            (0, results)
        }
        Ok(_) => (1, results),
        Err(e) => {
            tracing::warn!("file chooser: {e}");
            (2, results)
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

fn filters(options: &HashMap<String, OwnedValue>) -> Vec<(String, Vec<String>)> {
    let Some(value) = options.get("filters") else {
        return Vec::new();
    };
    let Ok(filters) = Vec::<(String, Vec<(u32, String)>)>::try_from(value.clone()) else {
        return Vec::new();
    };
    filters
        .into_iter()
        .map(|(name, globs)| {
            (
                name,
                globs.into_iter().map(|(_, pattern)| pattern).collect(),
            )
        })
        .collect()
}

fn strings_value(values: Vec<String>) -> OwnedValue {
    let values: Vec<zbus::zvariant::Value<'static>> = values
        .into_iter()
        .map(zbus::zvariant::Value::from)
        .collect();
    OwnedValue::try_from(zbus::zvariant::Value::from(values))
        .unwrap_or_else(|_| OwnedValue::try_from(0u32).expect("owned value"))
}

fn forward(request: PortalRequest) -> Result<crate::services::PortalResponse> {
    let mut stream = connect_or_launch()?;
    stream.set_read_timeout(Some(Duration::from_secs(86_400)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let line = serde_json::json!({ "id": request.id, "method": "chooser.open", "params": request });
    let mut text = serde_json::to_string(&line)?;
    text.push('\n');
    use std::io::Write;
    stream.write_all(text.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    let response: tally_core::ipc::Response =
        serde_json::from_str(&reply).context("reading the chooser reply")?;
    if !response.ok {
        bail!(
            "{}",
            response.error.unwrap_or_else(|| "chooser failed".into())
        );
    }
    let value = response.result.unwrap_or(serde_json::Value::Null);
    Ok(serde_json::from_value(value).context("reading the chooser result")?)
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
    connection
        .object_server()
        .at("/org/freedesktop/portal/desktop", FileChooser)
        .context("exporting FileChooser")?;
    connection.request_name("org.freedesktop.impl.portal.desktop.tally")?;
    if with_file_manager {
        let services = crate::services::Services::global();
        connection
            .object_server()
            .at("/org/freedesktop/FileManager1", FileManager { services })
            .context("exporting FileManager1")?;
        let _ = connection.request_name("org.freedesktop.FileManager1");
    }
    tracing::debug!("FileChooser portal backend ready");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

pub fn run_daemon() -> Result<()> {
    serve(false)
}

fn _unused(_: PathBuf) {}
