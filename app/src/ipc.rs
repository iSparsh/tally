use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossbeam_channel::RecvTimeoutError;
use serde_json::{Value, json};

use tally_core::agent::{ActionSpec, WindowDef};
use tally_core::ipc::{Request, Response, read_line, socket_path, write_line};

use crate::services::{AppCommand, Services};

const PING_LIMIT: Duration = Duration::from_secs(1);
const REPLY_LIMIT: Duration = Duration::from_secs(15);
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 64;
const LOCK_SUFFIX: &str = "lock";

static STARTED: OnceLock<()> = OnceLock::new();
static SOCKET: OnceLock<(u64, u64)> = OnceLock::new();

fn identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

pub fn stop() {
    let path = socket_path();
    if SOCKET.get().copied() == identity(&path) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn start(services: std::sync::Arc<Services>) {
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("tally-ipc".into())
        .spawn(move || {
            let path = socket_path();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
            let listener = match claim(&path) {
                Ok(listener) => listener,
                Err(e) => {
                    tracing::warn!("IPC socket {}: {e}", path.display());
                    return;
                }
            };
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            if let Some(identity) = identity(&path) {
                let _ = SOCKET.set(identity);
            }
            let live = Arc::new(AtomicUsize::new(0));
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                if live.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                    live.fetch_sub(1, Ordering::AcqRel);
                    let _ = stream.set_write_timeout(Some(REPLY_LIMIT));
                    let _ = write_line(&mut stream, &Response::err(0, "Tally is busy"));
                    continue;
                }
                let services = services.clone();
                let counted = live.clone();
                let spawned = std::thread::Builder::new()
                    .name("tally-ipc-client".into())
                    .spawn(move || {
                        struct Slot(Arc<AtomicUsize>);
                        impl Drop for Slot {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        let _slot = Slot(counted);
                        let _ = serve(stream, services);
                    });
                if spawned.is_err() {
                    live.fetch_sub(1, Ordering::AcqRel);
                }
            }
        })
        .ok();
}

fn claim(path: &Path) -> std::io::Result<UnixListener> {
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path.with_added_extension(LOCK_SUFFIX))?;
    lock.lock()?;
    if UnixStream::connect(path).is_ok() {
        return Err(std::io::ErrorKind::AddrInUse.into());
    }
    let _ = std::fs::remove_file(path);
    UnixListener::bind(path)
}

fn serve(mut stream: UnixStream, services: std::sync::Arc<Services>) -> Result<()> {
    stream.set_read_timeout(Some(REQUEST_LIMIT))?;
    stream.set_write_timeout(Some(REPLY_LIMIT))?;
    let response = match read_line(&stream) {
        Ok(request) => dispatch(request, &services),
        Err(error) => Response::err(0, format!("invalid request: {error}")),
    };
    write_line(&mut stream, &response)?;
    Ok(())
}

fn wait_reply<T>(
    rx: &crossbeam_channel::Receiver<T>,
    limit: Duration,
    timeout: &str,
    closed: &str,
) -> Result<T, String> {
    match rx.recv_timeout(limit) {
        Ok(value) => Ok(value),
        Err(RecvTimeoutError::Timeout) => Err(timeout.into()),
        Err(RecvTimeoutError::Disconnected) => Err(closed.into()),
    }
}

