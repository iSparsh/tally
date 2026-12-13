use std::path::{Path, PathBuf};

use rune::{Mods, PointerPress, TextEdit, Tx};
use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::config::{ActivationMode, TypingMode, ViewMode};
use tally_core::entry::{GroupKey, SortKey};
use tally_core::location::{ArchiveLocation, Location};
use tally_core::operations::ConflictChoice;
use tally_core::search::SearchOptions;

use crate::menus::ContextMenuState;
use crate::services::Operation;

pub const SPRING_DELAY: std::time::Duration = std::time::Duration::from_millis(700);
const TOAST_SECONDS: f64 = 5.0;
const ERROR_TOAST_SECONDS: f64 = 10.0;
const TOAST_LIMIT: usize = 4;
const NAME_MAX_BYTES: usize = 255;
const NOTICE_PATHS_SHOWN: usize = 3;
const WRITABLE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const WRITE_COMMANDS: &[&str] = &["paste", "new-folder", "new-file", "rename"];
use crate::state::{
    Dialog, FocusArea, Glance, GlanceContent, InlineEdit, InlineKind, PendingArchive, SpringTarget,
    Ui,
};

pub fn selected_paths(ui: &Ui) -> Vec<PathBuf> {
    ui.pane().selection.iter().cloned().collect()
}

pub fn sort_by(ui: &mut Ui, key: SortKey) {
    {
        let pane = ui.pane_mut();
        if pane.sort.key == key {
            pane.sort.descending = !pane.sort.descending;
        } else {
            pane.sort.key = key;
            pane.sort.descending = false;
        }
        pane.rebuild_rows();
    }
    ensure_sizes(ui);
    persist_view(ui);
    ui.update_window_info();
}

pub fn ensure_sizes(ui: &mut Ui) {
    let config = ui.services.config();
    if !config.views.calculate_folder_sizes {
        return;
    }
    let key = ui.pane().sort.key;
    if key != SortKey::Size && key != SortKey::Items {
        return;
    }
    let dirs: Vec<PathBuf> = ui
        .pane()
        .entries
        .iter()
        .filter(|e| e.is_dir_like())
        .map(|e| e.path.clone())
        .collect();
    for path in dirs {
        ui.services
            .request_folder_size(ui.id, path, config.views.folder_size_limit);
    }
}

pub fn set_group(ui: &mut Ui, group: GroupKey) {
    let pane = ui.pane_mut();
    pane.group = group;
    pane.rebuild_rows();
    persist_view(ui);
    ui.update_window_info();
}

pub fn set_view(ui: &mut Ui, view: ViewMode) {
    ui.pane_mut().view = view;
    if view == ViewMode::Miller {
        let config = ui.services.config();
        let id = ui.pane().id;
        ui.start_miller(id, &config);
    }
    persist_view(ui);
    ui.update_window_info();
}

pub fn persist_view(ui: &Ui) {
    let config = ui.services.config();
    if ui.chooser_request.is_none() && config.views.remember_folder_views {
        let state = ui.pane().view_folder_state(&config);
        ui.services
            .state
            .lock()
            .set_folder_view(&ui.pane().location, state);
        ui.services.save_state();
    }
}

pub fn click_entry(ui: &mut Ui, pane_id: u64, path: PathBuf, mods: Mods) {
    ui.focus_pane_id(pane_id);
    let config = ui.services.config();
    ui.focus = FocusArea::View;
    let Some(pane) = ui.find_pane_mut(pane_id) else {
        return;
    };
    let was_selected = pane.selection.contains(&path);
    if mods.cmd || mods.ctrl {
        pane.toggle_select(path.clone());
    } else if mods.shift {
        pane.select_range_to(path.clone());
    } else {
        pane.select_only(path.clone());
    }
    if config.general.activation == ActivationMode::SingleClick && !was_selected {
        let path = path.clone();
        open_entry(ui, path, mods);
    }
    ui.update_window_info();
}

pub fn folder_location(parent: &Location, entry: &tally_core::entry::Entry) -> Option<Location> {
    if !entry.is_dir_like() {
        return None;
    }
    match parent {
        Location::Trash => None,
        Location::Archive(_) => parent.child(&entry.name),
        Location::Remote { .. } => Location::from_desktop_uri(entry.path.to_str()?),
        Location::Local(_) | Location::Recent => Some(Location::local(entry.path.clone())),
    }
}

pub fn open_entry(ui: &mut Ui, path: PathBuf, _mods: Mods) {
    let config = ui.services.config();
    let pane = ui.pane();
    let location = pane.location.clone();
    let entry = pane.entries.iter().find(|e| e.path == path).cloned();
    let Some(entry) = entry else { return };
    if let Some(problem) = entry.link_problem() {
        error_for_path(
            ui,
            "Could not open link",
            &entry.path,
            problem,
            Some("Open"),
        );
        return;
    }
    if entry.is_dir_like() && !location.is_trash() {
        if let Some(folder) = folder_location(&location, &entry) {
            ui.navigate(folder);
        } else {
            error_for_path(
                ui,
                "Could not open folder",
                &entry.path,
                entry.name,
                Some("Open"),
            );
        }
        return;
    }
    if ui.chooser.is_some() {
        if let Some(c) = ui.chooser.as_mut()
            && c.request.save
        {
            c.name.replace_text(&entry.name);
            c.name_changed();
            return;
        }
        ui.pane_mut().select_only(entry.path.clone());
        accept_chooser(ui);
        return;
    }
    if location.is_trash() {
        restore_entries(ui, vec![entry]);
        return;
    }
    if let Location::Archive(a) = &location {
        let password = ui.pane().archive_password.clone();
        ui.services
            .request_member(ui.id, a.clone(), entry.name.clone(), password);
        return;
    }
    if !location.is_remote()
        && config.general.browse_archives
        && archive::format_for(&entry.path).is_some()
    {
        ui.navigate(Location::Archive(ArchiveLocation {
            source: entry.path.clone(),
            inner: Vec::new(),
        }));
        return;
    }
    if location.is_remote() {
        let uri = entry.path.to_string_lossy().into_owned();
        if let Err(e) = tally_core::xdg::open_uri(&uri) {
            error_for_remote(ui, "Could not open", &uri, e.to_string(), "Open");
        }
        return;
    }
    let path = entry.real_path.clone().unwrap_or(entry.path.clone());
    open_file(ui, &path);
}

pub fn open_extracted(ui: &mut Ui, result: Result<PathBuf, String>) {
    match result {
        Ok(temp) => {
            if archive::format_for(&temp).is_some() && ui.services.config().general.browse_archives
            {
                ui.navigate(Location::Archive(ArchiveLocation {
                    source: temp,
                    inner: Vec::new(),
                }));
            } else {
                open_file(ui, &temp);
            }
        }
        Err(e) => error_with_location(ui, "Could not open", e, Some("Extract")),
    }
}

fn open_file(ui: &mut Ui, path: &Path) {
    let config = ui.services.config();
    if let Err(e) = tally_core::xdg::open_default(path) {
        error_for_path(ui, "Could not open", path, e.to_string(), Some("Open"));
        return;
    }
    ui.services.track_open(path);
    if config.general.remember_recent
        && let Err(error) = tally_core::recent::add(path)
    {
        error_for_path(
            ui,
            "Could not update recent files",
            path,
            error.to_string(),
            Some("Recent"),
        );
    }
}

pub fn go_to_entry(ui: &mut Ui, path: &Path) {
    let Some(parent) = path.parent() else { return };
    ui.navigate(Location::local(parent.to_path_buf()));
    ui.pending_select = Some(path.to_path_buf());
}

pub fn context_for(ui: &mut Ui, pane_id: u64, target: Option<PathBuf>, point: PointerPress) {
    ui.focus_pane_id(pane_id);
    ui.focus = FocusArea::View;
    let Some(pane) = ui.find_pane_mut(pane_id) else {
        return;
    };
    if let Some(path) = &target {
        if pane.selection.contains(path) {
            pane.cursor = Some(path.clone());
            pane.anchor = Some(path.clone());
        } else {
            pane.select_only(path.clone());
        }
    } else {
        pane.clear_selection();
    }
    ui.context_menu = Some(ContextMenuState {
        point,
        target,
        drive: None,
        place: None,
        tab: None,
    });
}

enum NameProblem {
    Invalid,
    Exists,
}

fn name_problem(dir: Option<&Path>, name: &str) -> Option<NameProblem> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\0')
        || name == "."
        || name == ".."
        || name.len() > NAME_MAX_BYTES
    {
        return Some(NameProblem::Invalid);
    }
    if dir.is_some_and(|dir| dir.join(name).symlink_metadata().is_ok()) {
        return Some(NameProblem::Exists);
    }
    None
}

pub fn commit_inline_edit(ui: &mut Ui) {
    let Some(inline) = ui.inline_edit.take() else {
        return;
    };
    let Some(pane) = ui.find_pane(inline.pane) else {
        return;
    };
    let location = pane.location.clone();
    let name = inline.edit.text.trim().to_string();
    match inline.kind {
        InlineKind::Rename(target) => {
            let original = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name == original {
                return;
            }
            match name_problem(None, &name) {
                Some(NameProblem::Exists) => {
                    toast(ui, &format!("“{name}” already exists here"), None)
                }
                Some(NameProblem::Invalid) => {}
                None => {
                    let id = ui
                        .services
                        .submit_operation(ui.id, Operation::Rename { path: target, name });
                    track_job(ui, id, "Rename");
                }
            }
        }
        kind => {
            let Some(parent) = location.native_path().map(Path::to_path_buf) else {
                return;
            };
            match name_problem(Some(&parent), &name) {
                Some(NameProblem::Exists) => {
                    toast(ui, &format!("“{name}” already exists here"), None)
                }
                Some(NameProblem::Invalid) => {}
                None => {
                    ui.pending_select = Some(parent.join(&name));
                    let (op, label) = if matches!(kind, InlineKind::NewFolder) {
                        (Operation::CreateDir { parent, name }, "New Folder")
                    } else {
                        (
                            Operation::CreateFile {
                                parent,
                                name,
                                contents: Vec::new(),
                            },
                            "New File",
                        )
                    };
                    let id = ui.services.submit_operation(ui.id, op);
                    track_job(ui, id, label);
                }
            }
        }
    }
}

