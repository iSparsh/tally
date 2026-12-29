use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use rune::Icon;
use serde_json::{Map, Value};
use tally_core::listing::Entries;
use tally_core::location::Location;
use tally_core::operations::{OpReport, Progress};
use tally_core::plugins::{
    ActionDef, CancelHandle, MenuSurface, Outcome, PluginError, PluginRecord, PluginSource,
    PluginStore, PreviewContent, Request, SelectionContext, SendTarget, SettingValue, discover,
    full_action_id, split_action_id,
};

use crate::actions;
use crate::diagnostics::ErrorReport;
use crate::lucide;
use crate::services::{OpEvent, Services};
use crate::state::{Dialog, Pane, Ui};

pub const INLINE_MENU_LIMIT: usize = 3;
const NON_UTF8_ERROR: &str = "This plugin cannot open files whose names are not valid UTF-8.";

#[derive(Clone, Debug, Default)]
pub struct PluginCatalog {
    pub store: PluginStore,
    pub store_error: Option<String>,
    pub records: Vec<PluginRecord>,
    pub runtime_errors: HashMap<String, String>,
    pub watched_dirs: Vec<PathBuf>,
}

impl PluginCatalog {
    pub fn load() -> Self {
        let loaded = PluginStore::load_checked();
        let records = discover(&loaded.store);
        let watched_dirs = Self::compute_watched_dirs(&records);
        Self {
            store: loaded.store,
            store_error: loaded.error,
            records,
            runtime_errors: HashMap::new(),
            watched_dirs,
        }
    }

    pub fn compute_watched_dirs(records: &[PluginRecord]) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let plugins_dir = tally_core::plugins::plugins_dir();
        if plugins_dir.is_dir() {
            dirs.push(plugins_dir);
        }
        let scripts_dir = tally_core::plugins::scripts_dir();
        if scripts_dir.is_dir() {
            dirs.push(scripts_dir);
        }
        for record in records {
            if let PluginSource::Folder(dir) = &record.source {
                dirs.push(dir.clone());
            }
        }
        dirs
    }

    pub fn record(&self, id: &str) -> Option<&PluginRecord> {
        self.records.iter().find(|r| r.id == id)
    }

    pub fn record_by_path(&self, path: &Path) -> Option<&PluginRecord> {
        self.records.iter().find(|r| r.source.path() == path)
    }

    pub fn row_error<'a>(&'a self, record: &'a PluginRecord) -> Option<&'a str> {
        record
            .problem
            .as_deref()
            .or_else(|| self.runtime_errors.get(&record.id).map(String::as_str))
    }

    pub fn has_any_enabled_actions(&self) -> bool {
        self.records
            .iter()
            .any(|r| r.usable() && r.manifest.as_ref().is_some_and(|m| !m.actions.is_empty()))
    }

    pub fn all_enabled_actions(&self) -> Vec<PluginActionInfo> {
        let mut out = Vec::new();
        for record in &self.records {
            if !record.usable() {
                continue;
            }
            let Some(manifest) = &record.manifest else {
                continue;
            };
            for action in &manifest.actions {
                out.push(PluginActionInfo {
                    full_id: full_action_id(&record.id, &action.id),
                    plugin_id: record.id.clone(),
                    action_id: action.id.clone(),
                    plugin_name: record.name.clone(),
                    label: action.label.clone(),
                    description: if action.description.is_empty() {
                        manifest.description.clone()
                    } else {
                        action.description.clone()
                    },
                    icon: icon_for(
                        action.icon.as_deref().or(manifest.icon.as_deref()),
                        record.source.is_script(),
                    ),
                });
            }
        }
        out
    }

    pub fn matching_actions(&self, ctx: &SelectionContext<'_>) -> Vec<PluginActionInfo> {
        let mut out = Vec::new();
        for record in &self.records {
            if !record.usable() {
                continue;
            }
            let Some(manifest) = &record.manifest else {
                continue;
            };
            let settings = record.settings_for(&self.store);
            for action in &manifest.actions {
                if action.matches(ctx, &settings) {
                    out.push(PluginActionInfo {
                        full_id: full_action_id(&record.id, &action.id),
                        plugin_id: record.id.clone(),
                        action_id: action.id.clone(),
                        plugin_name: record.name.clone(),
                        label: action.label.clone(),
                        description: if action.description.is_empty() {
                            manifest.description.clone()
                        } else {
                            action.description.clone()
                        },
                        icon: icon_for(
                            action.icon.as_deref().or(manifest.icon.as_deref()),
                            record.source.is_script(),
                        ),
                    });
                }
            }
        }
        out
    }

    pub fn preview_for(
        &self,
        path: &Path,
        mime: Option<&str>,
    ) -> Option<(PluginRecord, Map<String, Value>)> {
        for record in &self.records {
            if !record.usable() {
                continue;
            }
            let Some(manifest) = &record.manifest else {
                continue;
            };
            if manifest.preview_matches(path, mime) {
                let settings = manifest.settings_json(self.store.settings.get(&record.id));
                return Some((record.clone(), settings));
            }
        }
        None
    }

    pub fn watched_dirs(&self) -> &[PathBuf] {
        &self.watched_dirs
    }
}

#[derive(Clone, Debug)]
pub struct PluginActionInfo {
    pub full_id: String,
    pub plugin_id: String,
    pub action_id: String,
    pub plugin_name: String,
    pub label: String,
    pub description: String,
    pub icon: &'static Icon,
}

#[derive(Clone, Debug)]
pub struct SendChoice {
    pub plugin_id: String,
    pub provider_label: String,
    pub target: SendTarget,
    pub icon: &'static Icon,
}

pub fn icon_for(name: Option<&str>, is_script: bool) -> &'static Icon {
    let fallback = if is_script {
        &lucide::FILE_CODE
    } else {
        &lucide::PLUG
    };
    let Some(name) = name else {
        return fallback;
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "hash" => &lucide::HASH,
        "image" => &lucide::IMAGE,
        "file-code" | "code" => &lucide::FILE_CODE,
        "file-text" | "file" => &lucide::FILE_TEXT,
        "folder" => &lucide::FOLDER,
        "folder-open" => &lucide::FOLDER_OPEN,
        "terminal" => &lucide::TERMINAL,
        "globe" | "network" => &lucide::GLOBE,
        "server" => &lucide::SERVER,
        "archive" => &lucide::ARCHIVE,
        "download" => &lucide::DOWNLOAD,
        "copy" => &lucide::COPY,
        "play" => &lucide::PLAY,
        "link" => &lucide::LINK,
        "info" => &lucide::INFO,
        "search" => &lucide::SEARCH,
        "plug" => &lucide::PLUG,
        "shield" => &lucide::SHIELD,
        "type" => &lucide::TYPE,
        "route" => &lucide::ROUTE,
        "scissors" => &lucide::SCISSORS,
        "check" => &lucide::CHECK,
        "plus" => &lucide::PLUS,
        "eye" => &lucide::EYE,
        "lock" => &lucide::LOCK,
        "trash" | "trash-2" => &lucide::TRASH_2,
        "video" | "film" => &lucide::VIDEO,
        "music" | "audio" => &lucide::MUSIC,
        "sliders" => &lucide::SLIDERS_HORIZONTAL,
        "drive" | "hard-drive" => &lucide::HARD_DRIVE,
        "usb" => &lucide::USB,
        "users" => &lucide::USERS,
        "user" => &lucide::USER,
        "monitor" => &lucide::MONITOR,
        "wifi" => &lucide::WIFI,
        "cloud" => &lucide::CLOUD,
        _ => fallback,
    }
}

#[derive(Default)]
pub struct MenuMatches {
    file: Option<HeldMatches>,
    background: Option<HeldMatches>,
}

struct HeldMatches {
    catalog: u64,
    folder: PathBuf,
    entries: Weak<Entries>,
    selection: u64,
    cursor: Option<PathBuf>,
    filling: bool,
    actions: Vec<PluginActionInfo>,
}

impl HeldMatches {
    fn new(catalog: u64, folder: &Path, pane: &Pane, actions: Vec<PluginActionInfo>) -> Self {
        Self {
            catalog,
            folder: folder.to_path_buf(),
            entries: Arc::downgrade(&pane.entries),
            selection: pane.selection.revision(),
            cursor: pane.cursor.clone(),
            filling: pane.filling(),
            actions,
        }
    }

    fn answers(&self, catalog: u64, folder: &Path, pane: &Pane) -> bool {
        self.catalog == catalog
            && self.selection == pane.selection.revision()
            && self.filling == pane.filling()
            && std::ptr::eq(self.entries.as_ptr(), Arc::as_ptr(&pane.entries))
            && self.cursor == pane.cursor
            && self.folder == folder
    }
}

pub fn matching_menu_actions(s: &Ui, surface: MenuSurface) -> Vec<PluginActionInfo> {
    if s.chooser.is_some() {
        return Vec::new();
    }
    let pane = s.pane();
    let Some(folder) = pane.location.native_path() else {
        return Vec::new();
    };
    let catalog = s.services.plugins();
    let revision = s.services.plugins_stamp();
    let mut matches = pane.menu_matches.lock();
    let held = match surface {
        MenuSurface::File => &mut matches.file,
        MenuSurface::Background => &mut matches.background,
    };
    if let Some(held) = held
        && held.answers(revision, folder, pane)
    {
        return held.actions.clone();
    }
    let actions = match_menu_actions(s, &catalog, surface, folder);
    *held = Some(HeldMatches::new(revision, folder, pane, actions.clone()));
    actions
}

fn match_menu_actions(
    s: &Ui,
    catalog: &PluginCatalog,
    surface: MenuSurface,
    folder: &Path,
) -> Vec<PluginActionInfo> {
    let has_surface_actions = catalog.records.iter().any(|r| {
        r.usable()
            && r.manifest
                .as_ref()
                .is_some_and(|m| m.actions.iter().any(|a| a.menus.contains(&surface)))
    });
    if !has_surface_actions {
        return Vec::new();
    }
    let (paths, has_folder, mimes) = match surface {
        MenuSurface::File => {
            let paths = selection_paths_for_menu(s);
            let mut has_folder = false;
            let mut mimes = Vec::with_capacity(paths.len());
            let pane = s.pane();
            for path in &paths {
                let mime = match pane.entry(path) {
                    Some(entry) => {
                        has_folder |= entry.is_dir_like();
                        entry.mime().map(str::to_owned)
                    }
                    None => tally_core::xdg::filename_mime(path),
                };
                mimes.push(mime);
            }
            (paths, has_folder, mimes)
        }
        MenuSurface::Background => (Vec::new(), false, Vec::new()),
    };
    let ctx = SelectionContext {
        surface,
        folder: Some(folder),
        paths: &paths,
        has_folder,
        mimes: &mimes,
    };
    catalog.matching_actions(&ctx)
}