fn dispatch(request: Request, services: &Services) -> Response {
    let id = request.id;
    let result = match request.method.as_str() {
        "ping" => Ok(json!({ "tally": tally_core::version() })),
        "describe" => Ok(describe_value(services)),
        "windows.list" | "window.list" => {
            Ok(serde_json::to_value(services.registry.list()).unwrap_or(Value::Null))
        }
        "window.get" => {
            let target = request
                .params
                .get("window")
                .and_then(Value::as_u64)
                .or_else(|| services.registry.focused())
                .unwrap_or(0);
            services
                .registry
                .get(target)
                .map(|w| serde_json::to_value(w).unwrap_or(Value::Null))
                .ok_or_else(|| "no such window".to_string())
        }
        "window.set" => {
            let def: Result<WindowDef, String> = match request.params.get("definition") {
                Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string()),
                None => serde_json::from_value(request.params.clone()).map_err(|e| e.to_string()),
            };
            match def {
                Ok(def) => {
                    let window = request
                        .params
                        .get("window")
                        .and_then(Value::as_u64)
                        .or_else(|| services.registry.focused())
                        .unwrap_or(0);
                    if !services.registry.contains(window) {
                        return Response::err(id, "no such window");
                    }
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    services.push_command(AppCommand::SetWindow {
                        window,
                        def,
                        reply: Some(tx),
                    });
                    match wait_reply(
                        &rx,
                        Duration::from_secs(5),
                        "the window did not answer",
                        "the window closed",
                    ) {
                        Ok(Ok(())) => Ok(json!({ "window": window })),
                        Ok(Err(e)) => Err(e),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(format!("invalid window definition: {e}")),
            }
        }
        "window.open" => {
            let def: Result<WindowDef, String> = match request.params.get("definition") {
                Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string()),
                None => serde_json::from_value(request.params.clone()).map_err(|e| e.to_string()),
            };
            match def {
                Ok(def) => {
                    if !services.answers_commands() {
                        return Response::err(id, "Tally has no window");
                    }
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    services.push_command(AppCommand::OpenWindow {
                        def,
                        reply: Some(tx),
                    });
                    match wait_reply(
                        &rx,
                        Duration::from_secs(5),
                        "Tally did not open a window",
                        "the window closed",
                    ) {
                        Ok(Ok(id)) => Ok(json!({ "window": id })),
                        Ok(Err(e)) => Err(e),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(format!("invalid window definition: {e}")),
            }
        }
        "chooser.close" => {
            services.close_chooser(id);
            Ok(Value::Null)
        }
        "chooser.open" => {
            let request: crate::services::PortalRequest =
                match serde_json::from_value(request.params.clone()) {
                    Ok(request) => request,
                    Err(e) => return Response::err(id, format!("invalid chooser request: {e}")),
                };
            if !services.answers_commands() {
                return Response::err(id, "Tally has no window".to_string());
            }
            let (tx, rx) = crossbeam_channel::bounded(1);
            services.push_command(AppCommand::Chooser { request, reply: tx });
            match wait_reply(
                &rx,
                Duration::from_secs(86_400),
                "the chooser did not answer",
                "the chooser closed",
            ) {
                Ok(response) => Ok(serde_json::to_value(response).unwrap_or(Value::Null)),
                Err(e) => Err(e),
            }
        }
        "window.focus" => {
            let window = request.params.get("window").and_then(Value::as_u64);
            if let Some(target) = window {
                if !services.registry.contains(target) {
                    return Response::err(id, "no such window");
                }
            } else if !services.answers_commands() {
                return Response::err(id, "Tally has no window");
            }
            services.push_command(AppCommand::Focus { window });
            Ok(Value::Null)
        }
        "action" | "command" => {
            let action = request
                .params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let args = request.params.get("args").cloned().unwrap_or(Value::Null);
            let requested = request.params.get("window").and_then(Value::as_u64);
            if let Some(target) = requested
                && !services.registry.contains(target)
            {
                return Response::err(id, "no such window");
            }
            let opens = matches!(action.as_str(), "navigate" | "open-location");
            if services.registry.ids().is_empty() && !(opens && services.answers_commands()) {
                return Response::err(id, "Tally has no window");
            }
            let window = requested.or_else(|| services.registry.focused());
            let (tx, rx) = crossbeam_channel::bounded(1);
            services.push_command(AppCommand::Action {
                window,
                action: action.clone(),
                args,
                reply: Some(tx),
            });
            match wait_reply(
                &rx,
                Duration::from_secs(10),
                "the window did not answer",
                "the window closed",
            ) {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(e),
            }
        }
        other => Err(format!("unknown method `{other}`")),
    };
    match result {
        Ok(result) => Response::ok(id, result),
        Err(error) => Response::err(id, error),
    }
}

fn describe_value(services: &Services) -> Value {
    let mut actions: Vec<ActionSpec> = crate::actions::COMMANDS
        .iter()
        .map(|c| ActionSpec {
            id: c.id.into(),
            label: c.label.into(),
            category: c.category.into(),
            shortcut: (!c.shortcut.is_empty()).then(|| c.shortcut.to_string()),
            args: None,
        })
        .collect();
    for plugin_action in services.plugins().all_enabled_actions() {
        actions.push(ActionSpec {
            id: plugin_action.full_id,
            label: plugin_action.label,
            category: "Plugins".into(),
            shortcut: None,
            args: None,
        });
    }
    json!({
        "app": "tally",
        "version": tally_core::version(),
        "windows": services.registry.list(),
        "actions": actions,
        "socket": socket_path(),
    })
}

fn request(method: &str, params: Value) -> Result<Value> {
    request_within(method, params, REPLY_LIMIT)
}

pub fn answers() -> bool {
    request_within("ping", Value::Null, PING_LIMIT).is_ok()
}

fn request_within(method: &str, params: Value, limit: Duration) -> Result<Value> {
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1);
    let response = tally_core::ipc::send_request(&Request::new(id, method, params), limit)?;
    if response.ok {
        Ok(response.result.unwrap_or(Value::Null))
    } else {
        bail!(
            "{}",
            response.error.unwrap_or_else(|| "request failed".into())
        )
    }
}

pub fn describe() -> Result<Value> {
    request("describe", Value::Null)
}

pub fn action(action: &str, args: &Value) -> Result<Value> {
    request("action", json!({ "action": action, "args": args }))
}

pub fn apply_window(json_text: &str) -> Result<()> {
    let def: WindowDef =
        serde_json::from_str(json_text).context("parsing the window definition")?;
    request("window.set", json!({ "definition": def }))?;
    Ok(())
}

pub fn open_window(def: &WindowDef) -> Result<Value> {
    request("window.open", json!({ "definition": def }))
}

pub fn focus() -> Result<Value> {
    request("window.focus", Value::Null)
}

pub fn raw(text: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(text).context("parsing the request")?;
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("action")
        .to_string();
    let params = value
        .get("params")
        .cloned()
        .unwrap_or_else(|| value.clone());
    request(&method, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_socket_is_kept_and_a_stale_one_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        let live = claim(&path).unwrap();
        let held = identity(&path);
        let error = claim(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert_eq!(identity(&path), held);
        drop(live);
        claim(&path).unwrap();
        assert!(UnixStream::connect(&path).is_err());
    }
}