pub fn cancel_inline_edit(ui: &mut Ui) {
    ui.inline_edit = None;
}

type WritableCache =
    parking_lot::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, Option<bool>)>>;

fn writable_cache() -> &'static WritableCache {
    static CACHE: std::sync::OnceLock<WritableCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn can_write_into(ui: &Ui, folder: &Path) -> bool {
    let mut cache = writable_cache().lock();
    let cached = cache.get(folder).copied();
    if let Some((at, known)) = cached
        && at.elapsed() < WRITABLE_TTL
    {
        return known.unwrap_or(true);
    }
    if !tally_core::operations::is_remote(folder) {
        let writable = tally_core::operations::can_write_into(folder);
        cache.insert(
            folder.to_path_buf(),
            (std::time::Instant::now(), Some(writable)),
        );
        return writable;
    }
    let previous = cached.and_then(|(_, known)| known);
    cache.insert(folder.to_path_buf(), (std::time::Instant::now(), previous));
    drop(cache);
    let folder = folder.to_path_buf();
    let services = ui.services.clone();
    std::thread::spawn(move || {
        let writable = tally_core::operations::can_write_into(&folder);
        writable_cache()
            .lock()
            .insert(folder, (std::time::Instant::now(), Some(writable)));
        if previous != Some(writable) {
            services.wake();
        }
    });
    previous.unwrap_or(true)
}

pub fn command_allowed(ui: &Ui, id: &str) -> bool {
    if !WRITE_COMMANDS.contains(&id) {
        return true;
    }
    let pane = ui.pane();
    let folder = match id {
        "rename" => pane
            .cursor_entry()
            .and_then(|entry| entry.path.parent())
            .map(Path::to_path_buf),
        "paste" => pane.location.transfer_destination(),
        _ => pane.location.native_path().map(Path::to_path_buf),
    };
    folder.is_none_or(|folder| can_write_into(ui, &folder))
}

pub fn start_rename(ui: &mut Ui) {
    if !command_allowed(ui, "rename") {
        return;
    }
    let Some(entry) = ui.pane().cursor_entry().cloned() else {
        tracing::warn!("rename: no cursor");
        return;
    };
    if ui.pane().selection.len() > 1 {
        ui.dialog = Some(Dialog::BatchRename {
            find: TextEdit::new(""),
            replace: TextEdit::new(""),
            regex: false,
            keep_ext: true,
        });
        return;
    }
    let name = entry.name.clone();
    let stem_len = if entry.is_dir_like() {
        name.len()
    } else {
        name.rfind('.').filter(|i| *i > 0).unwrap_or(name.len())
    };
    let mut edit = TextEdit::new(name);
    edit.anchor = 0;
    edit.focus = stem_len;
    edit.focused = true;
    let pane = ui.pane().id;
    ui.inline_edit = Some(InlineEdit {
        pane,
        kind: InlineKind::Rename(entry.path),
        edit,
    });
}

fn start_new_item(ui: &mut Ui, kind: InlineKind, unsupported: &str) {
    let location = ui.pane().location.clone();
    if !location.is_native() {
        toast(ui, unsupported, None);
        return;
    }
    if !command_allowed(ui, "new-folder") {
        return;
    }
    let mut edit = TextEdit::new("");
    edit.focused = true;
    let pane = ui.pane().id;
    ui.inline_edit = Some(InlineEdit { pane, kind, edit });
}

pub fn new_folder(ui: &mut Ui) {
    start_new_item(ui, InlineKind::NewFolder, "New folders need a local folder");
}

pub fn new_file(ui: &mut Ui) {
    start_new_item(ui, InlineKind::NewFile, "New files need a local folder");
}

pub fn trash_selection(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() {
        return;
    }
    if ui.pane().location.is_trash() {
        delete_selection(ui);
        return;
    }
    let id = ui
        .services
        .submit_operation(ui.id, Operation::Trash { paths });
    track_job(ui, id, "Move to Trash");
}

pub fn delete_selection(ui: &mut Ui) {
    let pane = ui.pane();
    let targets: Vec<_> = pane
        .selected_entries()
        .into_iter()
        .map(tally_core::operations::DeleteTarget::selected)
        .collect();
    if !targets.is_empty() {
        ui.dialog = Some(Dialog::ConfirmDelete {
            targets,
            in_trash: pane.location.is_trash(),
        });
    }
}

pub fn copy_selection_tx(ui: &mut Ui, cut: bool, tx: &mut Tx) {
    let paths = selected_paths(ui);
    if !paths.is_empty() {
        crate::clipboard::set(paths, cut, tx);
    }
}

pub fn paste_paths(ui: &mut Ui, paths: Vec<PathBuf>, cut: bool) -> Option<u64> {
    let Some(dest) = ui.pane().location.transfer_destination() else {
        toast(ui, "Paste needs a folder", None);
        return None;
    };
    let op = if cut {
        Operation::Move { paths, dest }
    } else {
        Operation::Copy { paths, dest }
    };
    let label = if cut { "Move" } else { "Copy" };
    let id = ui.services.submit_operation(ui.id, op);
    track_job(ui, id, label);
    Some(id)
}

pub fn refresh(ui: &mut Ui) {
    ui.pane_mut().folder_sizes.clear();
    ui.reload_current();
    ui.services.refresh_places();
}

pub fn toggle_hidden(ui: &mut Ui) {
    let hidden = !ui.pane().show_hidden;
    ui.pane_mut().show_hidden = hidden;
    persist_view(ui);
    ui.reload_current();
}

fn zoom_step(levels: &[f32], current: f32, delta: f32) -> f32 {
    let last = levels[levels.len() - 1];
    if delta > 0.0 {
        levels
            .iter()
            .copied()
            .find(|size| *size > current + 0.5)
            .unwrap_or(last)
    } else {
        levels
            .iter()
            .rev()
            .copied()
            .find(|size| *size < current - 0.5)
            .unwrap_or(levels[0])
    }
}

pub fn zoom(ui: &mut Ui, delta: f32) {
    use tally_core::config::{GRID_ICON_SIZES, LIST_ICON_SIZES};
    let config = ui.services.config();
    ui.icon_size = None;
    match ui.pane().view {
        ViewMode::Grid => {
            let next = zoom_step(&GRID_ICON_SIZES, config.views.grid_icon_size, delta);
            ui.services
                .update_config(move |c| c.views.grid_icon_size = next);
        }
        ViewMode::List => {
            let next = zoom_step(&LIST_ICON_SIZES, config.list_icon_size(), delta);
            ui.services
                .update_config(move |c| c.views.list_icon_size = next);
        }
        ViewMode::Miller => {
            let next = zoom_step(&LIST_ICON_SIZES, config.miller_icon_size(), delta);
            ui.services
                .update_config(move |c| c.views.miller_icon_size = next);
        }
    }
}

pub fn open_glance(ui: &mut Ui) {
    let Some(entry) = ui.pane().cursor_entry().cloned() else {
        return;
    };
    let index = ui
        .pane()
        .visible_entries()
        .position(|e| e.path == entry.path)
        .unwrap_or(0);
    let request = crate::services::NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let content = if entry.is_dir_like() {
        GlanceContent::Error("Folders have no preview".into())
    } else if entry
        .path
        .to_string_lossy()
        .to_lowercase()
        .ends_with(".pdf")
    {
        GlanceContent::Loading
    } else {
        if tally_core::xdg::detect_mime(&entry.path).starts_with("video/") {
            GlanceContent::Video
        } else {
            GlanceContent::Loading
        }
    };
    ui.glance = Some(Glance {
        entry,
        index,
        zoom: rune_kit::ImageZoom::new(),
        content,
        player: None,
    });
    crate::glance::request_preview(ui, request);
}

pub fn close_glance(ui: &mut Ui, tx: &mut Tx) {
    if let Some(glance) = &mut ui.glance
        && glance.zoom.zoomed()
    {
        glance.zoom.fit(tx);
        return;
    }
    ui.glance = None;
}

pub fn glance_step(ui: &mut Ui, delta: isize) {
    crate::glance::step(ui, delta);
}

pub fn miller_click(ui: &mut Ui, pane_id: u64, column_location: Location, path: PathBuf) {
    ui.focus = FocusArea::View;
    if let Some(pane) = ui.find_pane_mut(pane_id) {
        let position = pane
            .miller
            .iter()
            .position(|c| c.location == column_location)
            .unwrap_or(pane.miller_active);
        pane.miller_select(position, path);
    }
    ui.update_window_info();
}

pub fn miller_open(ui: &mut Ui, path: PathBuf) {
    let is_folder = ui.pane().entry(&path).is_some_and(|e| e.is_dir_like());
    if is_folder {
        miller_right(ui);
    } else {
        open_entry(ui, path, Mods::default());
    }
}

pub fn miller_right(ui: &mut Ui) -> bool {
    let config = ui.services.config();
    let window = ui.id;
    let follow = config.advanced.follow_symlinks;
    let pane = ui.pane_mut();
    let wanted = pane.miller_wanted();
    let request = if wanted.is_some() && wanted != pane.miller_child_path() {
        pane.miller_set_child(wanted, &config)
            .map(|request| (request, pane.show_hidden))
    } else {
        None
    };
    let entered = pane.miller_enter();
    if let Some(((id, location), show_hidden)) = request {
        ui.services.start_listing(
            window,
            id,
            1,
            location,
            show_hidden,
            config.views.show_backups,
            follow,
            None,
        );
    }
    if entered {
        ui.update_window_info();
    }
    entered
}