fn selection_paths_for_menu(s: &Ui) -> Vec<PathBuf> {
    let pane = s.pane();
    let mut paths: Vec<PathBuf> = pane
        .selection
        .iter()
        .filter(|path| path.is_absolute())
        .collect();
    if paths.is_empty()
        && let Some(cursor) = pane.cursor.as_ref().filter(|p| p.is_absolute())
    {
        paths.push(cursor.clone());
    }
    paths
}

fn utf8_path(path: &Path) -> Result<String, PluginError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| PluginError::plain(NON_UTF8_ERROR))
}

fn utf8_paths(paths: &[PathBuf]) -> Result<Vec<String>, PluginError> {
    paths.iter().map(|p| utf8_path(p)).collect()
}

pub fn invoke_by_full_id(ui: &mut Ui, full_id: &str) -> bool {
    let Some((plugin_id, action_id)) = split_action_id(full_id) else {
        return false;
    };
    let surface = {
        let catalog = ui.services.plugins();
        let Some(record) = catalog.record(plugin_id) else {
            return false;
        };
        if !record.usable() {
            return false;
        }
        let Some(manifest) = &record.manifest else {
            return false;
        };
        let Some(action) = manifest.action_by_id(action_id) else {
            return false;
        };
        if action.menus.contains(&MenuSurface::File) {
            let paths = selection_paths_for_menu(ui);
            if !paths.is_empty() || !action.menus.contains(&MenuSurface::Background) {
                MenuSurface::File
            } else {
                MenuSurface::Background
            }
        } else {
            MenuSurface::Background
        }
    };
    invoke_action(ui, plugin_id, action_id, surface, None);
    true
}

pub fn invoke_action(
    ui: &mut Ui,
    plugin_id: &str,
    action_id: &str,
    surface: MenuSurface,
    provided_input: Option<String>,
) {
    if ui.chooser.is_some() {
        return;
    }
    let (record, action, settings_map, settings_json) = {
        let catalog = ui.services.plugins();
        let Some(record) = catalog.record(plugin_id).cloned() else {
            return;
        };
        let Some(manifest) = record.manifest.clone() else {
            return;
        };
        let Some(action) = manifest.action_by_id(action_id).cloned() else {
            return;
        };
        let settings_map = record.settings_for(&catalog.store);
        let settings_json = manifest.settings_json(catalog.store.settings.get(&record.id));
        (record, action, settings_map, settings_json)
    };
    let folder = ui.pane().location.native_path().map(Path::to_path_buf);
    let paths = match surface {
        MenuSurface::File => selection_paths_for_menu(ui),
        MenuSurface::Background => Vec::new(),
    };
    if !selection_matches(
        &action,
        ui,
        surface,
        folder.as_deref(),
        &paths,
        &settings_map,
    ) {
        actions::toast(
            ui,
            &format!("{} isn’t available for this selection", action.label),
            None,
        );
        return;
    }
    if let Some(input_def) = &action.input
        && provided_input.is_none()
    {
        if ui.dialog.is_some() {
            return;
        }
        ui.dialog = Some(Dialog::PluginInput {
            plugin_id: record.id.clone(),
            action_id: action.id.clone(),
            input: input_def.clone(),
            edit: rune::TextEdit::new(""),
            paths,
            folder,
            surface,
            error: None,
        });
        return;
    }
    start_action_job(
        ui,
        record,
        action,
        paths,
        folder,
        settings_json,
        provided_input,
    );
}

pub fn submit_input(ui: &mut Ui) {
    let Some(Dialog::PluginInput {
        plugin_id,
        action_id,
        input,
        edit,
        paths,
        folder,
        surface,
        error,
        ..
    }) = &mut ui.dialog
    else {
        return;
    };
    let value = edit.text.trim().to_owned();
    if value.is_empty() {
        *error = Some("Enter a value first.".to_owned());
        return;
    }
    if value.chars().count() > input.max_chars {
        *error = Some(format!("Keep this under {} characters.", input.max_chars));
        return;
    }
    if tally_core::plugins::manifest::has_forbidden_chars(&value) {
        *error = Some("Remove control characters before running.".to_owned());
        return;
    }
    let plugin_id = plugin_id.clone();
    let action_id = action_id.clone();
    let paths = paths.clone();
    let folder = folder.clone();
    let surface = *surface;
    ui.dialog = None;

    let (record, action, settings_map, settings_json) = {
        let catalog = ui.services.plugins();
        let Some(record) = catalog.record(&plugin_id).cloned() else {
            return;
        };
        let Some(manifest) = record.manifest.clone() else {
            return;
        };
        let Some(action) = manifest.action_by_id(&action_id).cloned() else {
            return;
        };
        let settings_map = record.settings_for(&catalog.store);
        let settings_json = manifest.settings_json(catalog.store.settings.get(&record.id));
        (record, action, settings_map, settings_json)
    };
    if !selection_matches(
        &action,
        ui,
        surface,
        folder.as_deref(),
        &paths,
        &settings_map,
    ) {
        actions::toast(
            ui,
            &format!("{} isn’t available for this selection", action.label),
            None,
        );
        return;
    }
    start_action_job(
        ui,
        record,
        action,
        paths,
        folder,
        settings_json,
        Some(value),
    );
}

fn selection_matches(
    action: &ActionDef,
    ui: &Ui,
    surface: MenuSurface,
    folder: Option<&Path>,
    paths: &[PathBuf],
    settings: &BTreeMap<String, SettingValue>,
) -> bool {
    let needs_folder_scan =
        surface == MenuSurface::File && (!action.folders || !action.mime.is_empty());
    let needs_mimes = surface == MenuSurface::File && !action.mime.is_empty();
    let mut has_folder = false;
    let mut mimes = Vec::with_capacity(if needs_mimes { paths.len() } else { 0 });
    if needs_folder_scan {
        let pane = ui.pane();
        for path in paths {
            let entry = pane.entry(path);
            let is_dir = entry.is_some_and(|entry| entry.is_dir_like());
            has_folder |= is_dir;
            if needs_mimes {
                let mime = match entry {
                    Some(entry) => entry.mime().map(str::to_owned),
                    None => tally_core::xdg::filename_mime(path),
                };
                mimes.push(mime);
            }
        }
    }
    let ctx = SelectionContext {
        surface,
        folder,
        paths,
        has_folder,
        mimes: &mimes,
    };
    action.matches(&ctx, settings)
}

enum PluginJobKind {
    Script { cwd: PathBuf, input: Option<String> },
    Request(Request),
}