pub fn miller_left(ui: &mut Ui) {
    if ui.pane_mut().miller_leave() {
        ui.update_window_info();
        return;
    }
    let from = ui.pane().location.native_path().map(Path::to_path_buf);
    if ui.pane().location.parent().is_some() {
        ui.go_up();
        if let Some(path) = from {
            ui.pane_mut().pending_selection = vec![path];
        }
    }
}

pub fn miller_poll(ui: &mut Ui, tx: &mut rune::Tx) -> bool {
    let config = ui.services.config();
    let window = ui.id;
    let now = std::time::Instant::now();
    let mut changed = false;
    let mut requests = Vec::new();
    for tab in &mut ui.tabs {
        for pane in &mut tab.panes {
            if pane.view != ViewMode::Miller {
                pane.miller_pending = None;
                continue;
            }
            if pane.miller_scroll_end {
                pane.miller_scroll_end = false;
                tx.scroll_to_x(format!("miller-{}-scroll", pane.id), 1_000_000.0);
                changed = true;
            }
            let wanted = pane.miller_wanted();
            if wanted == pane.miller_child_path() {
                pane.miller_pending = None;
                continue;
            }
            let Some(path) = wanted else {
                pane.miller_set_child(None, &config);
                changed = true;
                continue;
            };
            let due = match &pane.miller_pending {
                Some((pending, at)) if *pending == path => *at,
                _ => {
                    let at = now + crate::state::MILLER_DEBOUNCE;
                    pane.miller_pending = Some((path.clone(), at));
                    at
                }
            };
            if now < due {
                tx.wake_after(due - now);
                continue;
            }
            if let Some(request) = pane.miller_set_child(Some(path), &config) {
                requests.push((request, pane.show_hidden));
            }
            changed = true;
        }
    }
    for ((id, location), show_hidden) in requests {
        ui.services.start_listing(
            window,
            id,
            1,
            location,
            show_hidden,
            config.views.show_backups,
            config.advanced.follow_symlinks,
            None,
        );
    }
    changed
}

pub fn extract_here(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        let members: Vec<String> = if ui.pane().selection.is_empty() {
            Vec::new()
        } else {
            ui.pane()
                .selection
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect()
        };
        let dest = a.source.parent().unwrap_or(Path::new("/")).to_path_buf();
        let stem = a
            .source
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Extracted".into());
        let folder = tally_core::operations::unique_path(&dest.join(stem));
        let password = ui.pane().archive_password.clone();
        let id = ui.services.submit_operation(
            ui.id,
            Operation::Extract {
                archive: a.source,
                members: (!members.is_empty()).then_some(members),
                dest: folder,
                password,
            },
        );
        track_job(ui, id, "Extract");
        return;
    }
    let paths = selected_paths(ui);
    for path in paths {
        if archive::format_for(&path).is_none() {
            continue;
        }
        let dest = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Extracted".into());
        let folder = tally_core::operations::unique_path(&dest.join(stem));
        let id = ui.services.submit_operation(
            ui.id,
            Operation::Extract {
                archive: path,
                members: None,
                dest: folder,
                password: None,
            },
        );
        track_job(ui, id, "Extract");
    }
}

pub fn compress_dialog(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() {
        return;
    }
    let name = archive::suggested_name(&paths);
    ui.dialog = Some(Dialog::Compress {
        name: TextEdit::new(name),
        format: ArchiveFormat::Zip,
        compression: Compression::Balanced,
        password: TextEdit::new(""),
        sources: paths,
        error: None,
    });
}

pub fn track_job(ui: &mut Ui, id: u64, label: &str) {
    ui.jobs.push(crate::services::JobView {
        queued: true,
        id,
        label: label.to_string(),
        progress: Default::default(),
        running: true,
        paused: false,
        report: None,
        origin: Some(ui.pane().location.clone()),
        diagnostic: None,
    });
    trim_jobs(&mut ui.jobs);
}

pub fn trim_jobs(jobs: &mut Vec<crate::services::JobView>) {
    const RECENT_JOBS: usize = 12;
    while jobs.len() > RECENT_JOBS {
        let Some(index) = jobs.iter().position(|job| !job.running) else {
            break;
        };
        jobs.remove(index);
    }
}

pub fn toast(ui: &mut Ui, title: &str, detail: Option<String>) {
    let title = crate::diagnostics::sanitize_toast_text(title);
    let detail = detail
        .map(|value| crate::diagnostics::sanitize_toast_text(&value))
        .filter(|value| !value.is_empty());
    push_toast(
        ui,
        crate::state::ToastState {
            title,
            detail,
            error: None,
        },
        TOAST_SECONDS,
    );
}

pub fn report_notices(ui: &mut Ui, id: u64, report: &tally_core::operations::OpReport) {
    if let Some((title, detail)) = restore_notice(report) {
        toast(ui, &title, Some(detail));
    }
    if report.cancelled && report.failed.is_empty() && !ui.jobs.iter().any(|job| job.id == id) {
        let (title, detail) = closed_window_notice(report);
        toast(ui, &title, Some(detail));
    }
}

fn closed_window_notice(report: &tally_core::operations::OpReport) -> (String, String) {
    let operation = if report.operation.is_empty() {
        "File operation"
    } else {
        &report.operation
    };
    let mut finished: Vec<&PathBuf> = report
        .completed
        .iter()
        .chain(&report.moved)
        .chain(&report.copied)
        .map(|(_, to)| to)
        .chain(&report.created)
        .collect();
    finished.sort();
    finished.dedup();
    let mut lines = vec![report.summary()];
    lines.extend(
        finished
            .iter()
            .take(NOTICE_PATHS_SHOWN)
            .map(|path| path.display().to_string()),
    );
    if finished.len() > NOTICE_PATHS_SHOWN {
        lines.push(format!("and {} more", finished.len() - NOTICE_PATHS_SHOWN));
    }
    (
        format!("{operation} stopped when its window closed"),
        lines.join("\n"),
    )
}

fn restore_notice(report: &tally_core::operations::OpReport) -> Option<(String, String)> {
    let renamed: Vec<_> = report.restored.iter().filter(|r| r.renamed()).collect();
    let title = match renamed.as_slice() {
        [] => return None,
        [one] => format!(
            "Restored as “{}”",
            one.target
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ),
        many => format!("Restored {} items under new names", many.len()),
    };
    let mut lines: Vec<String> = renamed
        .iter()
        .take(NOTICE_PATHS_SHOWN)
        .map(|r| r.target.display().to_string())
        .collect();
    if renamed.len() > NOTICE_PATHS_SHOWN {
        lines.push(format!("and {} more", renamed.len() - NOTICE_PATHS_SHOWN));
    }
    Some((title, lines.join("\n")))
}

pub fn error_toast(ui: &mut Ui, report: crate::diagnostics::ErrorReport) {
    let title = report.title.clone();
    let detail = report.toast_detail();
    push_toast(
        ui,
        crate::state::ToastState {
            title,
            detail,
            error: Some(report),
        },
        ERROR_TOAST_SECONDS,
    );
}

pub fn error_with_location(
    ui: &mut Ui,
    title: &str,
    detail: impl Into<String>,
    operation: Option<&str>,
) {
    let mut report =
        crate::diagnostics::ErrorReport::new(title, detail).location(&ui.pane().location);
    if let Some(operation) = operation {
        report = report.operation(operation);
    }
    error_toast(ui, report);
}

pub fn error_for_path(
    ui: &mut Ui,
    title: &str,
    path: &Path,
    detail: impl Into<String>,
    operation: Option<&str>,
) {
    let message = detail.into();
    let mut report = crate::diagnostics::ErrorReport::new(title, message.clone())
        .location(&ui.pane().location)
        .target_path(path);
    if let Some(operation) = operation {
        report = report.operation(operation);
    }
    report.push_item(Some(path), message);
    error_toast(ui, report);
}

pub fn error_for_remote(
    ui: &mut Ui,
    title: &str,
    uri: &str,
    detail: impl Into<String>,
    operation: &str,
) {
    let message = detail.into();
    let mut report = crate::diagnostics::ErrorReport::new(title, message.clone())
        .operation(operation)
        .location(&ui.pane().location)
        .target(uri);
    report.push_item_str(Some(uri), message);
    error_toast(ui, report);
}

pub fn error_for_drive(
    ui: &mut Ui,
    title: &str,
    device: &Path,
    name: &str,
    detail: impl Into<String>,
    operation: &str,
) {
    let message = detail.into();
    let target = if name.is_empty() || name == device.display().to_string() {
        device.display().to_string()
    } else {
        format!("{name} ({})", device.display())
    };
    let mut report = crate::diagnostics::ErrorReport::new(title, message.clone())
        .operation(operation)
        .target(target);
    report.push_item(Some(device), message);
    error_toast(ui, report);
}

pub fn error_for_op(ui: &mut Ui, id: u64, label: &str, report: &tally_core::operations::OpReport) {
    let job = ui.jobs.iter_mut().find(|j| j.id == id);
    let origin = job.as_ref().and_then(|j| j.origin.as_ref());
    let diagnostic = crate::diagnostics::ErrorReport::from_op_report(label, report, origin);
    if let Some(job) = job {
        job.diagnostic = Some(diagnostic.clone());
    }
    error_toast(ui, diagnostic);
}

pub fn open_error_details(ui: &mut Ui, toast_id: u64) {
    let report = ui
        .toasts
        .entries()
        .iter()
        .find(|entry| entry.id == toast_id)
        .and_then(|entry| entry.options.error.clone());
    let Some(report) = report else {
        return;
    };
    let now = ui.toast_clock.elapsed().as_secs_f64();
    let _ = ui.toasts.step(rune_kit::ToastEvent::Dismissed {
        id: Some(toast_id),
        now,
    });
    open_error_report(ui, report);
}

pub fn open_error_report(ui: &mut Ui, report: crate::diagnostics::ErrorReport) {
    ui.operations_open = false;
    ui.dialog = Some(Dialog::ErrorDetails {
        report,
        copy_state: rune_kit::CopyButtonState::new(),
        copy_error: None,
    });
}

fn push_toast(ui: &mut Ui, options: crate::state::ToastState, secs: f64) {
    let now = ui.toast_clock.elapsed().as_secs_f64();
    let key = format!(
        "{}\0{}\0{}",
        options.title,
        options.detail.as_deref().unwrap_or_default(),
        options.error.is_some()
    );
    let _ = ui.toasts.step(rune_kit::ToastEvent::Shown {
        key,
        options,
        secs: Some(secs),
        now,
    });
    if ui.toasts.entries().len() > TOAST_LIMIT {
        let id = ui.toasts.entries()[0].id;
        let _ = ui
            .toasts
            .step(rune_kit::ToastEvent::Dismissed { id: Some(id), now });
    }
}

pub fn set_search_scope(ui: &mut Ui, scope: TypingMode) {
    ui.search_scope = scope;
    run_search(ui);
}

pub fn run_search(ui: &mut Ui) {
    let query = ui.search_edit.text.trim().to_string();
    let scope = ui.search_scope;
    let pane_id = ui.pane().id;
    if query.is_empty() {
        ui.services.cancel_search(pane_id);
        let pane = ui.pane_mut();
        pane.filter = None;
        pane.clear_search_state();
        return;
    }
    match scope {
        TypingMode::Filter | TypingMode::TypeAhead => {
            ui.services.cancel_search(pane_id);
            let pane = ui.pane_mut();
            pane.clear_search_state();
            pane.filter = Some(query);
            pane.rebuild_rows();
        }
        TypingMode::Search => {
            let config = ui.services.config();
            let Some((root_path, generation, show_hidden)) = ({
                let pane = ui.pane_mut();
                let root = pane.location.clone();
                root.native_path().map(|path| {
                    let root_path = path.to_path_buf();
                    if pane.search_backup.is_none() {
                        pane.search_backup = Some(std::mem::take(&mut pane.entries));
                    } else {
                        pane.entries.clear();
                    }
                    pane.filter = None;
                    pane.rows.clear();
                    pane.order.clear();
                    pane.generation += 1;
                    let generation = pane.generation;
                    pane.search = Some(crate::state::SearchView {
                        results: Vec::new(),
                        scanned: 0,
                        done: false,
                        generation,
                        loading: true,
                    });
                    (root_path, generation, pane.show_hidden)
                })
            }) else {
                ui.services.cancel_search(pane_id);
                return;
            };
            ui.services.start_search(
                ui.id,
                pane_id,
                generation,
                root_path,
                query,
                SearchOptions {
                    list: tally_core::listing::ListOptions {
                        show_hidden,
                        show_backups: config.views.show_backups,
                        follow_links: true,
                        archive_password: None,
                    },
                    max_results: 20_000,
                    max_depth: 0,
                    skip: Vec::new(),
                    priority: Vec::new(),
                    respect_ignore: true,
                },
            );
        }
    }
}

pub fn clear_search(ui: &mut Ui) {
    ui.search_edit = TextEdit::new("");
    ui.search_open = false;
    let pane_id = ui.pane().id;
    ui.services.cancel_search(pane_id);
    let pane = ui.pane_mut();
    pane.filter = None;
    pane.clear_search_state();
}

pub fn show_settings(ui: &mut Ui, tab: Option<usize>) {
    let mut state = ui
        .settings
        .take()
        .unwrap_or_else(crate::settings::SettingsState::new);
    if let Some(tab) = tab {
        state.tab = tab;
    }
    ui.settings = Some(state);
}

pub fn ensure_folder_tree(ui: &mut Ui) {
    if ui.folder_tree.is_some() || !ui.services.config().appearance.sidebar_tree {
        return;
    }
    let Some(home) = dirs::home_dir() else { return };
    let mut paths: Vec<(String, ())> = vec![(home.to_string_lossy().into_owned(), ())];
    for entry in walkdir::WalkDir::new(&home)
        .max_depth(3)
        .follow_links(false)
        .into_iter()
        .flatten()
        .take(900)
    {
        if entry.path() == home || !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        paths.push((entry.path().to_string_lossy().into_owned(), ()));
    }
    let mut tree = rune_kit::FileTree::new().build(paths);
    let current = ui
        .pane()
        .location
        .native_path()
        .map(|p| p.to_string_lossy().into_owned());
    if let Some(current) = current {
        tree.expand_to(&current);
        tree.select(&current);
    }
    ui.folder_tree = Some(tree);
}

pub fn toggle_sidebar(ui: &mut Ui) {
    ui.sidebar_open = !ui.sidebar_open;
    let open = ui.sidebar_open;
    ui.services
        .update_config(|c| c.appearance.show_sidebar = open);
}

pub fn toggle_preview(ui: &mut Ui) {
    ui.preview_open = !ui.preview_open;
    let open = ui.preview_open;
    ui.services
        .update_config(|c| c.appearance.show_preview = open);
}

pub fn step_interface_scale(ui: &mut Ui, direction: i32) {
    let next = ui
        .services
        .config()
        .appearance
        .step_interface_scale(direction);
    ui.services
        .update_config(move |c| c.appearance.interface_scale = next);
}

pub fn zoom_reset(ui: &mut Ui) {
    ui.icon_size = None;
    match ui.pane().view {
        ViewMode::List => ui.services.update_config(|c| c.views.list_icon_size = 0.0),
        ViewMode::Miller => ui
            .services
            .update_config(|c| c.views.miller_icon_size = 0.0),
        ViewMode::Grid => ui
            .services
            .update_config(|c| c.views.grid_icon_size = tally_core::config::GRID_ICON_DEFAULT),
    }
}

pub fn go_home(ui: &mut Ui) {
    ui.navigate(Location::home());
}

pub fn mount_drive_async(ui: &mut Ui, drive: tally_core::mounts::Drive) {
    mount_or_unlock(ui, drive, None);
}

fn begin_drive(ui: &mut Ui, drive: &tally_core::mounts::Drive) -> bool {
    ui.drive_busy.insert(drive.device.clone())
}

fn mount_or_unlock(ui: &mut Ui, drive: tally_core::mounts::Drive, password: Option<String>) {
    if !begin_drive(ui, &drive) {
        return;
    }
    let services = ui.services.clone();
    let window = ui.id;
    let pane = ui.pane().id;
    let location = ui.pane().location.clone();
    let device = drive.device.clone();
    std::thread::spawn(move || {
        let result = match password {
            Some(password) => tally_core::mounts::unlock(&drive, &password),
            None => tally_core::mounts::mount(&drive),
        };
        services.refresh_places();
        services.push(
            window,
            crate::services::Event::Mounted {
                pane,
                location,
                device,
                result: result.map_err(|e| e.to_string()),
            },
        );
    });
}

pub fn drive_context(ui: &mut Ui, drive: tally_core::mounts::Drive, point: PointerPress) {
    ui.context_menu = Some(ContextMenuState {
        point,
        target: None,
        drive: Some(drive),
        place: None,
        tab: None,
    });
}

pub fn place_context(ui: &mut Ui, place: Location, point: PointerPress) {
    ui.context_menu = Some(ContextMenuState {
        point,
        target: None,
        drive: None,
        place: Some(place),
        tab: None,
    });
}

pub fn request_eject(ui: &mut Ui, drive: tally_core::mounts::Drive) {
    queue_removal(ui, crate::services::Removal::Check(drive));
}

fn queue_removal(ui: &mut Ui, request: crate::services::Removal) {
    let key = request.key().to_owned();
    if !ui.drive_busy.insert(key.clone()) {
        return;
    }
    if let Err(error) = ui.services.submit_removal(ui.id, request) {
        ui.drive_busy.remove(&key);
        error_for_drive(ui, "Could not queue removal", &key, "", error, "Remove");
    }
}

pub fn eject_drive(ui: &mut Ui, drive: tally_core::mounts::Drive) {
    queue_removal(
        ui,
        crate::services::Removal::Drive(drive, crate::services::DriveAction::Eject),
    );
}

pub fn unmount_drive(ui: &mut Ui, drive: tally_core::mounts::Drive) {
    if !drive.can_unmount() {
        error_for_drive(
            ui,
            "Could not unmount drive",
            &drive.device,
            &drive.name,
            "This volume holds the running system",
            "Unmount",
        );
        return;
    }
    queue_removal(
        ui,
        crate::services::Removal::Drive(drive, crate::services::DriveAction::Unmount),
    );
}

pub fn toggle_pin(ui: &mut Ui, path: PathBuf) {
    let mut bookmarks = tally_core::xdg::read_bookmarks();
    let uri = tally_core::location::file_uri(&path);
    let title = if let Some(index) = bookmarks.iter().position(|b| b.uri == uri) {
        bookmarks.remove(index);
        "Unpinned"
    } else {
        bookmarks.push(tally_core::xdg::Bookmark {
            uri,
            label: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
        });
        "Pinned to sidebar"
    };
    match tally_core::xdg::write_bookmarks(&bookmarks) {
        Ok(()) => {
            ui.bookmarks = bookmarks;
            toast(ui, title, Some(path.display().to_string()));
        }
        Err(e) => error_for_path(
            ui,
            "Could not update bookmarks",
            &path,
            e.to_string(),
            Some("Bookmarks"),
        ),
    }
}

pub fn confirm_delete(ui: &mut Ui) {
    if !matches!(ui.dialog, Some(Dialog::ConfirmDelete { .. })) {
        return;
    }
    if let Some(Dialog::ConfirmDelete { targets, in_trash }) = ui.dialog.take() {
        let id = ui
            .services
            .submit_operation(ui.id, Operation::Delete { targets, in_trash });
        track_job(ui, id, "Delete");
    }
}