fn clean_job_label(label: &str) -> String {
    let trimmed = label
        .trim()
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim();
    if trimmed.is_empty() {
        label.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn clean_job_note(message: Option<&str>) -> Option<String> {
    let text = crate::diagnostics::sanitize_toast_text(message?);
    (!text.is_empty()).then_some(text)
}

fn spawn_plugin_job(
    ui: &mut Ui,
    record: PluginRecord,
    label: String,
    paths: Vec<PathBuf>,
    kind: PluginJobKind,
) {
    let label = clean_job_label(&label);
    let job_id = crate::services::next_id();
    let cancel = CancelHandle::new();
    let cancel_on_quit = !matches!(kind, PluginJobKind::Script { .. });
    ui.services
        .register_plugin_cancel(job_id, cancel.clone(), cancel_on_quit);
    actions::track_plugin_job(ui, job_id, &label, &paths);

    let window = ui.id;
    let services = ui.services.clone();
    let location = ui.pane().location.clone();
    let err_record = record.clone();
    let err_label = label.clone();

    let spawned = std::thread::Builder::new()
        .name("tally-plugin".into())
        .spawn(move || {
            run_plugin_job(
                &services, window, job_id, record, label, paths, location, kind, cancel,
            );
        });
    if let Err(error) = spawned {
        abort_unstarted_job(ui, job_id, &err_label, &err_record, error);
    }
}

fn abort_unstarted_job(
    ui: &mut Ui,
    job_id: u64,
    label: &str,
    record: &PluginRecord,
    error: std::io::Error,
) {
    ui.services.unregister_plugin_cancel(job_id);
    ui.jobs.retain(|job| job.id != job_id);
    deliver_error_now(
        ui,
        label,
        record,
        PluginError::plain(format!("Could not start worker thread: {error}")),
    );
}

#[allow(clippy::too_many_arguments)]
fn run_plugin_job(
    services: &Arc<Services>,
    window: u64,
    job_id: u64,
    record: PluginRecord,
    label: String,
    paths: Vec<PathBuf>,
    location: Location,
    kind: PluginJobKind,
    cancel: CancelHandle,
) {
    services.push_plugin_op(
        window,
        job_id,
        OpEvent::Started {
            destination: None,
            items: paths.clone(),
        },
    );
    let plugin_id = record.id.clone();

    let result = match kind {
        PluginJobKind::Script { cwd, input } => {
            tally_core::plugins::run_script(&record, &paths, &cwd, input.as_deref(), &cancel).map(
                |res| Outcome::Done {
                    message: res.message,
                    copy: res.copy,
                },
            )
        }
        PluginJobKind::Request(request) => {
            let mut report_progress = |update: tally_core::plugins::ProgressUpdate| {
                let progress = Progress {
                    operation: label.clone(),
                    done_items: update.done,
                    total_items: update.total,
                    current: PathBuf::from(update.message),
                    paused: false,
                    ..Progress::default()
                };
                services.push_plugin_op(window, job_id, OpEvent::Progress(progress));
            };
            tally_core::plugins::call(&record, &request, "done", &cancel, &mut report_progress)
        }
    };

    match result {
        Ok(Outcome::Done { message, copy }) => {
            services.clear_plugin_error(&plugin_id);
            deliver_success(services, window, job_id, &label, message, copy);
            finish_job(services, window, job_id, &label, false, None);
        }
        Ok(Outcome::OperationError(message)) => {
            services.clear_plugin_error(&plugin_id);
            finish_failed_job(
                services,
                window,
                job_id,
                &label,
                &location,
                &record,
                PluginError::plain(message),
            );
        }
        Ok(_) => {
            finish_job(services, window, job_id, &label, false, None);
        }
        Err(error) => {
            if error.cancelled {
                finish_job(services, window, job_id, &label, true, None);
            } else {
                services.record_plugin_error(&plugin_id, error.message.clone());
                finish_failed_job(services, window, job_id, &label, &location, &record, error);
            }
        }
    }
    services.unregister_plugin_cancel(job_id);
}

fn start_action_job(
    ui: &mut Ui,
    record: PluginRecord,
    action: ActionDef,
    paths: Vec<PathBuf>,
    folder: Option<PathBuf>,
    settings: Map<String, Value>,
    input: Option<String>,
) {
    let kind = if record.source.is_script() {
        let cwd = folder
            .unwrap_or_else(|| tally_core::xdg::home_dir().unwrap_or_else(|| PathBuf::from("/")));
        PluginJobKind::Script { cwd, input }
    } else {
        let utf8_selected = match utf8_paths(&paths) {
            Ok(list) => list,
            Err(error) => {
                deliver_error_now(ui, &action.label, &record, error);
                return;
            }
        };
        let utf8_folder = match folder.as_deref().map(utf8_path).transpose() {
            Ok(dir) => dir,
            Err(error) => {
                deliver_error_now(ui, &action.label, &record, error);
                return;
            }
        };
        let input_map = match (&action.input, input) {
            (Some(def), Some(val)) => {
                let mut map = Map::new();
                map.insert(def.key.clone(), Value::String(val));
                Some(map)
            }
            _ => None,
        };
        PluginJobKind::Request(Request::Run {
            action: action.id,
            paths: utf8_selected,
            folder: utf8_folder,
            settings,
            input: input_map,
        })
    };
    spawn_plugin_job(ui, record, action.label, paths, kind);
}

pub fn fetch_send_targets(ui: &mut Ui, generation: u64) -> Option<CancelHandle> {
    if ui.chooser.is_some() {
        return None;
    }
    let catalog = ui.services.plugins();
    let providers: Vec<(PluginRecord, String, &'static Icon, Map<String, Value>)> = catalog
        .records
        .iter()
        .filter(|r| r.usable())
        .filter_map(|r| {
            let manifest = r.manifest.as_ref()?;
            let send = manifest.send.as_ref()?;
            let icon = icon_for(send.icon.as_deref().or(manifest.icon.as_deref()), false);
            let settings = manifest.settings_json(catalog.store.settings.get(&r.id));
            Some((r.clone(), send.label.clone(), icon, settings))
        })
        .collect();
    drop(catalog);
    if providers.is_empty() {
        return None;
    }
    let cancel = CancelHandle::new();
    let remaining = Arc::new(std::sync::atomic::AtomicUsize::new(providers.len()));
    let window = ui.id;
    for (record, provider_label, default_icon, settings) in providers {
        let services = ui.services.clone();
        let worker_services = services.clone();
        let cancel = cancel.clone();
        let remaining = remaining.clone();
        services.background(move || {
            let services = worker_services;
            let mut choices = Vec::new();
            let mut errors = Vec::new();
            if !cancel.is_cancelled() {
                let request = Request::Targets { settings };
                let mut ignore = |_| {};
                match tally_core::plugins::call(&record, &request, "targets", &cancel, &mut ignore)
                {
                    Ok(Outcome::Targets(found)) => {
                        services.clear_plugin_error(&record.id);
                        for target in found {
                            let icon = target
                                .icon
                                .as_deref()
                                .map(|name| icon_for(Some(name), false))
                                .unwrap_or(default_icon);
                            choices.push(SendChoice {
                                plugin_id: record.id.clone(),
                                provider_label: provider_label.clone(),
                                target,
                                icon,
                            });
                        }
                    }
                    Ok(Outcome::OperationError(msg)) => {
                        errors.push(format!("{provider_label}: {msg}"));
                    }
                    Ok(_) => {}
                    Err(err) => {
                        if !err.cancelled {
                            services.record_plugin_error(&record.id, err.message.clone());
                            errors.push(format!("{provider_label}: {}", err.message));
                        }
                    }
                }
            }
            let done = remaining.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1;
            if !cancel.is_cancelled() {
                services.push_followup(window, move |ui, _| {
                    crate::nearby::append_plugin_send_targets(
                        ui, generation, choices, errors, done,
                    );
                });
            }
        });
    }
    Some(cancel)
}

pub fn send_to_target(
    ui: &mut Ui,
    plugin_id: String,
    target_id: String,
    target_label: String,
    paths: Vec<PathBuf>,
) {
    let catalog = ui.services.plugins();
    let Some(record) = catalog.record(&plugin_id).cloned() else {
        return;
    };
    let Some(manifest) = record.manifest.clone() else {
        return;
    };
    let settings = manifest.settings_json(catalog.store.settings.get(&record.id));
    drop(catalog);

    let label = format!("Send to {target_label}");
    let utf8_selected = match utf8_paths(&paths) {
        Ok(list) => list,
        Err(error) => {
            deliver_error_now(ui, &label, &record, error);
            return;
        }
    };
    let request = Request::Send {
        target: target_id,
        paths: utf8_selected,
        settings,
    };
    spawn_plugin_job(ui, record, label, paths, PluginJobKind::Request(request));
}

pub fn preview_for_glance(
    services: &Services,
    path: &Path,
    mime: Option<&str>,
    px: u32,
    cancel: &CancelHandle,
) -> Option<Result<PreviewContent, String>> {
    let (record, settings) = {
        let catalog = services.plugins();
        catalog.preview_for(path, mime)?
    };
    match tally_core::plugins::run_preview(&record, path, px, px, settings, cancel) {
        Ok(content) => {
            services.clear_plugin_error(&record.id);
            Some(Ok(content))
        }
        Err(error) => {
            if !error.cancelled {
                services.record_plugin_error(&record.id, error.message.clone());
            }
            Some(Err(error.message))
        }
    }
}

fn finish_job(
    services: &Services,
    window: u64,
    job_id: u64,
    label: &str,
    cancelled: bool,
    failed: Option<(PathBuf, String)>,
) {
    let mut report = OpReport {
        operation: label.to_owned(),
        cancelled,
        ..OpReport::default()
    };
    if let Some(entry) = failed {
        report.failed.push(entry);
    }
    services.push_plugin_op(
        window,
        job_id,
        OpEvent::Done {
            report: Box::new(report),
        },
    );
}

fn deliver_success(
    services: &Arc<Services>,
    window: u64,
    job_id: u64,
    label: &str,
    message: Option<String>,
    copy: Option<String>,
) {
    let label = label.to_owned();
    let note = clean_job_note(message.as_deref());
    services.push_followup(window, move |ui, tx| {
        if let Some(job) = ui.jobs.iter_mut().find(|j| j.id == job_id) {
            job.note = note;
        }
        if let Some(text) = copy {
            tx.copy(text);
        }
        if let Some(msg) = message {
            actions::toast(ui, &msg, None);
        } else if label.starts_with("Send to ") {
            actions::toast(ui, &label, Some("Finished.".to_owned()));
        }
    });
}

fn build_error_report(
    label: &str,
    location: &Location,
    record: &PluginRecord,
    error: PluginError,
) -> ErrorReport {
    let title = format!("{label} failed");
    let mut report = ErrorReport::new(title, error.message)
        .operation(label)
        .location(location)
        .target_path(record.source.path());
    if let Some(detail) = error.detail {
        for line in detail.lines().take(20) {
            if !line.trim().is_empty() {
                report.push_item_str(None, line);
            }
        }
    }
    report
}

fn deliver_error_now(ui: &mut Ui, label: &str, record: &PluginRecord, error: PluginError) {
    let location = ui.pane().location.clone();
    actions::error_toast(ui, build_error_report(label, &location, record, error));
}

fn finish_failed_job(
    services: &Arc<Services>,
    window: u64,
    job_id: u64,
    label: &str,
    location: &Location,
    record: &PluginRecord,
    error: PluginError,
) {
    let diagnostic = build_error_report(label, location, record, error);
    let reason = diagnostic.summary.clone();
    let path = record.source.path().to_path_buf();
    let note = reason.clone();
    services.push_followup(window, move |ui, _| {
        if let Some(job) = ui.jobs.iter_mut().find(|j| j.id == job_id) {
            job.note = Some(note);
            job.diagnostic = Some(diagnostic.clone());
        }
        actions::error_toast(ui, diagnostic);
    });
    finish_job(services, window, job_id, label, false, Some((path, reason)));
}

pub fn open_plugins_folder(ui: &mut Ui) {
    let dir = tally_core::plugins::plugins_dir();
    let target = dir.clone();
    ui.services.offload(
        ui.id,
        move || std::fs::create_dir_all(&target),
        move |ui, _, made| match made {
            Ok(()) => {
                ui.dialog = None;
                ui.settings = None;
                ui.add_tabs([Location::local(dir)], true);
                ui.services.refresh_plugins();
            }
            Err(e) => actions::error_for_path(
                ui,
                "Could not open the plugins folder",
                &dir,
                e.to_string(),
                Some("Open"),
            ),
        },
    );
}

#[cfg(test)]
mod tests {
    use crate::scripts::write_exec;
    use std::fs;
    use std::path::PathBuf;

    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use tally_core::config::ViewMode;
    use tally_core::location::Location;
    use tally_core::plugins::{MenuSurface, PreviewContent, SettingValue, validate_path};

    use super::*;
    use crate::state::{ChooserState, Dialog, FocusArea, Ui, pane_focus_key};

    const FRAME_SIZE: (f32, f32) = (1280.0, 800.0);
    const FRAME_STEP: f64 = 0.05;

    fn install_fixture_plugins() -> (PathBuf, PathBuf) {
        let plugins_root = tally_core::plugins::plugins_dir();
        let scripts_root = tally_core::plugins::scripts_dir();
        fs::create_dir_all(&plugins_root).unwrap();
        fs::create_dir_all(&scripts_root).unwrap();

        write_exec(
            &scripts_root.join("copy-sha256.py"),
            r#"#!/usr/bin/python3
# tally.name = Copy SHA-256
# tally.description = Copy the SHA-256 checksum of the selected file.
# tally.icon = hash
# tally.min = 1
# tally.max = 1
# tally.folders = false
# tally.output = copy
import hashlib, sys
with open(sys.argv[1], 'rb') as fh:
    print(hashlib.sha256(fh.read()).hexdigest())
"#,
        );

        write_exec(
            &plugins_root.join("fail-check.py"),
            r#"#!/usr/bin/python3
# tally.name = Verify Checksum
# tally.description = Checks a file against an expected digest.
# tally.icon = shield
# tally.min = 1
# tally.output = toast
import sys
sys.stderr.write('checksum mismatch on target file\nexpected abcdef123456\n')
sys.exit(1)
"#,
        );

        let img_dir = plugins_root.join("image-tools");
        fs::create_dir_all(&img_dir).unwrap();
        fs::write(
            img_dir.join("plugin.toml"),
            r#"schema = 1
name = "Image Tools"
version = "1.2.0"
author = "Tally Examples"
description = "Resize, strip metadata, and export images."
icon = "image"
run = "run.py"
access = ["selection", "write:selection"]

[[settings]]
key = "keep_original"
label = "Keep original file"
hint = "Write resized output beside the original."
type = "bool"
default = true

[[settings]]
key = "quality"
label = "Export quality"
hint = "Higher quality produces larger files."
type = "int"
default = 85
min = 10
max = 100
step = 5
unit = "%"

[[settings]]
key = "suffix"
label = "Filename suffix"
hint = "Added before the file extension."
type = "string"
default = "-web"
placeholder = "-resized"

[[settings]]
key = "format"
label = "Output format"
hint = "Format used for exported images."
type = "choice"
default = "webp"

[[settings.options]]
value = "png"
label = "PNG"

[[settings.options]]
value = "webp"
label = "WebP"

[[settings.options]]
value = "jpeg"
label = "JPEG"

[[actions]]
id = "resize"
label = "Resize Image…"
description = "Resize selected images to a target width."
icon = "image"
menus = ["file"]
min_items = 1
folders = false
mime = ["image/*"]

[actions.input]
key = "width"
title = "Resize Image"
label = "Width in pixels"
placeholder = "1280"
submit = "Resize"

[[actions]]
id = "strip-exif"
label = "Strip Metadata"
description = "Remove EXIF tags from selected images."
icon = "shield"
menus = ["file"]
min_items = 1
folders = false
mime = ["image/*"]

[[actions]]
id = "export-web"
label = "Export for Web"
description = "Convert images using your saved format and quality."
icon = "download"
menus = ["file"]
min_items = 1
folders = false
mime = ["image/*"]

[[actions]]
id = "copy-dimensions"
label = "Copy Image Info"
description = "Report dimensions and settings for selected images."
icon = "info"
menus = ["file"]
min_items = 1
folders = false
mime = ["image/*"]
"#,
        )
        .unwrap();
        write_exec(
            &img_dir.join("run.py"),
            r#"#!/usr/bin/python3
import json, sys
req = json.loads(sys.stdin.readline())
action = req.get('action', '')
settings = req.get('settings', {})
inp = req.get('input') or {}
print(json.dumps({'op': 'progress', 'done': 1, 'total': 2, 'message': 'Processing image'}), flush=True)
print(json.dumps({'op': 'progress', 'done': 2, 'total': 2, 'message': 'Finishing'}), flush=True)
msg = f"{action} width={inp.get('width', '')} quality={settings.get('quality')} format={settings.get('format')}"
print(json.dumps({'op': 'done', 'message': msg}), flush=True)
"#,
        );

        let share_dir = plugins_root.join("quick-share");
        fs::create_dir_all(&share_dir).unwrap();
        fs::write(
            share_dir.join("plugin.toml"),
            r#"schema = 1
name = "Quick Share"
version = "0.4.0"
author = "Tally Examples"
description = "Send selected files to nearby devices."
icon = "globe"
run = "run.py"
access = ["selection", "network"]

[send]
label = "Quick Share"
icon = "globe"
"#,
        )
        .unwrap();
        write_exec(
            &share_dir.join("run.py"),
            r#"#!/usr/bin/python3
import json, sys
req = json.loads(sys.stdin.readline())
if req['op'] == 'targets':
    print(json.dumps({'op': 'targets', 'targets': [
        {'id': 'studio-mac', 'label': 'Studio Workstation', 'detail': 'On local network', 'icon': 'monitor', 'ready': True},
        {'id': 'field-tablet', 'label': 'Field Tablet', 'detail': 'Offline', 'icon': 'server', 'ready': False}
    ]}), flush=True)
elif req['op'] == 'send':
    print(json.dumps({'op': 'progress', 'done': 1, 'total': 1, 'message': 'Sending file'}), flush=True)
    print(json.dumps({'op': 'done', 'message': f"Sent {len(req.get('paths', []))} file to {req['target']}"}), flush=True)
"#,
        );

        let preview_dir = plugins_root.join("data-inspector");
        fs::create_dir_all(&preview_dir).unwrap();
        fs::write(
            preview_dir.join("plugin.toml"),
            r#"schema = 1
name = "Data Inspector"
version = "1.0.0"
author = "Tally Examples"
description = "Quick Look summary for .tallydata files."
icon = "eye"
run = "run.py"
timeout_secs = 4

[preview]
extensions = ["tallydata"]
output = "text"
"#,
        )
        .unwrap();
        write_exec(
            &preview_dir.join("run.py"),
            r#"#!/usr/bin/python3
import json, sys
req = json.loads(sys.stdin.readline())
with open(req['path'], 'r', encoding='utf-8') as fh:
    body = fh.read()
lines = body.splitlines()
print(json.dumps({'op': 'preview', 'text': f'Records: {len(lines)}\n{body}'}), flush=True)
"#,
        );

        let disabled_dir = plugins_root.join("notes-export");
        fs::create_dir_all(&disabled_dir).unwrap();
        fs::write(
            disabled_dir.join("plugin.toml"),
            r#"schema = 1
name = "Notes Export"
version = "0.2.0"
description = "Bundle selected markdown files into one note."
icon = "file-text"
run = "run.py"

[[actions]]
id = "bundle"
label = "Bundle Notes"
menus = ["file"]
"#,
        )
        .unwrap();
        write_exec(
            &disabled_dir.join("run.py"),
            "#!/usr/bin/python3\nimport json\nprint(json.dumps({'op': 'done', 'message': 'Bundled'}))\n",
        );

        let broken_dir = plugins_root.join("broken-plugin");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(
            broken_dir.join("plugin.toml"),
            "schema = 1\nname = \"Broken\n",
        )
        .unwrap();

        (plugins_root, scripts_root)
    }

    struct TestApp {
        rt: Runtime<Ui>,
        dir: tempfile::TempDir,
        photo: PathBuf,
        folder: PathBuf,
        data_file: PathBuf,
    }

    impl TestApp {
        fn new(dark: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("Assets");
            fs::create_dir_all(&folder).unwrap();
            let photo = dir.path().join("photo.png");
            fs::write(&photo, b"fake-png-content-for-hash").unwrap();
            let note = dir.path().join("notes.txt");
            fs::write(&note, "hello tally plugins").unwrap();
            let data_file = dir.path().join("sample.tallydata");
            fs::write(&data_file, "alpha=1\nbeta=2\n").unwrap();

            let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
            ui.window_size = [FRAME_SIZE.0, FRAME_SIZE.1];
            ui.last_frame_size = [FRAME_SIZE.0, FRAME_SIZE.1];
            ui.update_window_info();

            let config = ui.services.config();
            ui.pane_mut().view = ViewMode::List;
            ui.pane_mut().generation += 1;
            let listing = tally_core::listing::list(&ui.pane().location, Default::default());
            ui.pane_mut()
                .apply_listing(listing, Default::default(), &config);
            ui.pane_mut().select_only(photo.clone());
            ui.services.reload_plugins_sync();
            let _ = ui.services.drain(ui.id);

            let initial = pane_focus_key(ui.pane().id);
            let mut rt = Runtime::new(ui, test_view, FRAME_SIZE, Env::new(dark, 1.0));
            rt.on_key = Some(crate::keys::on_key);
            rt.poll = Some(crate::runtime::poll);

            let mut app = Self {
                rt,
                dir,
                photo,
                folder,
                data_file,
            };
            app.frame();
            app.rt.update(move |s, tx| {
                s.focus = FocusArea::View;
                tx.focus(initial, true);
            });
            app.frame();
            app
        }

        fn frame(&mut self) {
            self.rt.frame(FRAME_STEP);
            self.rt.settle_all();
            self.rt.frame(FRAME_STEP);
        }

        fn press(&mut self, key: Key, mods: Mods) {
            self.rt.key(KeyEvent { key, mods });
            self.frame();
        }

        fn poll_until(&mut self, mut predicate: impl FnMut(&Ui) -> bool) -> bool {
            crate::patience::wait("the plugin", || {
                self.frame();
                predicate(&self.rt.state)
            });
            true
        }

        fn capture_and_maybe_save(&mut self, name: &str) -> (u64, u64) {
            self.frame();
            let pixels = self
                .rt
                .capture_subtree_pixels("test-frame")
                .expect("capture test-frame");
            assert_eq!(pixels.size(), (FRAME_SIZE.0 as u32, FRAME_SIZE.1 as u32));
            if let Ok(out_dir) = std::env::var("TALLY_RENDER_DIR")
                && !out_dir.is_empty()
            {
                let out_path = PathBuf::from(out_dir);
                fs::create_dir_all(&out_path).unwrap();
                let file = out_path.join(format!("{name}.png"));
                pixels
                    .with_rgba(|w, h, bytes| {
                        image::save_buffer(&file, bytes, w, h, image::ColorType::Rgba8).unwrap();
                    })
                    .expect("rgba pixels");
            }
            pixels.signature()
        }
    }

    fn test_view(s: &Ui, cx: &mut rune::Cx<Ui>) -> rune::El {
        rune::el()
            .key("test-frame")
            .w_full()
            .h_full()
            .child(crate::view::view(s, cx))
    }

    fn shift() -> Mods {
        Mods {
            shift: true,
            ..Mods::default()
        }
    }

    #[test]
    fn end_to_end_scripts_actions_settings_send_preview_and_errors() {
        crate::isolated_test::run(
            "plugins::tests::end_to_end_scripts_actions_settings_send_preview_and_errors",
            || {
                let (plugins_root, scripts_root) = install_fixture_plugins();
                assert!(validate_path(&plugins_root.join("image-tools")).is_ok());
                assert!(validate_path(&scripts_root.join("copy-sha256.py")).is_ok());
                assert!(validate_path(&plugins_root.join("broken-plugin")).is_err());

                let mut app = TestApp::new(true);
                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "notes-export", false);
                app.frame();

                {
                    let catalog = app.rt.state.services.plugins();
                    assert!(
                        catalog
                            .record("script.copy-sha256")
                            .is_some_and(|r| r.usable())
                    );
                    assert!(catalog.record("notes-export").is_some_and(|r| !r.enabled));
                    assert!(
                        catalog
                            .record("broken-plugin")
                            .is_some_and(|r| r.problem.is_some())
                    );
                }

                let matched = matching_menu_actions(&app.rt.state, MenuSurface::File);
                assert!(matched.len() > INLINE_MENU_LIMIT);

                let folder = app.folder.clone();
                app.rt.update(move |s, _| s.pane_mut().select_only(folder));
                let folder_matched = matching_menu_actions(&app.rt.state, MenuSurface::File);
                assert!(
                    !folder_matched
                        .iter()
                        .any(|a| a.plugin_id == "script.copy-sha256")
                );

                let photo = app.photo.clone();
                app.rt.update(move |s, _| s.pane_mut().select_only(photo));

                app.rt.update(|s, _| {
                    let (reply, _rx) = crossbeam_channel::bounded(1);
                    s.chooser = Some(ChooserState {
                        filter: Arc::new(crate::state::ChooserFilter::default()),
                        open_select: None,
                        request: crate::services::PortalRequest {
                            id: 1,
                            save: false,
                            multiple: false,
                            directory: false,
                            title: "Pick a file".into(),
                            current_folder: None,
                            current_name: None,
                            filters: Vec::new(),
                            current_filter: None,
                            choices: Vec::new(),
                            show_hidden: None,
                            accept_label: None,
                            parent_window: None,
                            files: Vec::new(),
                            modal: false,
                        },
                        reply,
                        name: rune::TextEdit::new(""),
                        name_error: None,
                    });
                });
                assert!(matching_menu_actions(&app.rt.state, MenuSurface::File).is_empty());
                app.rt.update(|s, _| s.chooser = None);

                app.press(Key::Function(10), shift());
                assert!(app.rt.state.context_menu.is_some());
                let menu_items: Vec<String> = app
                    .rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.label)
                    .collect();
                assert!(menu_items.iter().any(|l| l == "Plugins…"));
                assert_eq!(
                    menu_items
                        .iter()
                        .filter(|l| l.eq_ignore_ascii_case("Send To…"))
                        .count(),
                    1
                );
                app.press(Key::Escape, Mods::default());

                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "script.copy-sha256:run"));
                });
                assert!(
                    app.poll_until(|s| {
                        s.jobs.iter().all(|j| !j.running && j.report.is_some())
                            && s.toasts
                                .entries()
                                .iter()
                                .any(|e| e.options.title == "Copied to clipboard")
                    }),
                    "jobs={:?} toasts={:?}",
                    app.rt
                        .state
                        .jobs
                        .iter()
                        .map(|j| (&j.label, j.running, j.report.is_some()))
                        .collect::<Vec<_>>(),
                    app.rt
                        .state
                        .toasts
                        .entries()
                        .iter()
                        .map(|e| (&e.options.title, &e.options.detail))
                        .collect::<Vec<_>>()
                );

                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "script.fail-check:run"));
                });
                assert!(app.poll_until(|s| {
                    s.toasts.entries().iter().any(|e| e.options.error.is_some())
                }));
                let error_report = app
                    .rt
                    .state
                    .toasts
                    .entries()
                    .iter()
                    .find_map(|e| e.options.error.clone())
                    .expect("error report toast");
                assert!(
                    error_report
                        .items
                        .iter()
                        .any(|item| item.message.contains("checksum mismatch"))
                );
                assert!(
                    app.rt
                        .state
                        .services
                        .plugins()
                        .runtime_errors
                        .contains_key("script.fail-check")
                );

                app.rt.state.services.set_plugin_setting(
                    "image-tools",
                    "quality",
                    SettingValue::Int(90),
                );
                app.rt.state.services.set_plugin_setting(
                    "image-tools",
                    "format",
                    SettingValue::String("png".into()),
                );
                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "image-tools:resize"));
                });
                assert!(matches!(
                    app.rt.state.dialog,
                    Some(Dialog::PluginInput { .. })
                ));

                app.rt.update(|s, _| submit_input(s));
                assert!(matches!(
                    app.rt.state.dialog,
                    Some(Dialog::PluginInput { error: Some(_), .. })
                ));

                app.rt.update(|s, _| {
                    if let Some(Dialog::PluginInput { edit, .. }) = &mut s.dialog {
                        *edit = rune::TextEdit::new("1280");
                    }
                    submit_input(s);
                });
                assert!(app.rt.state.dialog.is_none());
                assert!(app.poll_until(|s| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|e| e.options.title.contains("width=1280"))
                }));
                let resize_toast = app
                    .rt
                    .state
                    .toasts
                    .entries()
                    .iter()
                    .find(|e| e.options.title.contains("width=1280"))
                    .expect("resize toast");
                assert!(resize_toast.options.title.contains("quality=90"));
                assert!(resize_toast.options.title.contains("format=png"));

                app.rt
                    .update(|s, _| crate::nearby::open_send_picker_for_selection(s));
                assert!(app.poll_until(|s| {
                    s.send_picker
                        .as_ref()
                        .is_some_and(|p| !p.plugin_loading && p.plugin_targets.len() == 2)
                }));
                let send_paths = vec![app.photo.clone()];
                app.rt.update(move |s, _| {
                    s.send_picker = None;
                    send_to_target(
                        s,
                        "quick-share".into(),
                        "studio-mac".into(),
                        "Studio Workstation".into(),
                        send_paths,
                    );
                });
                assert!(app.poll_until(|s| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|e| e.options.title.contains("Sent 1 file to studio-mac"))
                }));

                let preview = preview_for_glance(
                    &app.rt.state.services,
                    &app.data_file,
                    None,
                    640,
                    &CancelHandle::new(),
                )
                .expect("previewer matched")
                .expect("previewer succeeded");
                match preview {
                    PreviewContent::Text(text) => {
                        assert!(text.contains("Records: 2"));
                        assert!(text.contains("alpha=1"));
                    }
                    PreviewContent::Png { .. } => panic!("expected text preview"),
                }

                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "image-tools", false);
                assert!(
                    !matching_menu_actions(&app.rt.state, MenuSurface::File)
                        .iter()
                        .any(|a| a.plugin_id == "image-tools")
                );

                let notes_path = plugins_root.join("notes-export");
                app.rt.state.services.trash_plugin(
                    app.rt.state.id,
                    notes_path.clone(),
                    "notes-export".into(),
                    "Notes Export".into(),
                );
                assert!(app.poll_until(|s| {
                    !notes_path.exists() && s.services.plugins().record("notes-export").is_none()
                }));
                assert!(app.poll_until(|s| {
                    let mut notes = s.toasts.entries().iter();
                    notes.any(|e| e.options.title == "Moved “Notes Export” to Trash")
                }));
                app.rt.update(|s, _| {
                    crate::actions::run_command(s, "undo");
                });
                assert!(app.poll_until(|_| notes_path.exists()));
                let trash = tally_core::trash::home_trash();
                fs::remove_dir(trash.join("files")).expect("trash files empty after undo");
                fs::remove_dir(trash.join("info")).expect("trash info empty after undo");
                let _ = &app.dir;
            },
        );
    }

    #[test]
    fn a_plugin_added_while_settings_are_open_takes_typing() {
        crate::isolated_test::run(
            "plugins::tests::a_plugin_added_while_settings_are_open_takes_typing",
            || {
                let (plugins_root, _) = install_fixture_plugins();
                let mut app = TestApp::new(true);
                app.rt.update(move |s, _| {
                    let mut st = crate::settings::SettingsState::new();
                    st.tab = crate::settings::PLUGINS_TAB;
                    st.page = Some(plugins_root.join("image-tools"));
                    st.plugin_fields.clear();
                    s.settings = Some(st);
                });
                app.frame();
                let [x, y, w, h] = app
                    .rt
                    .elements()
                    .into_iter()
                    .find(|e| e.label.as_deref() == Some("Filename suffix") && e.role == "textbox")
                    .unwrap()
                    .rect;
                app.rt.pointer_move(x + w / 2.0, y + h / 2.0);
                app.rt.pointer_down(x + w / 2.0, y + h / 2.0);
                app.rt.pointer_up(x + w / 2.0, y + h / 2.0);
                app.frame();
                app.press(Key::Text("x".into()), Mods::default());
                let settings = app.rt.state.settings.as_ref().unwrap();
                assert_eq!(settings.search.text, "");
                assert!(
                    settings
                        .plugin_fields
                        .values()
                        .any(|edit| edit.text.contains('x'))
                );
            },
        );
    }

    #[test]
    fn render_plugin_surfaces_dark_and_light() {
        crate::isolated_test::run(
            "plugins::tests::render_plugin_surfaces_dark_and_light",
            || {
                let (plugins_root, _) = install_fixture_plugins();
                let mut pair_sigs: HashMap<&'static str, Vec<(u64, u64)>> = HashMap::new();

                for dark in [true, false] {
                    let theme = if dark { "dark" } else { "light" };
                    let mut app = TestApp::new(dark);
                    app.rt
                        .state
                        .services
                        .set_plugin_enabled(0, "notes-export", false);
                    app.rt.state.services.record_plugin_error(
                        "script.fail-check",
                        "checksum mismatch on target file".into(),
                    );
                    app.frame();

                    app.press(Key::Function(10), shift());
                    assert!(app.rt.state.context_menu.is_some());
                    let sig = app.capture_and_maybe_save(&format!("context_menu_{theme}"));
                    pair_sigs.entry("context_menu").or_default().push(sig);
                    app.press(Key::Escape, Mods::default());

                    app.rt.update(|s, _| crate::palette::open_plugins(s));
                    assert!(app.rt.state.palette.is_some());
                    let sig = app.capture_and_maybe_save(&format!("palette_plugins_{theme}"));
                    pair_sigs.entry("palette_plugins").or_default().push(sig);
                    app.press(Key::Escape, Mods::default());

                    app.rt.update(|s, _| {
                        let mut st = crate::settings::SettingsState::new();
                        st.tab = crate::settings::PLUGINS_TAB;
                        s.settings = Some(st);
                    });
                    let sig = app.capture_and_maybe_save(&format!("settings_plugins_list_{theme}"));
                    pair_sigs.entry("settings_list").or_default().push(sig);

                    let image_tools_path = plugins_root.join("image-tools");
                    app.rt.update(move |s, _| {
                        if let Some(st) = s.settings.as_mut() {
                            st.page = Some(image_tools_path);
                        }
                    });
                    let sig =
                        app.capture_and_maybe_save(&format!("settings_plugins_detail_{theme}"));
                    pair_sigs.entry("settings_detail").or_default().push(sig);

                    let broken_path = plugins_root.join("broken-plugin");
                    app.rt.update(move |s, _| {
                        if let Some(st) = s.settings.as_mut() {
                            st.page = Some(broken_path);
                        }
                    });
                    let sig =
                        app.capture_and_maybe_save(&format!("settings_plugins_error_{theme}"));
                    pair_sigs.entry("settings_error").or_default().push(sig);

                    app.rt.update(|s, _| {
                        s.settings = None;
                        crate::nearby::open_send_picker_for_selection(s);
                    });
                    assert!(app.poll_until(|s| {
                        s.send_picker.as_ref().is_some_and(|p| !p.plugin_loading)
                    }));
                    let sig = app.capture_and_maybe_save(&format!("send_to_dialog_{theme}"));
                    pair_sigs.entry("send_to").or_default().push(sig);

                    app.rt.update(|s, _| {
                        s.send_picker = None;
                        invoke_by_full_id(s, "image-tools:resize");
                    });
                    assert!(matches!(
                        app.rt.state.dialog,
                        Some(Dialog::PluginInput { .. })
                    ));
                    let sig = app.capture_and_maybe_save(&format!("plugin_input_dialog_{theme}"));
                    pair_sigs.entry("plugin_input").or_default().push(sig);
                }

                for (name, sigs) in pair_sigs {
                    assert_eq!(sigs.len(), 2, "missing dark/light render for {name}");
                    assert_ne!(sigs[0], sigs[1], "dark and light frames matched for {name}");
                }
            },
        );
    }

    #[test]
    fn full_selection_passes_beyond_512_and_non_utf8_refuses_json_only() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        crate::isolated_test::run(
            "plugins::tests::full_selection_passes_beyond_512_and_non_utf8_refuses_json_only",
            || {
                let plugins_root = tally_core::plugins::plugins_dir();
                fs::create_dir_all(&plugins_root).unwrap();

                write_exec(
                    &plugins_root.join("count-script.py"),
                    r#"#!/usr/bin/python3
# tally.name = Count Script
# tally.output = toast
import os, sys
first_ok = os.path.exists(os.fsencode(sys.argv[1]))
print(f"count={len(sys.argv) - 1} exists={first_ok}")
"#,
                );

                let json_dir = plugins_root.join("count-json");
                fs::create_dir_all(&json_dir).unwrap();
                fs::write(
                    json_dir.join("plugin.toml"),
                    r#"schema = 1
name = "Count JSON"
run = "run.py"

[[actions]]
id = "count"
label = "Count JSON"
menus = ["file"]
"#,
                )
                .unwrap();
                write_exec(
                    &json_dir.join("run.py"),
                    r#"#!/usr/bin/python3
import json, sys
req = json.loads(sys.stdin.readline())
print(json.dumps({'op': 'done', 'message': f"json_count={len(req['paths'])}"}), flush=True)
"#,
                );

                let mut app = TestApp::new(true);
                let mut many = Vec::with_capacity(600);
                for i in 0..600 {
                    let file = app.dir.path().join(format!("item-{i:04}.txt"));
                    fs::write(&file, b"x").unwrap();
                    many.push(file);
                }
                let config = app.rt.state.services.config();
                let listing =
                    tally_core::listing::list(&app.rt.state.pane().location, Default::default());
                let many_select = many.clone();
                app.rt.update(move |s, _| {
                    s.pane_mut().generation += 1;
                    s.pane_mut()
                        .apply_listing(listing, Default::default(), &config);
                    s.pane_mut().selection.clear();
                    for path in many_select {
                        s.pane_mut().selection.insert(path);
                    }
                });

                assert_eq!(selection_paths_for_menu(&app.rt.state).len(), 600);
                assert!(
                    matching_menu_actions(&app.rt.state, MenuSurface::File)
                        .iter()
                        .any(|a| a.full_id == "count-json:count")
                );

                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "count-json:count"));
                });
                assert!(app.poll_until(|s| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|e| e.options.title == "json_count=600")
                }));

                let bad_file = app
                    .dir
                    .path()
                    .join(OsString::from_vec(b"bad-\xff-name.txt".to_vec()));
                fs::write(&bad_file, b"ok").unwrap();
                let config2 = app.rt.state.services.config();
                let listing2 =
                    tally_core::listing::list(&app.rt.state.pane().location, Default::default());
                let bad_for_select = bad_file.clone();
                app.rt.update(move |s, _| {
                    s.pane_mut().generation += 1;
                    s.pane_mut()
                        .apply_listing(listing2, Default::default(), &config2);
                    s.pane_mut().select_only(bad_for_select);
                });

                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "script.count-script:run"));
                });
                assert!(app.poll_until(|s| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|e| e.options.title == "count=1 exists=True")
                }));

                app.rt.update(|s, _| {
                    assert!(invoke_by_full_id(s, "count-json:count"));
                });
                app.frame();
                assert!(app.rt.state.toasts.entries().iter().any(|e| {
                    e.options
                        .error
                        .as_ref()
                        .is_some_and(|r| r.summary.contains("UTF-8"))
                }));
            },
        );
    }

    #[test]
    fn broken_store_preserves_file_and_serialized_saves_report_errors() {
        crate::isolated_test::run(
            "plugins::tests::broken_store_preserves_file_and_serialized_saves_report_errors",
            || {
                let (plugins_root, _) = install_fixture_plugins();
                let state_file = tally_core::plugins::state_path();
                let broken_toml = "schema = 1\n[enabled\n";
                fs::write(&state_file, broken_toml).unwrap();

                let mut app = TestApp::new(true);
                assert!(app.rt.state.services.plugins_store_error().is_some());
                assert!(
                    app.rt
                        .state
                        .services
                        .plugins()
                        .records
                        .iter()
                        .all(|r| !r.usable())
                );
                assert!(
                    app.rt
                        .state
                        .services
                        .plugins()
                        .watched_dirs()
                        .contains(&plugins_root)
                );

                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "image-tools", true);
                app.frame();
                assert_eq!(fs::read_to_string(&state_file).unwrap(), broken_toml);

                app.rt.state.services.reset_plugins_store();
                assert!(app.poll_until(|s| s.services.plugins_store_error().is_none()));
                assert!(
                    app.rt
                        .state
                        .services
                        .plugins()
                        .record("image-tools")
                        .is_some_and(|r| r.usable())
                );

                for enabled in [false, true, false, true, false] {
                    app.rt
                        .state
                        .services
                        .set_plugin_enabled(0, "image-tools", enabled);
                }
                assert!(app.poll_until(|_| {
                    let loaded = PluginStore::load_checked_from(&state_file);
                    !loaded.store.broken && !loaded.store.is_enabled("image-tools", true)
                }));

                assert!(app.poll_until(|_| {
                    let _ = fs::remove_file(&state_file);
                    fs::create_dir(&state_file).is_ok()
                }));
                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "image-tools", true);
                assert!(app.poll_until(|s| {
                    s.toasts.entries().iter().any(|e| {
                        e.options
                            .error
                            .as_ref()
                            .is_some_and(|r| r.title == "Could not save plugin settings")
                    })
                }));
                fs::remove_dir(&state_file).unwrap();
            },
        );
    }

    #[test]
    fn failed_thread_spawn_clears_job_and_shows_error() {
        crate::isolated_test::run(
            "plugins::tests::failed_thread_spawn_clears_job_and_shows_error",
            || {
                install_fixture_plugins();
                let mut app = TestApp::new(true);
                let record = app
                    .rt
                    .state
                    .services
                    .plugins()
                    .record("image-tools")
                    .cloned()
                    .unwrap();
                let job_id = crate::services::next_id();
                app.rt.update(move |s, _| {
                    s.services
                        .register_plugin_cancel(job_id, CancelHandle::new(), true);
                    actions::track_job(s, job_id, "Resize Image");
                    assert_eq!(s.jobs.len(), 1);
                    abort_unstarted_job(
                        s,
                        job_id,
                        "Resize Image",
                        &record,
                        std::io::Error::new(std::io::ErrorKind::WouldBlock, "thread limit"),
                    );
                });
                assert!(app.rt.state.jobs.is_empty());
                assert!(app.rt.state.toasts.entries().iter().any(|e| {
                    e.options
                        .error
                        .as_ref()
                        .is_some_and(|r| r.summary.contains("worker thread"))
                }));
            },
        );
    }

    #[test]
    fn restore_defaults_on_plugin_page_resets_only_that_plugin_with_undo() {
        crate::isolated_test::run(
            "plugins::tests::restore_defaults_on_plugin_page_resets_only_that_plugin_with_undo",
            || {
                let (plugins_root, _) = install_fixture_plugins();
                let mut app = TestApp::new(true);

                app.rt.state.services.update_config(|c| {
                    c.general.terminal_command = "kitty".into();
                });
                app.rt.state.services.set_plugin_setting(
                    "image-tools",
                    "quality",
                    SettingValue::Int(40),
                );
                app.rt.state.services.set_plugin_setting(
                    "image-tools",
                    "suffix",
                    SettingValue::String("-custom".into()),
                );

                app.rt.update(|s, _| {
                    let mut st = crate::settings::SettingsState::new();
                    st.tab = crate::settings::PLUGINS_TAB;
                    s.settings = Some(st);
                });
                app.frame();

                let list_has_restore =
                    app.rt.elements().into_iter().any(|e| {
                        e.role == "button" && e.label.as_deref() == Some("Restore defaults")
                    });
                assert!(
                    !list_has_restore,
                    "Plugins list page should hide Restore defaults"
                );

                let image_tools_path = plugins_root.join("image-tools");
                app.rt.update(move |s, _| {
                    if let Some(st) = s.settings.as_mut() {
                        st.page = Some(image_tools_path);
                    }
                });
                app.frame();

                let restore_path = app
                    .rt
                    .elements()
                    .into_iter()
                    .find(|e| e.role == "button" && e.label.as_deref() == Some("Restore defaults"))
                    .expect("plugin detail Restore defaults button")
                    .path;
                app.rt.click(&restore_path);
                app.frame();

                assert_eq!(
                    app.rt.state.services.config().general.terminal_command,
                    "kitty",
                    "Tally app settings must stay untouched"
                );
                {
                    let catalog = app.rt.state.services.plugins();
                    let record = catalog.record("image-tools").unwrap();
                    let values = record.settings_for(&catalog.store);
                    assert_eq!(values.get("quality"), Some(&SettingValue::Int(85)));
                    assert_eq!(
                        values.get("suffix"),
                        Some(&SettingValue::String("-web".into()))
                    );
                }
                let suffix_shown = app.rt.elements().into_iter().any(|e| {
                    e.label.as_deref() == Some("Filename suffix")
                        && e.text.as_deref() == Some("-web")
                });
                assert!(suffix_shown, "text box should show default suffix at once");

                let undo_path = app
                    .rt
                    .elements()
                    .into_iter()
                    .find(|e| e.role == "button" && e.label.as_deref() == Some("Undo"))
                    .expect("Undo button after restoring plugin defaults")
                    .path;
                app.rt.click(&undo_path);
                app.frame();

                {
                    let catalog = app.rt.state.services.plugins();
                    let record = catalog.record("image-tools").unwrap();
                    let values = record.settings_for(&catalog.store);
                    assert_eq!(values.get("quality"), Some(&SettingValue::Int(40)));
                    assert_eq!(
                        values.get("suffix"),
                        Some(&SettingValue::String("-custom".into()))
                    );
                }
                let custom_shown = app.rt.elements().into_iter().any(|e| {
                    e.label.as_deref() == Some("Filename suffix")
                        && e.text.as_deref() == Some("-custom")
                });
                assert!(
                    custom_shown,
                    "text box should restore custom suffix on Undo"
                );
            },
        );
    }

    #[test]
    fn plugin_jobs_show_cancel_only_progress_and_plain_outcomes() {
        crate::isolated_test::run(
            "plugins::tests::plugin_jobs_show_cancel_only_progress_and_plain_outcomes",
            || {
                let (_, scripts_root) = install_fixture_plugins();
                write_exec(
                    &scripts_root.join("slow-script.py"),
                    r#"#!/usr/bin/python3
# tally.name = Slow Script
# tally.min = 0
import signal
signal.pause()
"#,
                );
                write_exec(
                    &scripts_root.join("silent-script.py"),
                    r#"#!/usr/bin/python3
# tally.name = Silent Script
# tally.min = 0
"#,
                );
                write_exec(
                    &scripts_root.join("bad-shebang.sh"),
                    "#!/no/such/shell\necho hi\n",
                );

                let mut app = TestApp::new(true);

                let slow_id = {
                    let catalog = app.rt.state.services.plugins();
                    catalog
                        .records
                        .iter()
                        .find(|r| r.name == "Slow Script")
                        .unwrap()
                        .id
                        .clone()
                };
                app.rt.update(move |s, _| {
                    invoke_action(s, &slow_id, "run", MenuSurface::Background, None);
                    s.operations_open = true;
                });
                app.frame();

                let texts = |app: &TestApp| -> Vec<String> {
                    app.rt
                        .elements()
                        .into_iter()
                        .filter_map(|e| e.text.or(e.label))
                        .collect()
                };
                let running_elements = app.rt.elements();
                assert!(
                    running_elements
                        .iter()
                        .any(|e| e.role == "button" && e.label.as_deref() == Some("Cancel")),
                    "running plugin job should show Cancel"
                );
                assert!(
                    !running_elements.iter().any(|e| e.role == "button"
                        && matches!(e.label.as_deref(), Some("Pause") | Some("Resume"))),
                    "running plugin job must not offer Pause"
                );
                let shown = texts(&app);
                assert!(
                    shown.iter().any(|t| t == "Running"),
                    "expected Running status, got {shown:?}"
                );
                assert!(
                    shown.iter().any(|t| t == "Time"),
                    "expected Time fact, got {shown:?}"
                );
                assert!(
                    !shown.iter().any(|t| t.contains("Preparing")
                        || t == "Speed"
                        || t.contains("Measuring")
                        || t.contains("Waiting for the drive")),
                    "running plugin job should not look like a file copy: {shown:?}"
                );

                let cancel_path = running_elements
                    .into_iter()
                    .find(|e| e.role == "button" && e.label.as_deref() == Some("Cancel"))
                    .unwrap()
                    .path;
                app.rt.click(&cancel_path);
                assert!(app.poll_until(|s| s.jobs.iter().all(|j| !j.running)));
                app.frame();
                let after_cancel = texts(&app);
                assert!(
                    after_cancel.iter().any(|t| t == "Cancelled"),
                    "cancelled plugin should say Cancelled: {after_cancel:?}"
                );
                assert!(
                    !after_cancel.iter().any(|t| t.contains("0 items")),
                    "cancelled plugin must not say 0 items: {after_cancel:?}"
                );

                app.rt.update(|s, _| {
                    invoke_action(
                        s,
                        "image-tools",
                        "resize",
                        MenuSurface::File,
                        Some("600".into()),
                    );
                });
                assert!(app.poll_until(|s| s.jobs.len() >= 2 && s.jobs.iter().all(|j| !j.running)));

                let silent_id = {
                    let catalog = app.rt.state.services.plugins();
                    catalog
                        .records
                        .iter()
                        .find(|r| r.name == "Silent Script")
                        .unwrap()
                        .id
                        .clone()
                };
                app.rt.update(move |s, _| {
                    invoke_action(s, &silent_id, "run", MenuSurface::Background, None);
                });
                assert!(app.poll_until(|s| s.jobs.len() >= 3 && s.jobs.iter().all(|j| !j.running)));

                let bad_id = {
                    let catalog = app.rt.state.services.plugins();
                    catalog
                        .records
                        .iter()
                        .find(|r| r.name == "Bad Shebang")
                        .unwrap()
                        .id
                        .clone()
                };
                let toasts_before = app.rt.state.toasts.entries().len();
                app.rt.update(move |s, _| {
                    invoke_action(s, &bad_id, "run", MenuSurface::Background, None);
                });
                assert!(app.poll_until(|s| s.jobs.len() >= 4 && s.jobs.iter().all(|j| !j.running)));
                app.frame();

                let new_error_toasts: Vec<_> = app
                    .rt
                    .state
                    .toasts
                    .entries()
                    .iter()
                    .skip(toasts_before)
                    .filter(|t| t.options.error.is_some())
                    .collect();
                assert_eq!(
                    new_error_toasts.len(),
                    1,
                    "failed plugin run should emit exactly one error toast"
                );
                assert_eq!(
                    new_error_toasts[0].options.detail.as_deref(),
                    Some("The program that runs it isn’t installed")
                );

                let all_texts = texts(&app);
                assert!(
                    all_texts.iter().any(|t| t == "Resize Image"),
                    "trailing ellipsis should be stripped from Resize Image: {all_texts:?}"
                );
                assert!(
                    !all_texts.iter().any(|t| t == "Resize Image…"),
                    "finished job title must not keep trailing ellipsis: {all_texts:?}"
                );
                assert!(
                    all_texts.iter().any(|t| t == "Finished"),
                    "completed plugin rows should say Finished: {all_texts:?}"
                );
                assert!(
                    all_texts
                        .iter()
                        .any(|t| t.contains("resize width=600 quality=85 format=webp")),
                    "completed plugin should display its done message: {all_texts:?}"
                );
                assert!(
                    all_texts.iter().any(|t| t == "Failed"),
                    "failed plugin row should say Failed: {all_texts:?}"
                );
                assert!(
                    all_texts
                        .iter()
                        .any(|t| t == "The program that runs it isn’t installed"),
                    "failed row should show plain missing-interpreter message: {all_texts:?}"
                );
                assert!(
                    !all_texts.iter().any(|t| t.contains("0 items")
                        || t.contains("no longer there")
                        || t.contains("os error")),
                    "no 0 items or raw os error text allowed: {all_texts:?}"
                );

                let slow_id_2 = {
                    let catalog = app.rt.state.services.plugins();
                    catalog
                        .records
                        .iter()
                        .find(|r| r.name == "Slow Script")
                        .unwrap()
                        .id
                        .clone()
                };
                app.rt.update(move |s, _| {
                    s.toasts = Default::default();
                    invoke_action(s, &slow_id_2, "run", MenuSurface::Background, None);
                    s.operations_open = true;
                });
                app.frame();
                app.capture_and_maybe_save("operations-plugins-dark");

                let mut light_app = TestApp::new(false);
                light_app.rt.state.jobs = app.rt.state.jobs.clone();
                light_app.rt.state.operations_open = true;
                light_app.frame();
                light_app.capture_and_maybe_save("operations-plugins-light");

                let running_job_id = app.rt.state.jobs.last().unwrap().id;
                app.rt.update(move |s, _| {
                    actions::cancel_job(s, running_job_id);
                });
                assert!(app.poll_until(|s| s.jobs.iter().all(|j| !j.running)));

                app.rt.update(|s, _| {
                    s.operations_open = false;
                    let mut st = crate::settings::SettingsState::new();
                    st.tab = crate::settings::PLUGINS_TAB;
                    s.settings = Some(st);
                });
                app.frame();
                let settings_texts = texts(&app);
                assert!(
                    settings_texts
                        .iter()
                        .any(|t| t == "The program that runs it isn’t installed"),
                    "Plugins page should show plain missing-interpreter message: {settings_texts:?}"
                );
                assert!(
                    !settings_texts.iter().any(|t| t.contains("os error")),
                    "Plugins page must not leak os error: {settings_texts:?}"
                );
            },
        );
    }

    #[test]
    fn send_targets_run_in_parallel_and_cancel_when_picker_closes() {
        crate::isolated_test::run(
            "plugins::tests::send_targets_run_in_parallel_and_cancel_when_picker_closes",
            || {
                let plugins_root = tally_core::plugins::plugins_dir();
                fs::create_dir_all(&plugins_root).unwrap();

                let fast_dir = plugins_root.join("fast-send");
                fs::create_dir_all(&fast_dir).unwrap();
                fs::write(
                    fast_dir.join("plugin.toml"),
                    r#"
id = "fast-send"
name = "Fast Send"
run = "run.py"

[send]
label = "Fast Send"
"#,
                )
                .unwrap();
                write_exec(
                    &fast_dir.join("run.py"),
                    r#"#!/usr/bin/python3
import json, sys
sys.stdin.readline()
print(json.dumps({"op": "targets", "targets": [{"id": "fast-node", "label": "Fast Node", "ready": True}]}), flush=True)
"#,
                );

                let slow_dir = plugins_root.join("slow-send");
                fs::create_dir_all(&slow_dir).unwrap();
                let pid_file = slow_dir.join("slow.pid");
                fs::write(
                    slow_dir.join("plugin.toml"),
                    r#"
id = "slow-send"
name = "Slow Send"
run = "run.py"

[send]
label = "Slow Send"
"#,
                )
                .unwrap();
                write_exec(
                    &slow_dir.join("run.py"),
                    &format!(
                        "#!/usr/bin/python3\nimport os, signal, sys\nsys.stdin.readline()\nopen({:?}, 'w').write(str(os.getpid()))\nsignal.pause()\n",
                        pid_file
                    ),
                );

                let mut app = TestApp::new(true);
                app.rt
                    .update(|s, _| crate::nearby::open_send_picker_for_selection(s));

                assert!(
                    app.poll_until(|s| {
                        s.send_picker.as_ref().is_some_and(|p| {
                            p.plugin_targets
                                .iter()
                                .any(|t| t.target.label == "Fast Node")
                        })
                    }),
                    "fast provider target must arrive before slow provider times out"
                );
                assert!(
                    app.rt
                        .state
                        .send_picker
                        .as_ref()
                        .is_some_and(|p| p.plugin_loading),
                    "slow provider should still be loading"
                );
                assert!(app.poll_until(|_| pid_file.exists()));
                let slow_pid: i32 = fs::read_to_string(&pid_file)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();

                app.rt.update(crate::nearby::close_send_picker);
                assert!(app.poll_until(|_| unsafe { libc::kill(slow_pid, 0) } != 0));
                let catalog = app.rt.state.services.plugins();
                assert!(
                    !catalog.runtime_errors.contains_key("slow-send"),
                    "cancelled send-target query must not record a runtime error"
                );
            },
        );
    }

    #[test]
    fn glance_closing_cancels_inflight_previewer() {
        crate::isolated_test::run(
            "plugins::tests::glance_closing_cancels_inflight_previewer",
            || {
                let plugins_root = tally_core::plugins::plugins_dir();
                let slow_dir = plugins_root.join("slow-preview");
                fs::create_dir_all(&slow_dir).unwrap();
                fs::write(
                    slow_dir.join("plugin.toml"),
                    r#"
id = "slow-preview"
name = "Slow Preview"
run = "preview.py"

[preview]
extensions = ["slowprev"]
output = "text"
"#,
                )
                .unwrap();
                write_exec(
                    &slow_dir.join("preview.py"),
                    r#"#!/usr/bin/python3
import json, os, signal, sys
req = json.loads(sys.stdin.readline())
with open(os.path.join(req["out_dir"], "pid.txt"), "w") as fh:
    fh.write(str(os.getpid()))
signal.pause()
"#,
                );

                let mut app = TestApp::new(true);
                let sample = app.dir.path().join("slow.slowprev");
                fs::write(&sample, b"\x00\x01\x02\x03binary-slowprev").unwrap();
                app.rt.update(|s, _| {
                    let config = s.services.config();
                    s.pane_mut().generation += 1;
                    let listing = tally_core::listing::list(&s.pane().location, Default::default());
                    s.pane_mut()
                        .apply_listing(listing, Default::default(), &config);
                    s.pane_mut().select_only(sample.clone());
                    crate::actions::open_glance(s);
                });
                app.frame();

                let find_pid = || -> Option<i32> {
                    for entry in fs::read_dir(std::env::temp_dir()).ok()?.flatten() {
                        let name = entry.file_name();
                        if !name.to_string_lossy().starts_with("tally-preview") {
                            continue;
                        }
                        let pid_path = entry.path().join("pid.txt");
                        if let Ok(raw) = fs::read_to_string(&pid_path)
                            && let Ok(pid) = raw.trim().parse::<i32>()
                        {
                            return Some(pid);
                        }
                    }
                    None
                };

                assert!(app.poll_until(|_| find_pid().is_some()));
                let preview_pid = find_pid().unwrap();

                app.rt.update(|s, _| {
                    s.glance = None;
                });
                assert!(app.poll_until(|_| unsafe { libc::kill(preview_pid, 0) } != 0));
                let catalog = app.rt.state.services.plugins();
                assert!(
                    !catalog.runtime_errors.contains_key("slow-preview"),
                    "cancelled previewer must not record a runtime error"
                );
            },
        );
    }

    #[test]
    fn duplicate_plugin_ids_open_distinct_details_and_dialog_guard_keeps_open_dialog() {
        crate::isolated_test::run(
            "plugins::tests::duplicate_plugin_ids_open_distinct_details_and_dialog_guard_keeps_open_dialog",
            || {
                let (plugins_root, _) = install_fixture_plugins();
                for (folder, label) in [("aaa-dup", "Alpha First"), ("zzz-dup", "Alpha Second")] {
                    let dir = plugins_root.join(folder);
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(
                        dir.join("plugin.toml"),
                        format!(
                            "id = \"dup.demo\"\nname = \"{label}\"\nrun = \"run.py\"\n[[actions]]\nid = \"go\"\nlabel = \"{label}\"\n"
                        ),
                    )
                    .unwrap();
                    write_exec(&dir.join("run.py"), "#!/usr/bin/python3\n");
                }

                let mut app = TestApp::new(true);
                app.rt.update(|s, _| {
                    let mut st = crate::settings::SettingsState::new();
                    st.tab = crate::settings::PLUGINS_TAB;
                    s.settings = Some(st);
                });
                app.frame();

                let elements = app.rt.elements();
                let open_first_btn = elements
                    .iter()
                    .find(|e| {
                        e.role == "button"
                            && (e.label.as_deref() == Some("Open Alpha First")
                                || e.help.as_deref() == Some("Open Alpha First"))
                    })
                    .expect("first duplicate row open button")
                    .path
                    .clone();
                let open_dup_btn = elements
                    .iter()
                    .find(|e| {
                        e.role == "button"
                            && (e.label.as_deref() == Some("Open Alpha Second")
                                || e.help.as_deref() == Some("Open Alpha Second"))
                    })
                    .expect("second duplicate row open button")
                    .path
                    .clone();
                assert_ne!(open_first_btn, open_dup_btn);
                assert!(
                    open_dup_btn.contains("zzz-dup"),
                    "row key should include distinct plugin path: {open_dup_btn}"
                );
                app.rt.click(&open_dup_btn);
                app.frame();

                let detail_texts: Vec<String> = app
                    .rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.text.or(e.label))
                    .collect();
                assert!(
                    detail_texts.iter().any(|t| t == "Alpha Second"),
                    "expected second duplicate detail page, got {detail_texts:?}"
                );
                assert!(
                    detail_texts
                        .iter()
                        .any(|t| t.contains("Another plugin already uses this ID")),
                    "expected duplicate ID problem callout, got {detail_texts:?}"
                );

                app.rt.update(|s, _| {
                    s.settings = None;
                    s.dialog = Some(Dialog::Quit);
                    invoke_action(s, "image-tools", "resize", MenuSurface::File, None);
                });
                assert!(
                    matches!(app.rt.state.dialog, Some(Dialog::Quit)),
                    "Dialog::PluginInput must not overwrite an open dialog"
                );
            },
        );
    }

    fn offered(app: &TestApp) -> Vec<String> {
        matching_menu_actions(&app.rt.state, MenuSurface::File)
            .into_iter()
            .map(|action| action.full_id)
            .collect()
    }

    fn offers(app: &TestApp, id: &str) -> bool {
        offered(app).iter().any(|offered| offered == id)
    }

    fn relist(app: &mut TestApp) {
        let config = app.rt.state.services.config();
        let pane = app.rt.state.pane_mut();
        let listing = tally_core::listing::list(&pane.location, Default::default());
        pane.apply_listing(listing, Default::default(), &config);
    }

    #[test]
    fn menu_actions_follow_the_selection_cursor_and_folder_contents() {
        crate::isolated_test::run(
            "plugins::tests::menu_actions_follow_the_selection_cursor_and_folder_contents",
            || {
                install_fixture_plugins();
                let mut app = TestApp::new(true);
                let photo = app.photo.clone();
                let note = app.dir.path().join("notes.txt");

                assert!(offers(&app, "image-tools:resize"));
                app.rt.state.pane_mut().select_only(note.clone());
                assert!(!offers(&app, "image-tools:resize"));

                app.rt.state.pane_mut().selection.clear();
                app.rt.state.pane_mut().cursor = Some(photo.clone());
                assert!(offers(&app, "image-tools:resize"));
                app.rt.state.pane_mut().cursor = Some(note);
                assert!(!offers(&app, "image-tools:resize"));

                app.rt.state.pane_mut().select_only(photo.clone());
                assert!(offers(&app, "image-tools:resize"));
                fs::remove_file(&photo).unwrap();
                fs::create_dir(&photo).unwrap();
                relist(&mut app);
                app.rt.state.pane_mut().select_only(photo);
                assert!(!offers(&app, "image-tools:resize"));
            },
        );
    }

    #[test]
    fn menu_actions_are_matched_again_once_details_finish_filling() {
        crate::isolated_test::run(
            "plugins::tests::menu_actions_are_matched_again_once_details_finish_filling",
            || {
                install_fixture_plugins();
                let mut app = TestApp::new(true);
                let photo = app.photo.clone();
                let names =
                    tally_core::listing::names(&app.rt.state.pane().location, Default::default())
                        .unwrap();
                let (wanted, asked) = crossbeam_channel::unbounded();
                let pane = app.rt.state.pane_mut();
                pane.entries = Arc::new(Entries::from(names.entries));
                pane.wanted = Some(wanted);
                pane.select_only(photo);
                assert!(app.rt.state.pane().filling());
                assert!(offers(&app, "image-tools:resize"));

                let pane = app.rt.state.pane();
                pane.entries
                    .fill(names.folder.as_ref(), &asked, &Default::default(), || {});
                assert!(!pane.filling());
                let folder = pane.location.native_path().unwrap();
                let stamp = app.rt.state.services.plugins_stamp();
                let matches = pane.menu_matches.lock();
                let held = matches.file.as_ref().unwrap();
                assert!(!held.answers(stamp, folder, pane));
            },
        );
    }

    #[test]
    fn menu_actions_follow_plugin_switches_settings_reloads_and_removal() {
        crate::isolated_test::run(
            "plugins::tests::menu_actions_follow_plugin_switches_settings_reloads_and_removal",
            || {
                let (plugins_root, scripts_root) = install_fixture_plugins();
                let scoped = plugins_root.join("scoped");
                fs::create_dir_all(&scoped).unwrap();
                fs::write(
                    scoped.join("plugin.toml"),
                    r#"schema = 1
name = "Scoped"
version = "1.0.0"
run = "run.py"

[[settings]]
key = "root"
label = "Folder"
type = "string"
default = "/nowhere"

[[actions]]
id = "here"
label = "Here"
menus = ["file"]
under = [{ setting = "root" }]
"#,
                )
                .unwrap();
                write_exec(&scoped.join("run.py"), "#!/usr/bin/python3\n");
                let mut app = TestApp::new(true);

                assert!(offers(&app, "image-tools:resize"));
                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "image-tools", false);
                assert!(!offers(&app, "image-tools:resize"));
                app.rt
                    .state
                    .services
                    .set_plugin_enabled(0, "image-tools", true);
                assert!(offers(&app, "image-tools:resize"));

                assert!(!offers(&app, "scoped:here"));
                let root = app.dir.path().to_str().unwrap().to_owned();
                app.rt.state.services.set_plugin_setting(
                    "scoped",
                    "root",
                    SettingValue::String(root),
                );
                assert!(offers(&app, "scoped:here"));
                app.rt.state.services.reset_plugin_settings("scoped");
                assert!(!offers(&app, "scoped:here"));

                let before = offered(&app);
                write_exec(
                    &scripts_root.join("late.sh"),
                    "#!/bin/sh\n# tally.name = Late\n",
                );
                app.rt.state.services.reload_plugins_sync();
                assert_eq!(offered(&app).len(), before.len() + 1);

                let tools = plugins_root.join("image-tools");
                app.rt.state.services.trash_plugin(
                    app.rt.state.id,
                    tools.clone(),
                    "image-tools".into(),
                    "Image Tools".into(),
                );
                assert!(app.poll_until(|s| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|e| e.options.title == "Moved “Image Tools” to Trash")
                }));
                assert!(!offers(&app, "image-tools:resize"));

                app.rt.update(|s, _| {
                    crate::actions::run_command(s, "undo");
                });
                assert!(app.poll_until(|_| tools.exists()));
                let trash = tally_core::trash::home_trash();
                fs::remove_dir(trash.join("files")).unwrap();
                fs::remove_dir(trash.join("info")).unwrap();
            },
        );
    }
}