pub fn confirm_batch_rename(ui: &mut Ui) {
    let Some(Dialog::BatchRename {
        find,
        replace,
        regex,
        keep_ext,
    }) = &ui.dialog
    else {
        return;
    };
    let find = find.text.clone();
    let replace = replace.text.clone();
    let regex_mode = *regex;
    let keep_ext = *keep_ext;
    let selected: Vec<PathBuf> = ui.pane().selection.iter().cloned().collect();
    ui.dialog = None;
    let mut pairs = Vec::new();
    for path in selected {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let (stem, ext) = if keep_ext {
            match name.rfind('.') {
                Some(i) if i > 0 => (name[..i].to_string(), name[i..].to_string()),
                _ => (name.clone(), String::new()),
            }
        } else {
            (name.clone(), String::new())
        };
        let renamed = if regex_mode {
            match regex::Regex::new(&find) {
                Ok(re) => re.replace_all(&stem, replace.as_str()).into_owned(),
                Err(e) => {
                    error_with_location(
                        ui,
                        "Invalid regular expression",
                        e.to_string(),
                        Some("Batch Rename"),
                    );
                    return;
                }
            }
        } else if find.is_empty() {
            stem.clone()
        } else {
            stem.replace(&find, &replace)
        };
        let new_name = format!("{renamed}{ext}");
        if let Err(e) = tally_core::operations::valid_name(&new_name) {
            error_for_path(
                ui,
                "Invalid file name",
                &path,
                e.to_string(),
                Some("Batch Rename"),
            );
            return;
        }
        if new_name != name
            && let Some(parent) = path.parent().map(Path::to_path_buf)
        {
            pairs.push((path, parent.join(new_name)));
        }
    }
    if pairs.is_empty() {
        return;
    }
    let id = ui
        .services
        .submit_operation(ui.id, Operation::BatchRename { pairs });
    track_job(ui, id, "Batch Rename");
}

pub fn open_properties(ui: &mut Ui, path: PathBuf) {
    let entry = ui
        .pane()
        .entry(&path)
        .cloned()
        .unwrap_or_else(|| tally_core::Entry::from_path(&path, true));
    if let Some(error) = entry.error {
        error_for_path(
            ui,
            "Could not read properties",
            &path,
            error,
            Some("Properties"),
        );
        return;
    }
    if !entry.is_dir_like() {
        ui.services.request_media_info(ui.id, entry.path.clone());
    }
    ui.dialog = Some(Dialog::Properties { entry, info: None });
}

pub fn open_with_dialog(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() {
        return;
    }
    let mime = tally_core::xdg::detect_mime(&paths[0]);
    let apps = tally_core::xdg::apps_for(&mime);
    ui.open_with_apps = apps;
    ui.open_with_default = tally_core::xdg::default_app(&mime);
    ui.open_with_filter.replace_text("");
    ui.open_with_selected = 0;
    ui.dialog = Some(Dialog::OpenWith { paths });
}

pub fn open_terminal(ui: &mut Ui, path: PathBuf) {
    let config = ui.services.config();
    if let Err(e) = tally_core::xdg::open_terminal(&path, &config.general.terminal_command) {
        error_for_path(
            ui,
            "Could not open a terminal",
            &path,
            e.to_string(),
            Some("Open Terminal"),
        );
    }
}

pub fn restore_selection(ui: &mut Ui) {
    let entries: Vec<tally_core::Entry> =
        ui.pane().selected_entries().into_iter().cloned().collect();
    restore_entries(ui, entries);
}

fn restore_entries(ui: &mut Ui, entries: Vec<tally_core::Entry>) {
    if !entries.is_empty() {
        let id = ui
            .services
            .submit_operation(ui.id, Operation::Restore { entries });
        track_job(ui, id, "Restore");
    }
}

pub fn empty_trash(ui: &mut Ui) {
    let services = ui.services.clone();
    let window = ui.id;
    std::thread::spawn(move || {
        let result = tally_core::trash::list_items()
            .and_then(|items| {
                let size = items.iter().fold(0u64, |n, i| n.saturating_add(i.size));
                let targets = items
                    .into_iter()
                    .map(|item| tally_core::operations::DeleteTarget::local(item.trashed_path))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok((targets, size))
            })
            .map_err(|e| e.to_string());
        services.push(window, crate::services::Event::TrashSummary(result));
    });
}

pub fn extract_to_dialog(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        let stem = a
            .source
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Extracted".into());
        let dest = a.source.parent().unwrap_or(Path::new("/")).join(stem);
        let members: Vec<String> = ui
            .pane()
            .selection
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        ui.dialog = Some(Dialog::ExtractTo {
            path: TextEdit::new(dest.display().to_string()),
            archive: a.source,
            members: (!members.is_empty()).then_some(members),
        });
        return;
    }
    let paths = selected_paths(ui);
    let Some(path) = paths.first().cloned() else {
        return;
    };
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Extracted".into());
    let dest = path.parent().unwrap_or(Path::new("/")).join(stem);
    ui.dialog = Some(Dialog::ExtractTo {
        path: TextEdit::new(dest.display().to_string()),
        archive: path,
        members: None,
    });
}

pub fn confirm_extract_to(ui: &mut Ui) {
    let Some(Dialog::ExtractTo {
        path,
        archive,
        members,
    }) = &ui.dialog
    else {
        return;
    };
    let dest = PathBuf::from(path.text.trim());
    let dest = if dest.exists() {
        tally_core::operations::unique_path(&dest)
    } else {
        dest
    };
    let archive = archive.clone();
    let members = members.clone();
    let password = match &ui.pane().location {
        Location::Archive(a) if a.source == archive => ui.pane().archive_password.clone(),
        _ => None,
    };
    ui.dialog = None;
    if dest.as_os_str().is_empty() {
        return;
    }
    let id = ui.services.submit_operation(
        ui.id,
        Operation::Extract {
            archive,
            members,
            dest,
            password,
        },
    );
    track_job(ui, id, "Extract");
}

pub fn confirm_compress(ui: &mut Ui) {
    let Some(Dialog::Compress {
        name,
        format,
        compression,
        password,
        sources,
        ..
    }) = &ui.dialog
    else {
        return;
    };
    let name = name.text.trim().to_string();
    let format = *format;
    let compression = *compression;
    let password = (!password.text.is_empty()).then(|| password.text.clone());
    let sources = sources.clone();
    let Some(parent) = ui.pane().location.native_path().map(Path::to_path_buf) else {
        toast(ui, "Compress needs a local folder", None);
        return;
    };
    if let Err(e) = tally_core::operations::valid_name(&name) {
        if let Some(Dialog::Compress { error, .. }) = &mut ui.dialog {
            *error = Some(e.to_string());
        }
        return;
    }
    let suffix = format!(".{}", format.label().to_ascii_lowercase());
    let name = if name.ends_with(&suffix) {
        name
    } else {
        format!("{name}{suffix}")
    };
    let dest = parent.join(name);
    ui.dialog = None;
    let id = ui.services.submit_operation(
        ui.id,
        Operation::Compress {
            sources,
            dest,
            format,
            compression,
            password,
        },
    );
    track_job(ui, id, "Compress");
}

pub fn confirm_archive_password(ui: &mut Ui) {
    let Some(Dialog::Password { action, edit }) = &ui.dialog else {
        return;
    };
    let password = edit.text.clone();
    match action {
        PendingArchive::Extract {
            archive,
            members,
            dest,
        } => {
            let pending = Operation::Extract {
                archive: archive.clone(),
                members: members.clone(),
                dest: dest.clone(),
                password: Some(password),
            };
            ui.dialog = None;
            let id = ui.services.submit_operation(ui.id, pending);
            track_job(ui, id, "Extract");
        }
        PendingArchive::Browse { pane, source } => {
            let pane_id = *pane;
            let source = source.clone();
            ui.dialog = None;
            if let Some(pane) = ui.find_pane_mut(pane_id)
                && matches!(&pane.location, Location::Archive(a) if a.source == source)
            {
                pane.archive_password = Some(password);
            }
            let config = ui.services.config();
            ui.start_pane_listing(pane_id, &config);
        }
    }
}

fn same_filesystem(files: &[PathBuf], dest: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if tally_core::operations::is_remote(dest)
        || files.iter().any(|p| tally_core::operations::is_remote(p))
    {
        return false;
    }
    let Ok(target) = dest.metadata() else {
        return false;
    };
    let mut parents = std::collections::HashSet::new();
    !files.is_empty()
        && files.iter().all(|file| {
            file.parent().is_some_and(|parent| {
                !parents.insert(parent) || parent.metadata().is_ok_and(|m| m.dev() == target.dev())
            })
        })
}

fn droppable(dest: &Path, files: &[PathBuf]) -> Vec<PathBuf> {
    files
        .iter()
        .filter(|p| {
            p.parent() != Some(dest)
                && !dest.starts_with(p.as_path())
                && (p.is_absolute() || tally_core::operations::is_remote(p))
        })
        .cloned()
        .collect()
}

pub fn drop_files(
    ui: &mut Ui,
    pane_id: u64,
    target: Option<PathBuf>,
    files: &[PathBuf],
    mods: Mods,
) {
    let Some(pane) = ui.find_pane(pane_id) else {
        return;
    };
    let dest = target.or_else(|| pane.location.transfer_destination());
    let Some(dest) = dest else {
        toast(ui, "Drops need a folder", None);
        return;
    };
    drop_into(ui, dest, files, mods);
}

pub fn drop_operation(
    ui: &Ui,
    dest: &Path,
    files: &[PathBuf],
    mods: Mods,
) -> Option<rune::DragOperation> {
    use rune::DragOperation;
    use tally_core::config::DropAction;
    match (mods.ctrl, mods.shift) {
        (true, true) => return Some(DragOperation::Link),
        (true, false) => return Some(DragOperation::Copy),
        (false, true) => return Some(DragOperation::Move),
        _ => {}
    }
    match ui.services.config().general.drop_action {
        DropAction::Auto => Some(if same_filesystem(files, dest) {
            DragOperation::Move
        } else {
            DragOperation::Copy
        }),
        DropAction::Copy => Some(DragOperation::Copy),
        DropAction::Move => Some(DragOperation::Move),
        DropAction::Menu => None,
    }
}

pub fn drop_feedback(ui: &Ui, dest: &Path, info: &rune::DropInfo) -> rune::DropFeedback {
    if !can_write_into(ui, dest) {
        return rune::DropFeedback::none();
    }
    match drop_operation(ui, dest, info.paths(), info.mods()) {
        Some(op) => rune::DropFeedback::from(op),
        None => rune::DropFeedback::from(rune::DragOperation::Copy),
    }
}

pub fn drop_into(ui: &mut Ui, dest: PathBuf, files: &[PathBuf], mods: Mods) {
    use rune::DragOperation;
    let files = droppable(&dest, files);
    if files.is_empty() || !can_write_into(ui, &dest) {
        return;
    }
    let Some(kind) = drop_operation(ui, &dest, &files, mods) else {
        ui.dialog = Some(Dialog::Drop { paths: files, dest });
        return;
    };
    let (operation, label) = match kind {
        DragOperation::Move => (Operation::Move { paths: files, dest }, "Move"),
        DragOperation::Link => {
            if tally_core::operations::is_remote(&dest)
                || files.iter().any(|p| tally_core::operations::is_remote(p))
            {
                toast(ui, "Creating links requires local files and folders", None);
                return;
            }
            for path in &files {
                let Some(name) = path.file_name() else {
                    continue;
                };
                let id = ui.services.submit_operation(
                    ui.id,
                    Operation::CreateLink {
                        target: path.clone(),
                        link: dest.join(name),
                        hard: false,
                    },
                );
                track_job(ui, id, "Link");
            }
            return;
        }
        _ => (Operation::Copy { paths: files, dest }, "Copy"),
    };
    let id = ui.services.submit_operation(ui.id, operation);
    track_job(ui, id, label);
}

pub fn drop_to_trash(ui: &mut Ui, files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    let id = ui.services.submit_operation(
        ui.id,
        Operation::Trash {
            paths: files.to_vec(),
        },
    );
    track_job(ui, id, "Trash");
}

pub fn confirm_drop(ui: &mut Ui, copy: bool) {
    let Some(Dialog::Drop { paths, dest }) = &ui.dialog else {
        return;
    };
    let paths = paths.clone();
    let dest = dest.clone();
    ui.dialog = None;
    let op = if copy {
        Operation::Copy { paths, dest }
    } else {
        Operation::Move { paths, dest }
    };
    let id = ui.services.submit_operation(ui.id, op);
    track_job(ui, id, if copy { "Copy" } else { "Move" });
}

pub fn run_program(ui: &mut Ui, path: PathBuf, terminal: bool) {
    let config = ui.services.config();
    let result = if terminal {
        tally_core::xdg::run_in_terminal(&path, &config.general.terminal_command)
    } else {
        tally_core::xdg::run_program(&path)
    };
    if let Err(e) = result {
        error_for_path(
            ui,
            if terminal {
                "Could not run in a terminal"
            } else {
                "Could not run the program"
            },
            &path,
            e.to_string(),
            Some("Run Program"),
        );
    }
}

pub fn create_link(ui: &mut Ui, hard: bool) {
    let paths = selected_paths(ui);
    let mut ops = Vec::new();
    for target in paths {
        let Some(mut name) = target.file_name().map(|n| n.to_owned()) else {
            continue;
        };
        name.push(" (link)");
        let parent = target.parent().unwrap_or(Path::new("/"));
        let link = tally_core::operations::unique_path(&parent.join(name));
        ops.push(Operation::CreateLink { target, link, hard });
    }
    if ops.is_empty() {
        return;
    }
    for op in ops {
        let id = ui.services.submit_operation(ui.id, op);
        track_job(ui, id, "Create Link");
    }
}

pub fn remove_recent(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if let Err(e) = tally_core::recent::remove(&paths) {
        error_with_location(
            ui,
            "Could not update recent files",
            e.to_string(),
            Some("Recent"),
        );
    }
    ui.start_listing();
}

pub fn clear_recent(ui: &mut Ui) {
    if let Err(e) = tally_core::recent::clear() {
        error_with_location(
            ui,
            "Could not clear recent files",
            e.to_string(),
            Some("Recent"),
        );
    }
    ui.start_listing();
}

pub fn open_scripts_dialog(ui: &mut Ui) {
    let paths = selected_paths(ui);
    ui.dialog = Some(Dialog::Scripts { paths });
}

pub fn open_scripts_folder(ui: &mut Ui) {
    let dir = tally_core::xdg::scripts_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = tally_core::xdg::open_default(&dir);
    let _ = ui;
}

pub fn run_custom_script(ui: &mut Ui, script: tally_core::xdg::Script, paths: Vec<PathBuf>) {
    let cwd = ui
        .pane()
        .location
        .native_path()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")));
    if let Err(e) = tally_core::xdg::run_script(&script, &paths, &cwd) {
        error_for_path(
            ui,
            "Could not run the script",
            &script.path,
            e.to_string(),
            Some("Run Script"),
        );
    }
}

pub fn confirm_empty_trash(ui: &mut Ui) {
    if !matches!(ui.dialog, Some(Dialog::EmptyTrash { .. })) {
        return;
    }
    if let Some(Dialog::EmptyTrash { targets, .. }) = ui.dialog.take() {
        let id = ui.services.submit_operation(
            ui.id,
            Operation::Delete {
                targets,
                in_trash: true,
            },
        );
        track_job(ui, id, "Empty Trash");
    }
}

pub fn resolve_conflict(ui: &mut Ui, choice: ConflictChoice) {
    let apply = match &ui.dialog {
        Some(Dialog::Conflict { apply_to_all, .. }) => *apply_to_all,
        _ => false,
    };
    if apply {
        ui.conflict_default = Some(choice);
    }
    for (_, _, reply, _) in ui.conflicts.drain(..) {
        let _ = reply.send(choice);
    }
    ui.dialog = None;
}

pub fn confirm_unlock(ui: &mut Ui) {
    let Some(Dialog::Unlock { drive, edit, .. }) = &ui.dialog else {
        return;
    };
    let drive = drive.clone();
    let passphrase = edit.text.clone();
    ui.dialog = None;
    mount_or_unlock(ui, drive, Some(passphrase));
}

pub struct Command {
    pub id: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub shortcut: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command {
        id: "back",
        label: "Back",
        category: "Navigation",
        shortcut: "Alt+Left",
    },
    Command {
        id: "forward",
        label: "Forward",
        category: "Navigation",
        shortcut: "Alt+Right",
    },
    Command {
        id: "up",
        label: "Parent folder",
        category: "Navigation",
        shortcut: "Alt+Up",
    },
    Command {
        id: "home",
        label: "Home folder",
        category: "Navigation",
        shortcut: "Alt+Home",
    },
    Command {
        id: "refresh",
        label: "Refresh",
        category: "Navigation",
        shortcut: "F5",
    },
    Command {
        id: "goto",
        label: "Jump to folder",
        category: "Navigation",
        shortcut: "Ctrl+Shift+P",
    },
    Command {
        id: "search",
        label: "Search files",
        category: "Navigation",
        shortcut: "Ctrl+F",
    },
    Command {
        id: "edit-location",
        label: "Edit location",
        category: "Navigation",
        shortcut: "Ctrl+L",
    },
    Command {
        id: "new-tab",
        label: "New tab",
        category: "Tabs",
        shortcut: "Ctrl+T",
    },
    Command {
        id: "close-tab",
        label: "Close tab",
        category: "Tabs",
        shortcut: "Ctrl+W",
    },
    Command {
        id: "next-tab",
        label: "Next tab",
        category: "Tabs",
        shortcut: "Ctrl+Tab",
    },
    Command {
        id: "previous-tab",
        label: "Previous tab",
        category: "Tabs",
        shortcut: "Ctrl+Shift+Tab",
    },
    Command {
        id: "split",
        label: "Toggle split view",
        category: "Tabs",
        shortcut: "F3",
    },
    Command {
        id: "close-pane",
        label: "Close pane",
        category: "Tabs",
        shortcut: "Ctrl+Alt+W",
    },
    Command {
        id: "switch-pane",
        label: "Switch pane",
        category: "Tabs",
        shortcut: "F6",
    },
    Command {
        id: "new-window",
        label: "New window",
        category: "Windows",
        shortcut: "Ctrl+N",
    },
    Command {
        id: "open",
        label: "Open",
        category: "Files",
        shortcut: "Return",
    },
    Command {
        id: "glance",
        label: "Quick Look",
        category: "Files",
        shortcut: "Space",
    },
    Command {
        id: "open-with",
        label: "Open with…",
        category: "Files",
        shortcut: "",
    },
    Command {
        id: "open-terminal",
        label: "Open terminal here",
        category: "Files",
        shortcut: "F4",
    },
    Command {
        id: "rename",
        label: "Rename",
        category: "Files",
        shortcut: "F2",
    },
    Command {
        id: "new-folder",
        label: "New folder",
        category: "Files",
        shortcut: "Ctrl+Shift+N",
    },
    Command {
        id: "new-file",
        label: "New file",
        category: "Files",
        shortcut: "Ctrl+Alt+N",
    },
    Command {
        id: "cut",
        label: "Cut",
        category: "Files",
        shortcut: "Ctrl+X",
    },
    Command {
        id: "copy",
        label: "Copy",
        category: "Files",
        shortcut: "Ctrl+C",
    },
    Command {
        id: "paste",
        label: "Paste",
        category: "Files",
        shortcut: "Ctrl+V",
    },
    Command {
        id: "trash",
        label: "Move to Trash",
        category: "Files",
        shortcut: "Delete",
    },
    Command {
        id: "delete",
        label: "Delete permanently",
        category: "Files",
        shortcut: "Shift+Delete",
    },
    Command {
        id: "properties",
        label: "Properties",
        category: "Files",
        shortcut: "Alt+Return",
    },
    Command {
        id: "compress",
        label: "Compress…",
        category: "Archives",
        shortcut: "",
    },
    Command {
        id: "extract-here",
        label: "Extract here",
        category: "Archives",
        shortcut: "",
    },
    Command {
        id: "extract-to",
        label: "Extract to…",
        category: "Archives",
        shortcut: "",
    },
    Command {
        id: "select-all",
        label: "Select all",
        category: "Selection",
        shortcut: "Ctrl+A",
    },
    Command {
        id: "invert-selection",
        label: "Invert selection",
        category: "Selection",
        shortcut: "Ctrl+Shift+I",
    },
    Command {
        id: "clear-selection",
        label: "Clear selection",
        category: "Selection",
        shortcut: "Escape",
    },
    Command {
        id: "hidden",
        label: "Show hidden files",
        category: "View",
        shortcut: "Ctrl+H",
    },
    Command {
        id: "grid",
        label: "Grid view",
        category: "View",
        shortcut: "Ctrl+1",
    },
    Command {
        id: "list",
        label: "List view",
        category: "View",
        shortcut: "Ctrl+2",
    },
    Command {
        id: "miller",
        label: "Columns view",
        category: "View",
        shortcut: "Ctrl+3",
    },
    Command {
        id: "zoom-in",
        label: "Larger icons",
        category: "View",
        shortcut: "Ctrl+Plus",
    },
    Command {
        id: "zoom-out",
        label: "Smaller icons",
        category: "View",
        shortcut: "Ctrl+Minus",
    },
    Command {
        id: "zoom-reset",
        label: "Default icon size",
        category: "View",
        shortcut: "Ctrl+0",
    },
    Command {
        id: "interface-larger",
        label: "Larger interface",
        category: "View",
        shortcut: "Ctrl+Alt+Plus",
    },
    Command {
        id: "interface-smaller",
        label: "Smaller interface",
        category: "View",
        shortcut: "Ctrl+Alt+Minus",
    },
    Command {
        id: "interface-reset",
        label: "Default interface size",
        category: "View",
        shortcut: "Ctrl+Alt+0",
    },
    Command {
        id: "sidebar",
        label: "Toggle sidebar",
        category: "View",
        shortcut: "F9",
    },
    Command {
        id: "preview",
        label: "Toggle preview",
        category: "View",
        shortcut: "F8",
    },
    Command {
        id: "undo",
        label: "Undo",
        category: "History",
        shortcut: "Ctrl+Z",
    },
    Command {
        id: "redo",
        label: "Redo",
        category: "History",
        shortcut: "Ctrl+Shift+Z",
    },
    Command {
        id: "settings",
        label: "Settings",
        category: "App",
        shortcut: "Ctrl+,",
    },
    Command {
        id: "shortcuts",
        label: "Keyboard shortcuts",
        category: "App",
        shortcut: "F1",
    },
    Command {
        id: "palette",
        label: "Command palette",
        category: "App",
        shortcut: "Ctrl+P",
    },
    Command {
        id: "quit",
        label: "Quit Tally",
        category: "App",
        shortcut: "Ctrl+Q",
    },
];

pub fn default_shortcut(id: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|c| c.id == id)
        .map(|c| c.shortcut)
        .filter(|s| !s.is_empty())
}

fn browser_command(id: &str) -> bool {
    matches!(
        id,
        "new-tab"
            | "close-tab"
            | "next-tab"
            | "previous-tab"
            | "split"
            | "close-pane"
            | "switch-pane"
            | "new-window"
    )
}

pub fn run_command(ui: &mut Ui, id: &str) {
    if ui.chooser.is_some() && browser_command(id) {
        return;
    }
    {
        let mut state = ui.services.state.lock();
        state.remember_command(id, 8);
    }
    ui.services.save_state();
    match id {
        "back" => ui.go_back(),
        "forward" => ui.go_forward(),
        "up" => ui.go_up(),
        "home" => go_home(ui),
        "refresh" => refresh(ui),
        "goto" => crate::palette::open_folders(ui),
        "search" => {
            ui.search_open = true;
            ui.search_edit.focused = true;
            ui.focus = FocusArea::Search;
        }
        "edit-location" => {
            ui.location_edit = Some(TextEdit::new(ui.pane().location.display_path()));
            ui.focus = FocusArea::Location;
        }
        "new-tab" => {
            let location = ui.pane().location.clone();
            ui.add_tab(location);
        }
        "close-tab" => ui.close_tab(ui.active_tab),
        "next-tab" => {
            ui.active_tab = (ui.active_tab + 1) % ui.tabs.len();
            ui.update_window_info();
        }
        "previous-tab" => {
            ui.active_tab = (ui.active_tab + ui.tabs.len() - 1) % ui.tabs.len();
            ui.update_window_info();
        }
        "split" => ui.toggle_split(),
        "close-pane" => {
            let (tab, pane) = (ui.active_tab, ui.tab().active);
            ui.close_pane(tab, pane);
        }
        "switch-pane" => ui.switch_pane(),
        "new-window" => new_window(ui, ui.pane().location.clone()),
        "open" => {
            if let Some(path) = ui.pane().cursor.clone() {
                open_entry(ui, path, Default::default());
            }
        }
        "glance" => open_glance(ui),
        "open-with" => open_with_dialog(ui),
        "open-terminal" => {
            if let Some(path) = ui.pane().location.native_path().map(Path::to_path_buf) {
                open_terminal(ui, path);
            }
        }
        "rename" => start_rename(ui),
        "new-folder" => new_folder(ui),
        "new-file" => new_file(ui),
        "cut" | "copy" | "paste" => ui
            .services
            .push_command(crate::services::AppCommand::Action {
                window: Some(ui.id),
                action: format!("clipboard-{id}"),
                args: serde_json::Value::Null,
                reply: None,
            }),
        "trash" => trash_selection(ui),
        "delete" => delete_selection(ui),
        "properties" => {
            if let Some(path) = ui.pane().cursor.clone() {
                open_properties(ui, path);
            }
        }
        "compress" => compress_dialog(ui),
        "extract-here" => extract_here(ui),
        "extract-to" => extract_to_dialog(ui),
        "select-all" => ui.pane_mut().select_all(),
        "invert-selection" => ui.pane_mut().invert_selection(),
        "clear-selection" => ui.pane_mut().clear_selection(),
        "hidden" => toggle_hidden(ui),
        "grid" => set_view(ui, ViewMode::Grid),
        "list" => set_view(ui, ViewMode::List),
        "miller" => set_view(ui, ViewMode::Miller),
        "zoom-in" => zoom(ui, 16.0),
        "zoom-out" => zoom(ui, -16.0),
        "zoom-reset" => zoom_reset(ui),
        "interface-larger" => step_interface_scale(ui, 1),
        "interface-smaller" => step_interface_scale(ui, -1),
        "interface-reset" => step_interface_scale(ui, 0),
        "sidebar" => toggle_sidebar(ui),
        "preview" => toggle_preview(ui),
        "undo" => {
            if let Some(id) = ui
                .services
                .submit_history(ui.id, crate::services::HistoryDirection::Undo)
            {
                track_job(ui, id, "Undo");
            }
        }
        "redo" => {
            if let Some(id) = ui
                .services
                .submit_history(ui.id, crate::services::HistoryDirection::Redo)
            {
                track_job(ui, id, "Redo");
            }
        }
        "settings" => show_settings(ui, None),
        "shortcuts" => show_settings(ui, Some(7)),
        "palette" => crate::palette::open(ui),
        "quit" => ui.services.push_command(crate::services::AppCommand::Quit),
        _ => {}
    }
}

pub fn cancel_chooser(ui: &mut Ui) {
    if matches!(ui.dialog, Some(Dialog::ReplaceSave(_))) {
        ui.dialog = None;
    }
    if let Some(chooser) = ui.chooser.take() {
        let _ = chooser.reply.send(crate::services::PortalResponse {
            cancelled: true,
            uris: Vec::new(),
            choices: Vec::new(),
            current_filter: None,
        });
        ui.chooser_mode = false;
    }
}

pub fn accept_chooser(ui: &mut Ui) {
    finish_chooser(ui, None)
}

pub fn accept_chooser_tx(ui: &mut Ui, tx: &mut Tx) {
    accept_chooser(ui);
    focus_chooser_name(ui, tx);
}

pub fn focus_chooser_name(ui: &mut Ui, tx: &mut Tx) {
    if ui.dialog.is_none()
        && let Some(chooser) = ui.chooser.as_mut()
        && chooser.request.save
        && chooser.name.focused
    {
        tx.focus(crate::view::CHOOSER_NAME_KEY, true);
    }
}

pub fn cancel_replace_save(ui: &mut Ui, tx: &mut Tx) {
    ui.dialog = None;
    if let Some(chooser) = ui.chooser.as_mut() {
        chooser.cancel_replace();
    }
    focus_chooser_name(ui, tx);
}

pub fn finish_chooser(ui: &mut Ui, confirmed: Option<&[PathBuf]>) {
    let Some(chooser) = ui.chooser.take() else {
        return;
    };
    let current = ui.pane().location.clone();
    if current.is_archive() || current.is_trash() || current.is_remote() {
        ui.chooser = Some(chooser);
        toast(ui, "Choose a local folder", None);
        return;
    }
    if chooser.request.save {
        let selected: Vec<&PathBuf> = ui.pane().selection.iter().filter(|p| p.is_dir()).collect();
        let dir = match selected.as_slice() {
            [only] if !chooser.request.files.is_empty() => Some(only.to_path_buf()),
            _ => current.native_path().map(Path::to_path_buf),
        };
        let Some(dir) = dir else {
            ui.chooser = Some(chooser);
            toast(ui, "Choose a local folder", None);
            return;
        };
        let mut chooser = chooser;
        match chooser.save_step(&dir, confirmed) {
            crate::state::SaveStep::Stay => {
                ui.chooser = Some(chooser);
                return;
            }
            crate::state::SaveStep::Refuse(name, error) => {
                ui.chooser = Some(chooser);
                toast(
                    ui,
                    &format!("Can’t save “{name}” here"),
                    Some(error.message().into()),
                );
                return;
            }
            crate::state::SaveStep::Confirm(paths) => {
                ui.chooser = Some(chooser);
                ui.dialog = Some(Dialog::ReplaceSave(paths));
                return;
            }
            crate::state::SaveStep::Accept(paths) => {
                let uris = paths
                    .iter()
                    .map(|p| tally_core::location::file_uri(p))
                    .collect();
                send_chooser(ui, chooser, uris);
                return;
            }
        }
    }
    let uris: Vec<String> = if chooser.request.directory {
        let mut folders: Vec<_> = ui
            .pane()
            .selection
            .iter()
            .filter(|p| p.is_dir())
            .map(|p| tally_core::location::file_uri(p))
            .collect();
        if !chooser.request.multiple {
            folders.truncate(1);
        }
        if folders.is_empty() && current.is_native() {
            folders.push(current.uri());
        }
        folders
    } else if chooser.request.multiple {
        ui.pane()
            .selection
            .iter()
            .filter(|p| !p.is_dir())
            .map(|p| tally_core::location::file_uri(p))
            .collect()
    } else {
        let path = ui
            .pane()
            .selection
            .iter()
            .find(|p| !p.is_dir())
            .cloned()
            .or_else(|| ui.pane().cursor.clone());
        path.iter()
            .filter(|p| !p.is_dir())
            .map(|p| tally_core::location::file_uri(p))
            .collect()
    };
    if uris.iter().any(|uri| {
        tally_core::location::uri_to_path(uri).is_none_or(|path| {
            !path.exists()
                || (!chooser.request.directory
                    && ui
                        .pane()
                        .entry(&path)
                        .is_none_or(|e| !chooser.filter.allows(e)))
        })
    }) {
        ui.chooser = Some(chooser);
        toast(ui, "Choose an available file", None);
        return;
    }
    if uris.is_empty() {
        ui.chooser = Some(chooser);
        toast(ui, "Choose a file", None);
        return;
    }
    send_chooser(ui, chooser, uris);
}

fn send_chooser(ui: &mut Ui, chooser: crate::state::ChooserState, uris: Vec<String>) {
    let _ = chooser.reply.send(crate::services::PortalResponse {
        cancelled: false,
        uris,
        choices: chooser
            .request
            .choices
            .into_iter()
            .map(|(id, _, _, value)| (id, value))
            .collect(),
        current_filter: chooser.request.current_filter,
    });
    ui.chooser_mode = false;
}

pub fn save_layout(ui: &Ui) {
    let sidebar = ui.sidebar_width;
    let preview = ui.preview_width;
    let size = ui.window_size;
    ui.services.update_config_silent(move |c| {
        c.appearance.sidebar_width = sidebar;
        c.appearance.preview_width = preview;
        if size[0] >= 560.0 && size[1] >= 380.0 {
            c.appearance.window_width = size[0];
            c.appearance.window_height = size[1];
        }
    });
    ui.services.save_config();
}

pub fn new_window(ui: &mut Ui, location: Location) {
    if ui.chooser.is_some() {
        return;
    }
    if ui.services.config().general.single_window {
        ui.add_tab(location);
    } else {
        crate::windows::open_new_window(ui, location);
    }
}

pub fn open_in_other_pane(ui: &mut Ui, location: Location) {
    if ui.chooser.is_some() {
        return;
    }
    if ui.tab().panes.len() == 1 {
        ui.toggle_split();
    } else {
        ui.switch_pane();
    }
    ui.navigate(location);
}

pub fn open_in_new_tab(ui: &mut Ui, location: Location, background: bool) {
    let activate = !background && ui.services.config().general.switch_to_new_tab;
    ui.add_tabs([location], activate);
}

pub fn spring_hover(s: &mut Ui, target: SpringTarget, over: bool, tx: &mut Tx) {
    if over
        && let SpringTarget::Section(key) = &target
        && !s.collapsed_sections.contains(key)
    {
        return;
    }
    let current = s.spring.as_ref().map(|(t, _)| t);
    if over {
        if current != Some(&target) {
            s.spring = Some((target, std::time::Instant::now()));
            tx.wake_after(SPRING_DELAY);
        }
    } else if current == Some(&target) {
        s.spring = None;
    }
}

pub fn spring_poll(s: &mut Ui, tx: &mut Tx) -> bool {
    let Some((_, since)) = &s.spring else {
        return false;
    };
    let elapsed = since.elapsed();
    if elapsed < SPRING_DELAY {
        tx.wake_after(SPRING_DELAY - elapsed);
        return false;
    }
    let Some((target, _)) = s.spring.take() else {
        return false;
    };
    match target {
        SpringTarget::Folder(path, site) => {
            if let crate::state::DropSite::Pane(id) = site
                && let Some(index) = s.tab().panes.iter().position(|p| p.id == id)
            {
                s.tab_mut().active = index;
            }
            if s.pane().location.transfer_destination().as_ref() != Some(&path) {
                let location = if path.is_absolute() {
                    Location::local(path)
                } else {
                    Location::from_input(&path.to_string_lossy(), None)
                };
                s.navigate(location);
            }
        }
        SpringTarget::Section(id) => {
            s.collapsed_sections.remove(id);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tally_core::operations::OpReport;
    use tally_core::trash::Restored;

    fn restored(original: &str, target: &str) -> Restored {
        Restored {
            original: original.into(),
            target: target.into(),
        }
    }

    fn folder_ui(folder: &Path) -> Ui {
        let note = folder.join("note.txt");
        let mut ui = Ui::new(Some(Location::local(folder.to_path_buf())), None);
        let pane = ui.pane_mut();
        pane.entries = vec![tally_core::Entry::from_path(&note, false)];
        pane.cursor = Some(note);
        ui
    }

    fn click_background_menu(folder: &Path, label: &str) -> Ui {
        let mut ui = folder_ui(folder);
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        ui.context_menu = Some(ContextMenuState {
            point: rune::PointerPress { x: 600.0, y: 300.0 },
            target: None,
            drive: None,
            place: None,
            tab: None,
        });
        let mut rt = rune::Runtime::new(
            ui,
            crate::view::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let item = rt
            .elements()
            .into_iter()
            .find(|e| e.label.as_deref() == Some(label) || e.text.as_deref() == Some(label))
            .unwrap_or_else(|| panic!("{label} is in the menu"));
        let _ = rt.try_click(&item.path);
        rt.frame(0.1);
        rt.state
    }

    fn toolbar_new_folder_enabled(folder: &Path) -> bool {
        let mut ui = folder_ui(folder);
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        let mut rt = rune::Runtime::new(
            ui,
            crate::view::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.elements()
            .into_iter()
            .find(|e| e.label.as_deref() == Some("New folder"))
            .expect("toolbar has a New folder button")
            .focusable
    }

    #[test]
    fn a_locked_folder_disables_every_way_to_write_into_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let open = tmp.path().join("Open");
        let locked = tmp.path().join("Locked");
        let loose = tmp.path().join("loose.txt");
        for folder in [&open, &locked] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("note.txt"), "x").unwrap();
        }
        std::fs::write(&loose, "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&loose).unwrap()) == 0 {
            return;
        }

        for (folder, writable) in [(&open, true), (&locked, false)] {
            let mut ui = folder_ui(folder);
            for id in WRITE_COMMANDS {
                assert_eq!(command_allowed(&ui, id), writable, "{id} in {folder:?}");
            }
            for start in [new_folder, new_file, start_rename] {
                ui.inline_edit = None;
                start(&mut ui);
                assert_eq!(ui.inline_edit.is_some(), writable, "{folder:?}");
            }
            ui.inline_edit = None;
            drop_into(
                &mut ui,
                folder.clone(),
                std::slice::from_ref(&loose),
                Mods::default(),
            );
            assert_eq!(ui.jobs.is_empty(), !writable, "drop into {folder:?}");

            for label in ["New Folder", "New File"] {
                let ui = click_background_menu(folder, label);
                assert_eq!(ui.inline_edit.is_some(), writable, "{label} in {folder:?}");
            }
            assert_eq!(toolbar_new_folder_enabled(folder), writable, "{folder:?}");
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_job_stopped_by_a_closed_window_lists_what_finished() {
        let report = OpReport {
            operation: "Move".into(),
            items: 1,
            skipped: 1,
            cancelled: true,
            completed: vec![("/a/x".into(), "/b/x".into())],
            moved: vec![("/a/x".into(), "/b/x".into())],
            ..OpReport::default()
        };
        assert_eq!(
            closed_window_notice(&report),
            (
                "Move stopped when its window closed".into(),
                "Cancelled · 1 done · 1 skipped\n/b/x".into()
            )
        );
    }

    #[test]
    fn renamed_restores_name_their_real_destination() {
        let mut report = OpReport {
            restored: vec![restored("/d/a.txt", "/d/a.txt")],
            ..OpReport::default()
        };
        assert_eq!(restore_notice(&report), None);

        report.restored.push(restored("/d/b.txt", "/d/b (2).txt"));
        assert_eq!(
            restore_notice(&report),
            Some(("Restored as “b (2).txt”".into(), "/d/b (2).txt".into()))
        );

        for name in ["c", "e", "f"] {
            report.restored.push(restored(
                &format!("/d/{name}.txt"),
                &format!("/d/{name} (2).txt"),
            ));
        }
        let (title, detail) = restore_notice(&report).unwrap();
        assert_eq!(title, "Restored 4 items under new names");
        assert_eq!(
            detail,
            "/d/b (2).txt\n/d/c (2).txt\n/d/e (2).txt\nand 1 more"
        );
    }
}
