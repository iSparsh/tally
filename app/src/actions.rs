use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use rune::{Mods, PointerPress, TextEdit, Tx};
use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::config::{ActivationMode, Config, TypingMode, ViewMode, Views};
use tally_core::entry::{GroupKey, LinkState, SortKey};
use tally_core::location::{ArchiveLocation, Location};
use tally_core::operations::{self, ConflictChoice};
use tally_core::search::SearchOptions;
use tally_core::task::Retry;

use crate::menus::ContextMenuState;
use crate::services::{DEVICE, Operation, Record, SearchRequest, WRITABLE};

pub const SPRING_DELAY: std::time::Duration = std::time::Duration::from_millis(700);
pub const DROPS: rune::DragOperations =
    rune::DragOperations::COPY.union(rune::DragOperations::MOVE);
const TOAST_SECONDS: f64 = 5.0;
const ERROR_TOAST_SECONDS: f64 = 10.0;
const TOAST_LIMIT: usize = 4;
const FOLDER_TREE_DEPTH: usize = 3;
const FOLDER_TREE_LIMIT: usize = 900;
const NOTICE_PATHS_SHOWN: usize = 3;
const PIN_LABEL: &str = "Pin to Sidebar";
const UNPIN_LABEL: &str = "Unpin from Sidebar";
const ARCHIVE_FIXED: &[&str] = &["cut", "move-to", "rename", "trash", "delete"];
pub const NOT_OFFERED: &str = "Choose a folder on this computer";
const STRAY_BYTE: u32 = 0x10_FE00;
const TRASH_FIXED: &[&str] = &[
    "move-to",
    "rename",
    "compress",
    "open-with",
    "scripts",
    "extract-here",
    "extract-to",
];
const WRITE_COMMANDS: &[&str] = &[
    "paste",
    "new-folder",
    "new-file",
    "rename",
    "move-to",
    "cut",
    "trash",
    "delete",
];
const REMOVES_FROM_PARENT: &[&str] = &["rename", "move-to", "cut", "trash", "delete"];
use crate::state::{
    AccessEdit, AccessField, Dialog, FocusArea, Glance, InlineEdit, InlineKind, InlineSpot,
    PathSet, PendingArchive, RenameProblem, Renamed, SavePlan, SpringTarget, Ui, plan_save,
};

pub fn selected_paths(ui: &Ui) -> Vec<PathBuf> {
    ui.pane().selection.iter().collect()
}

pub fn sort_by(ui: &mut Ui, key: SortKey) {
    let pane = ui.pane_mut();
    let descending = pane
        .sorting()
        .is_some_and(|sort| sort.key == key && !sort.descending);
    let searching = pane.search.is_some();
    if let Some(search) = &mut pane.search {
        search.sort = Some((key, descending));
    } else {
        pane.sort.key = key;
        pane.sort.descending = descending;
    }
    pane.rebuild_rows();
    ensure_sizes(ui);
    if !searching {
        persist_view(ui);
    }
    ui.update_window_info();
}

pub fn ensure_sizes(ui: &mut Ui) {
    let config = ui.services.config();
    if !config.views.calculate_folder_sizes {
        return;
    }
    if !ui.pane().sorts_by_size() {
        return;
    }
    let (services, window, pane) = (ui.services.clone(), ui.id, ui.pane().id);
    let entries = ui.pane().entries.clone();
    let limit = config.views.folder_size_limit;
    ui.services.background(move || {
        let unknown = |e: &&tally_core::Entry| e.is_dir_like() && e.folder_size().is_none();
        for entry in entries.iter().filter(unknown) {
            services.request_folder_size(window, pane, entry.path(), limit);
        }
    });
}

fn attempt(
    ui: &mut Ui,
    title: &'static str,
    path: &Path,
    operation: &'static str,
    work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) {
    let path = path.to_path_buf();
    ui.services.offload(ui.id, work, move |ui, _, done| {
        if let Err(e) = done {
            let cause = crate::diagnostics::root_cause(&e);
            error_for_path(ui, title, &path, cause, Some(operation));
        }
    });
}

fn with_details(ui: &mut Ui, chosen: Vec<usize>, then: impl FnOnce(&mut Ui) + Send + 'static) {
    let entries = ui.pane().entries.clone();
    let known = |i: &usize| entries.get(*i).is_none_or(tally_core::Entry::has_details);
    if chosen.iter().all(known) {
        return then(ui);
    }
    ui.services.offload(
        ui.id,
        move || chosen.iter().for_each(|i| entries[*i].read_details()),
        move |ui, _, ()| then(ui),
    );
}

fn with_selected_details(ui: &mut Ui, then: impl FnOnce(&mut Ui) + Send + 'static) {
    let pane = ui.pane();
    let chosen = pane
        .selected_entries()
        .iter()
        .filter_map(|entry| pane.entries.position(&entry.path()))
        .collect();
    with_details(ui, chosen, then);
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
        ui.pane_mut().miller_reveal = true;
    }
    persist_view(ui);
    ui.update_window_info();
}

pub fn follow_view_settings(ui: &mut Ui, before: &Views, config: &Config) {
    let views = &config.views;
    let hidden = before.show_hidden != views.show_hidden;
    let grouped = before.group_by != views.group_by;
    let ordered = before.directories_first != views.directories_first
        || before.hidden_last != views.hidden_last;
    let listed = hidden || before.show_backups != views.show_backups;
    if ui.chooser.is_some() || !(listed || grouped || ordered) {
        return;
    }
    let mut stale = Vec::new();
    let services = ui.services.clone();
    let mut state = services.state.lock();
    if hidden {
        for view in state.folder_views.values_mut() {
            view.show_hidden = views.show_hidden;
        }
    }
    for pane in ui.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
        if hidden {
            pane.show_hidden = views.show_hidden;
        }
        if grouped {
            pane.group = views.group_by;
            if let Some(view) = state.folder_views.get_mut(&pane.location.uri()) {
                view.group_by = views.group_by;
            }
        }
        if before.directories_first != views.directories_first {
            pane.sort.directories_first = views.directories_first;
        }
        if before.hidden_last != views.hidden_last {
            pane.sort.hidden_last = views.hidden_last;
        }
        if grouped || ordered {
            pane.rebuild_rows();
        }
        if pane.search.is_none() && (listed || pane.view == ViewMode::Miller) {
            stale.push(pane.id);
        }
    }
    drop(state);
    if hidden || grouped {
        services.save_state();
    }
    for pane in stale {
        ui.start_pane_listing(pane, config);
    }
    ui.update_window_info();
}

pub fn persist_view(ui: &Ui) {
    let config = ui.services.config();
    if ui.browses() && config.views.remember_folder_views {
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
    if !pane.is_shown(&path) {
        return;
    }
    let choosing = mods.cmd || mods.ctrl || mods.shift;
    if mods.cmd || mods.ctrl {
        pane.toggle_select(path.clone());
    } else if mods.shift {
        pane.select_range_to(path.clone());
    } else {
        pane.select_only(path.clone());
    }
    if config.general.activation == ActivationMode::SingleClick
        && !choosing
        && !click_only_selects(ui, &path)
    {
        open_entry(ui, path, mods);
    } else {
        name_from_click(ui, &path);
    }
    ui.update_window_info();
}

fn click_only_selects(ui: &Ui, path: &Path) -> bool {
    ui.chooser
        .as_ref()
        .is_some_and(|c| c.request.save || (c.request.multiple && !c.request.directory))
        && ui.pane().entry(path).is_some_and(|e| !e.is_dir_like())
}

fn name_from_click(ui: &mut Ui, path: &Path) {
    let name = ui.pane().entry(path).filter(|e| !e.is_dir_like());
    let Some(name) = name.map(|e| e.name.clone()) else {
        return;
    };
    if let Some(chooser) = ui.chooser.as_mut()
        && chooser.request.save
        && chooser.request.files.is_empty()
    {
        chooser.name.replace_text(&*name);
        chooser.name_changed();
    }
}

pub fn double_click_entry(ui: &mut Ui, path: PathBuf, mods: Mods) {
    if ui.services.config().general.activation != ActivationMode::SingleClick
        || click_only_selects(ui, &path)
    {
        open_entry(ui, path, mods);
    }
}

pub fn folder_location(parent: &Location, entry: &tally_core::entry::Entry) -> Option<Location> {
    if !entry.is_dir_like() {
        return None;
    }
    match parent {
        Location::Trash | Location::Network => None,
        Location::Archive(_) => parent.child(&entry.name),
        Location::Remote { .. } => Location::from_desktop_uri(entry.path().to_str()?),
        Location::Local(_) | Location::Recent => Some(Location::local(entry.path())),
    }
}

pub fn open_entry(ui: &mut Ui, path: PathBuf, _mods: Mods) {
    let pane_id = ui.pane().id;
    let Some(index) = ui.pane().entries.position(&path) else {
        return;
    };
    with_details(ui, vec![index], move |ui| {
        if ui.pane().id == pane_id {
            open_known(ui, &path);
        }
    });
}

fn open_known(ui: &mut Ui, path: &Path) {
    let pane = ui.pane();
    let Some(entry) = pane.entry(path).cloned() else {
        return;
    };
    let unchecked = entry.is_symlink() && entry.link_state == LinkState::Unchecked;
    if !unchecked || !matches!(pane.location, Location::Local(_) | Location::Recent) {
        return open_resolved(ui, entry);
    }
    let (pane_id, path) = (pane.id, entry.path());
    ui.services.offload(
        ui.id,
        move || tally_core::Entry::from_path(path, true),
        move |ui, _, entry| {
            if ui.pane().id == pane_id {
                open_resolved(ui, entry);
            }
        },
    );
}

fn open_resolved(ui: &mut Ui, entry: tally_core::Entry) {
    let config = ui.services.config();
    let location = ui.pane().location.clone();
    if let Some(problem) = entry.link_problem() {
        error_for_path(
            ui,
            "Could not open link",
            &entry.path(),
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
                &entry.path(),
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
            c.name.replace_text(&*entry.name);
            c.name_changed();
            accept_chooser(ui);
            return;
        }
        let path = entry.path();
        let several = ui
            .chooser
            .as_ref()
            .is_some_and(|c| c.request.multiple && !c.request.directory)
            && ui.pane().selection.contains(&path);
        if !several {
            ui.pane_mut().select_only(path);
        }
        accept_chooser(ui);
        return;
    }
    if location.is_trash() {
        ui.dialog = Some(Dialog::RestoreItem(Box::new(entry)));
        return;
    }
    if let Location::Archive(a) = &location {
        let password = ui.pane().archive_password.clone();
        ui.services
            .request_member(ui.id, a.clone(), entry.name.to_string(), password);
        return;
    }
    if !location.is_remote()
        && config.general.browse_archives
        && archive::format_for(&entry.path()).is_some()
    {
        ui.navigate(Location::Archive(ArchiveLocation {
            source: entry.path(),
            inner: Vec::new(),
        }));
        return;
    }
    if location.is_remote() {
        let uri = entry.path().to_string_lossy().into_owned();
        let target = uri.clone();
        ui.services.offload(
            ui.id,
            move || tally_core::xdg::open_uri(&target),
            move |ui, _, opened| {
                if let Err(e) = opened {
                    error_for_remote(ui, "Could not open", &uri, e.to_string(), "Open");
                }
            },
        );
        return;
    }
    let path = entry
        .real_path()
        .map_or_else(|| entry.path(), Path::to_path_buf);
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
    let remember = config.general.remember_recent;
    let browse = config.general.browse_archives;
    let services = ui.services.clone();
    let path = path.to_path_buf();
    let target = path.clone();
    let pane = ui.pane().id;
    let location = ui.pane().location.clone();
    ui.services.offload(
        ui.id,
        move || {
            if browse && archive::recognise(&target).is_some() {
                return Ok(true);
            }
            tally_core::xdg::open_default(&target).map_err(|e| ("Could not open", "Open", e))?;
            services.track_open(&target);
            if remember && archive::opened_from(&target).is_none() {
                tally_core::recent::add(&target)
                    .map_err(|e| ("Could not update recent files", "Recent", e))?;
            }
            Ok(false)
        },
        move |ui, _, opened: Result<bool, (&str, &str, anyhow::Error)>| match opened {
            Ok(true) if ui.pane().id == pane && ui.pane().location == location => {
                ui.navigate(Location::Archive(ArchiveLocation {
                    source: path,
                    inner: Vec::new(),
                }));
            }
            Ok(_) => {}
            Err((title, operation, e)) => {
                error_for_path(ui, title, &path, e.to_string(), Some(operation));
            }
        },
    );
}

pub fn go_to_entry(ui: &mut Ui, path: &Path) {
    let Some(parent) = path.parent() else { return };
    ui.navigate(Location::local(parent.to_path_buf()));
    ui.pane_mut().pending_selection.clear();
    ui.pending_select = Some(path.to_path_buf());
}

pub fn visit(ui: &mut Ui, location: Location, then: impl FnOnce(&mut Ui) + Send + 'static) {
    let browse = ui.services.config().general.browse_archives;
    ui.services.offload(
        ui.id,
        move || crate::services::resolve(location, browse),
        move |ui, _, (location, select)| {
            ui.navigate(location);
            if let Some(select) = select {
                ui.pane_mut().pending_selection = vec![select];
            }
            then(ui);
        },
    );
}

pub fn context_for(ui: &mut Ui, pane_id: u64, target: Option<PathBuf>, point: PointerPress) {
    ui.focus_pane_id(pane_id);
    ui.focus = FocusArea::View;
    let Some(pane) = ui.find_pane_mut(pane_id) else {
        return;
    };
    if target.as_ref().is_some_and(|path| !pane.is_shown(path)) {
        return;
    }
    if let Some(path) = &target {
        if pane.selection.contains(path) {
            pane.cursor = Some(path.clone());
            pane.anchor = Some(path.clone());
        } else {
            pane.select_only(path.clone());
        }
    } else {
        pane.clear_selection();
        read_templates(ui);
    }
    ui.context_menu = Some(ContextMenuState {
        point,
        target,
        drive: None,
        place: None,
        tab: None,
        tailnet: None,
    });
}

pub fn name_problem(ui: &Ui, inline: &InlineEdit) -> Option<String> {
    let name = inline.edit.text.trim();
    if let InlineKind::Rename(target) = &inline.kind
        && target
            .file_name()
            .is_some_and(|old| old.to_string_lossy() == name)
    {
        return None;
    }
    if name.is_empty() {
        return None;
    }
    if let Err(problem) = tally_core::operations::valid_name(name) {
        return Some(problem.to_string());
    }
    let pane = ui.find_pane(inline.pane)?;
    let wanted = match &inline.kind {
        InlineKind::Rename(path) => path.with_file_name(name),
        InlineKind::NewFolder | InlineKind::NewFile => pane.location.native_path()?.join(name),
    };
    let taken = pane.entries.position(&wanted).is_some();
    taken.then(|| format!("“{name}” already exists here"))
}

pub fn submit_inline_edit(ui: &mut Ui) {
    let problem = ui
        .inline_edit
        .as_ref()
        .and_then(|inline| name_problem(ui, inline));
    match problem {
        Some(problem) => toast(ui, &problem, None),
        None => commit_inline_edit(ui),
    }
}

pub fn commit_inline_edit(ui: &mut Ui) {
    let Some(inline) = ui.inline_edit.take() else {
        return;
    };
    if let Some(problem) = name_problem(ui, &inline) {
        return toast(ui, &problem, None);
    }
    let name = inline.edit.text.trim().to_string();
    let Some(pane) = ui.find_pane(inline.pane) else {
        return;
    };
    let parent = pane.location.native_path().map(Path::to_path_buf);
    if name.is_empty() {
        return;
    }
    let (operation, label) = match (inline.kind, parent) {
        (InlineKind::Rename(path), _) => {
            if path
                .file_name()
                .is_some_and(|old| old.to_string_lossy() == name)
            {
                return;
            }
            let to = path.with_file_name(&name);
            ui.pane_mut().renamed.push(Renamed::new(path.clone(), to));
            (Operation::Rename { path, name }, "Rename")
        }
        (_, None) => return,
        (InlineKind::NewFolder, Some(parent)) => {
            ui.pending_select = Some(parent.join(&name));
            (Operation::CreateDir { parent, name }, "New Folder")
        }
        (InlineKind::NewFile, Some(parent)) => {
            ui.pending_select = Some(parent.join(&name));
            let contents = Default::default();
            (
                Operation::CreateFile {
                    parent,
                    name,
                    contents,
                    mode: tally_core::operations::new_file_mode(),
                },
                "New File",
            )
        }
    };
    let folder = match &operation {
        Operation::Rename { path, .. } => path.parent(),
        Operation::CreateDir { parent, .. } | Operation::CreateFile { parent, .. } => {
            Some(parent.as_path())
        }
        _ => None,
    }
    .map(Path::to_path_buf);
    let id = ui.services.submit_operation(ui.id, operation);
    if let Some(folder) = folder {
        crate::arrivals::expect(ui, id, &[&folder]);
    }
    track_job(ui, id, label);
}

pub fn cancel_inline_edit(ui: &mut Ui) {
    ui.inline_edit = None;
}

fn check_destination(folder: &Path) -> Result<(), &'static str> {
    let writable = match WRITABLE.get(folder) {
        Some(writable) => writable,
        None if folder.is_absolute() && !operations::is_remote(folder) => WRITABLE.learn(folder),
        None => return Err("Checking folder permissions. Try again in a moment."),
    };
    writable
        .then_some(())
        .ok_or("You can’t add files to this folder")
}

pub fn can_write_into(folder: &Path) -> bool {
    check_destination(folder).is_ok()
}

pub fn refused_in_archive(ui: &mut Ui) -> bool {
    let refused = ui.pane().location.is_archive();
    if refused {
        toast(ui, "Files in an archive can’t be changed", None);
    }
    refused
}

fn refused_in_trash(ui: &mut Ui) -> bool {
    let refused = ui.pane().location.is_trash();
    if refused {
        toast(ui, "Restore files from Trash first", None);
    }
    refused
}

pub fn command_allowed(ui: &Ui, id: &str) -> bool {
    if ui.chooser.is_some() && browser_command(id) {
        return false;
    }
    if TRASH_FIXED.contains(&id) && ui.pane().location.is_trash() {
        return false;
    }
    if ARCHIVE_FIXED.contains(&id) && ui.pane().location.is_archive() {
        return false;
    }
    let pane = ui.pane();
    if id == "send-to" {
        return ui.chooser.is_none()
            && pane.location.native_path().is_some()
            && !pane.selection.is_empty();
    }
    if id == "compress" {
        return pane.location.native_path().is_some();
    }
    if !WRITE_COMMANDS.contains(&id) {
        return true;
    }
    let takes_from_parent = REMOVES_FROM_PARENT.contains(&id);
    let folder = if takes_from_parent {
        pane.cursor_entry()
            .and_then(|entry| entry.path().parent().map(Path::to_path_buf))
    } else if id == "paste" {
        pane.location.transfer_destination()
    } else {
        pane.location.native_path().map(Path::to_path_buf)
    };
    folder.map_or(takes_from_parent, |folder| can_write_into(&folder))
}

pub fn start_rename(ui: &mut Ui) {
    if refused_in_archive(ui) || refused_in_trash(ui) || !command_allowed(ui, "rename") {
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
            problem: None,
        });
        return;
    }
    rename_at(ui, &entry, InlineSpot::List);
}

pub fn rename_at(ui: &mut Ui, entry: &tally_core::Entry, spot: InlineSpot) {
    let name = entry.name.clone();
    let mut edit = crate::state::stem_selected(name.into(), entry.is_dir_like());
    edit.focused = true;
    let pane = ui.pane().id;
    ui.inline_edit = Some(InlineEdit {
        pane,
        kind: InlineKind::Rename(entry.path()),
        spot,
        edit,
    });
}

pub fn close_access(ui: &mut Ui) {
    ui.access_edit = None;
}

pub fn commit_permissions(ui: &mut Ui) {
    let Some(edit) = ui.access_edit.take() else {
        return;
    };
    let AccessEdit {
        field: AccessField::Permissions,
        target,
        seen,
        mode,
    } = edit
    else {
        return;
    };
    if seen != mode {
        submit_access(ui, Operation::Chmod { target, seen, mode });
    }
}

pub fn choose_owner(ui: &mut Ui, id: u32) {
    let Some(edit) = ui.access_edit.take() else {
        return;
    };
    let (owner, group) = match edit.field {
        AccessField::Permissions => return,
        AccessField::Owner => (Some(id), None),
        AccessField::Group => (None, Some(id)),
    };
    submit_access(
        ui,
        Operation::Chown {
            target: edit.target,
            owner,
            group,
        },
    );
}

fn submit_access(ui: &mut Ui, operation: Operation) {
    let label = kind_label(operation.kind());
    let id = ui.services.submit_operation(ui.id, operation);
    track_job(ui, id, label);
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
    ui.inline_edit = Some(InlineEdit {
        pane,
        kind,
        spot: InlineSpot::List,
        edit,
    });
}

pub fn new_folder(ui: &mut Ui) {
    start_new_item(ui, InlineKind::NewFolder, "New folders need a local folder");
}

pub fn new_file(ui: &mut Ui) {
    start_new_item(ui, InlineKind::NewFile, "New files need a local folder");
}

pub fn read_templates(ui: &mut Ui) {
    ui.services.offload(
        ui.id,
        || tally_core::xdg::UserDirs::load().templates(),
        |ui, _, found| ui.templates = found,
    );
}

pub fn new_from_template(ui: &mut Ui, template: PathBuf) {
    let Some(parent) = ui.pane().location.native_path().map(Path::to_path_buf) else {
        return;
    };
    if !command_allowed(ui, "new-file") {
        return;
    }
    let source = template.clone();
    ui.services.offload(
        ui.id,
        move || {
            use std::os::unix::fs::MetadataExt;
            let contents = std::fs::read(&source)?;
            let mode = source.metadata()?.mode();
            let name = source.file_name().unwrap_or_default();
            let wanted = tally_core::operations::unique_path(&parent.join(name));
            Ok((parent, wanted, contents, mode))
        },
        move |ui, _, read: std::io::Result<(PathBuf, PathBuf, Vec<u8>, u32)>| match read {
            Ok((parent, wanted, contents, mode)) => {
                let name = wanted.file_name().unwrap_or_default();
                let id = ui.services.submit_operation(
                    ui.id,
                    Operation::CreateFile {
                        name: name.to_string_lossy().into_owned(),
                        parent: parent.clone(),
                        contents: contents.into(),
                        mode,
                    },
                );
                crate::arrivals::expect_to_name(ui, id, &parent);
                track_job(ui, id, "New File");
            }
            Err(e) => error_for_path(
                ui,
                "Could not read the template",
                &template,
                e.to_string(),
                Some("New File"),
            ),
        },
    );
}

pub fn trash_selection(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() || refused_in_archive(ui) {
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
    if ui.chooser.is_some() || ui.pane().selection.is_empty() || refused_in_archive(ui) {
        return;
    }
    with_selected_details(ui, ask_to_delete);
}

fn ask_to_delete(ui: &mut Ui) {
    let pane = ui.pane();
    let targets: Vec<_> = pane
        .selected_entries()
        .into_iter()
        .map(tally_core::operations::DeleteTarget::selected)
        .collect();
    if !targets.is_empty() {
        let in_trash = pane.location.is_trash();
        if ui.services.config().general.confirm_permanent_deletion {
            ui.dialog = Some(Dialog::ConfirmDelete {
                targets,
                in_trash,
                no_trash: false,
            });
        } else {
            delete_for_good(ui, targets, in_trash);
        }
    }
}

pub fn offer_delete(ui: &mut Ui, report: &tally_core::operations::OpReport) -> bool {
    if report.cancelled || report.no_trash.is_empty() {
        return false;
    }
    ui.untrashable.push_back(report.no_trash.clone());
    report
        .failed
        .iter()
        .all(|(path, _)| report.no_trash.iter().any(|item| item.path == *path))
}

pub fn copy_selection_tx(ui: &mut Ui, cut: bool, tx: &mut Tx) {
    crate::clipboard::copy(ui, cut, tx);
}

pub fn paste_paths(ui: &mut Ui, paths: Vec<PathBuf>, dest: PathBuf, cut: bool) -> u64 {
    let op = if cut {
        Operation::Move { paths, dest }
    } else {
        Operation::Copy { paths, dest }
    };
    let label = if cut { "Move" } else { "Copy" };
    let into = op.destination().map(Path::to_path_buf);
    let id = ui.services.submit_operation(ui.id, op);
    if let Some(into) = into {
        crate::arrivals::expect(ui, id, &[&into]);
    }
    track_job(ui, id, label);
    id
}

pub fn start_move(ui: &mut Ui) {
    if refused_in_archive(ui) || refused_in_trash(ui) || !command_allowed(ui, "move-to") {
        return;
    }
    let paths = selected_paths(ui);
    if !paths.is_empty() {
        ui.moving = Some(PathSet::new(paths));
    }
}

pub fn move_destination(ui: &Ui) -> Result<PathBuf, &'static str> {
    let Some(dest) = ui.pane().location.transfer_destination() else {
        return Err("Files can’t be moved here");
    };
    let moving = ui.moving.as_ref();
    if moving.is_some_and(|moving| moving.holds(&dest)) {
        return Err("A folder can’t be moved into itself");
    }
    if moving.is_none_or(|moving| moving.all_in(&dest)) {
        return Err("Open the folder to move to");
    }
    check_destination(&dest)?;
    Ok(dest)
}

pub fn finish_move(ui: &mut Ui) {
    let Ok(dest) = move_destination(ui) else {
        return;
    };
    let Some(moving) = ui.moving.take() else {
        return;
    };
    let files = droppable(&dest, moving.files());
    transfer(ui, rune::DragOperation::Move, dest, files);
}

pub fn copy_into(ui: &mut Ui, paths: Vec<PathBuf>, dest: PathBuf) {
    paste_paths(ui, paths, dest, false);
}

pub fn refresh(ui: &mut Ui) {
    ui.pane_mut().folder_sizes.clear();
    ui.reload_current();
    ui.services.refresh_places();
}

pub fn refresh_after_job(ui: &mut Ui, moved: &[(PathBuf, PathBuf)]) {
    let pane = ui.pane_mut();
    let Some(search) = &mut pane.search else {
        return refresh(ui);
    };
    search.interrupted = true;
    let kept = pane.keep_for_search(moved);
    pane.folder_sizes.clear();
    run_search(ui);
    if let Some(search) = &mut ui.pane_mut().search {
        search.kept = Some(kept);
    }
    ui.services.refresh_places();
}

pub fn refresh_around(
    ui: &mut Ui,
    report: &tally_core::operations::OpReport,
    started_in: Option<&Location>,
) {
    let touched: Vec<&Path> = report
        .created
        .iter()
        .map(PathBuf::as_path)
        .chain(
            [&report.completed, &report.moved, &report.copied]
                .into_iter()
                .flatten()
                .flat_map(|(from, to)| [from.as_path(), to.as_path()]),
        )
        .chain(
            report
                .trashed
                .iter()
                .map(|item| item.original_path.as_path()),
        )
        .chain(report.failed.iter().map(|(path, _)| path.as_path()))
        .collect();
    let above: std::collections::HashSet<&Path> = touched
        .iter()
        .filter_map(|path| path.parent()?.parent())
        .collect();
    let holding: std::collections::HashSet<&Path> =
        touched.iter().filter_map(|path| path.parent()).collect();
    let networked = |location: &Location| {
        location.is_remote()
            && (started_in.is_some_and(|folder| folder.same_folder(location))
                || location
                    .transfer_destination()
                    .is_some_and(|path| holding.contains(path.as_path())))
    };
    let shown = ui.pane().id;
    let panes: Vec<u64> = ui
        .tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .filter(|pane| pane.id != shown && pane.search.is_none() && !pane.loading)
        .filter(|pane| {
            networked(&pane.location)
                || pane
                    .location
                    .native_path()
                    .is_some_and(|path| above.contains(path))
        })
        .map(|pane| pane.id)
        .collect();
    let config = ui.services.config();
    for pane in panes {
        ui.start_pane_listing(pane, &config);
    }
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
    let pane = ui.pane();
    let index = pane.cursor.as_ref().and_then(|c| pane.entries.position(c));
    with_details(ui, index.into_iter().collect(), show_glance);
}

fn show_glance(ui: &mut Ui) {
    let Some(entry) = ui.pane().cursor_entry().cloned() else {
        return;
    };
    let index = ui.pane().visible_place(&entry.path()).unwrap_or(0);
    crate::bundled::look(ui);
    ui.glance = Some(Glance::new(entry, index, Default::default()));
    crate::glance::request_preview(ui);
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

pub fn miller_click(ui: &mut Ui, pane_id: u64, column_location: Location, path: PathBuf) {
    ui.focus_pane_id(pane_id);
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
    let pane = ui.pane_mut();
    let wanted = pane.miller_wanted();
    let request = if wanted.is_some() && wanted != pane.miller_child_path() {
        pane.miller_set_child(wanted, &config)
            .map(|request| (request, pane.sort, pane.show_hidden))
    } else {
        None
    };
    let entered = pane.miller_enter();
    if let Some(((id, location), sort, show_hidden)) = request {
        ui.list_column(window, id, location, sort, show_hidden, &config);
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
    let line = crate::browser::row_height(config.views.density, config.miller_icon_size());
    let mut changed = false;
    let mut requests = Vec::new();
    for tab in &mut ui.tabs {
        for pane in &mut tab.panes {
            if pane.view != ViewMode::Miller {
                pane.miller_pending = None;
                continue;
            }
            if pane.miller_reveal {
                pane.miller_reveal = false;
                let before: f32 = pane
                    .miller
                    .iter()
                    .take(pane.miller_active)
                    .map(|column| pane.miller_width(column.width))
                    .sum();
                tx.scroll_to_x(format!("miller-{}-scroll", pane.id), before);
                changed = true;
            }
            let lines = pane.page_lines.load(std::sync::atomic::Ordering::Relaxed);
            let above = pane.miller.iter_mut().take(pane.miller_active);
            for (index, column) in above.enumerate() {
                if std::mem::take(&mut column.arrived)
                    && let Some(row) = column.selected_row()
                    && row >= lines
                {
                    let top = (row - lines / 2) as f32 * line;
                    tx.scroll_to_y(format!("miller-{}-{index}-scroll", pane.id), top);
                    changed = true;
                }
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
                requests.push((request, pane.sort, pane.show_hidden));
            }
            changed = true;
        }
    }
    for ((id, location), sort, show_hidden) in requests {
        ui.list_column(window, id, location, sort, show_hidden, &config);
    }
    changed
}

pub fn extract_all_here(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        extract_opened(ui, a, None);
    }
}

fn extract_opened(ui: &mut Ui, a: ArchiveLocation, members: Option<Vec<String>>) {
    let dest = archive::folder_beside(&a.source);
    let stem = archive::folder_name(&a.source);
    let password = ui.pane().archive_password.clone();
    let wanted = Unpacking {
        archive: a.source,
        members,
        dest: dest.join(stem),
        password,
    };
    extract_beside(ui, vec![wanted]);
}

pub fn extract_here(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        let members = chosen_members(ui, &a);
        extract_opened(ui, a, members);
        return;
    }
    let wanted = selected_paths(ui)
        .into_iter()
        .filter(|path| archive::format_for(path).is_some())
        .map(|path| Unpacking {
            dest: path.with_file_name(archive::folder_name(&path)),
            archive: path,
            members: None,
            password: None,
        })
        .collect();
    extract_beside(ui, wanted);
}

fn chosen_members(ui: &Ui, archive: &ArchiveLocation) -> Option<Vec<String>> {
    let members: Vec<String> = ui
        .pane()
        .selection
        .iter()
        .filter_map(|path| {
            let inside = path.strip_prefix(&archive.source).ok()?;
            Some(inside.to_string_lossy().into_owned())
        })
        .collect();
    (!members.is_empty()).then_some(members)
}

struct Unpacking {
    archive: PathBuf,
    members: Option<Vec<String>>,
    dest: PathBuf,
    password: Option<String>,
}

fn extract_beside(ui: &mut Ui, mut wanted: Vec<Unpacking>) {
    let services = ui.services.clone();
    ui.services.offload(
        ui.id,
        move || {
            for unpacking in &mut wanted {
                unpacking.dest = services.claim_folder(&unpacking.dest);
            }
            wanted
        },
        |ui, _, found| {
            for unpacking in found {
                let Unpacking {
                    archive,
                    members,
                    dest,
                    password,
                } = unpacking;
                let id = ui.services.submit_operation(
                    ui.id,
                    Operation::Extract {
                        archive,
                        members,
                        named: Vec::new(),
                        dest: dest.clone(),
                        password,
                    },
                );
                let beside = dest.parent().unwrap_or(&dest);
                crate::arrivals::expect(ui, id, &[&dest, beside]);
                ui.services.release_folder(&dest);
                track_job(ui, id, "Extract");
            }
        },
    );
}

struct Unpack {
    archive: PathBuf,
    named: Vec<(String, String)>,
}

pub fn maybe_archived(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .any(|folder| archive::format_for(folder).is_some())
}

fn sort_archived(paths: Vec<PathBuf>, dest: &Path) -> (Vec<Unpack>, Vec<PathBuf>) {
    let mut unpacks: Vec<Unpack> = Vec::new();
    let mut plain = Vec::new();
    let mut taken = std::collections::HashSet::new();
    for path in paths {
        let archive = path
            .ancestors()
            .skip(1)
            .find(|folder| archive::format_for(folder).is_some() && folder.is_file());
        let (Some(archive), Some(name)) = (archive, path.file_name()) else {
            plain.push(path);
            continue;
        };
        let member = path.strip_prefix(archive).unwrap_or(&path);
        let member = member.to_string_lossy().into_owned();
        let target = tally_core::operations::unused_path(&dest.join(name), |path| {
            taken.contains(path) || path.symlink_metadata().is_ok()
        });
        let name = target.file_name().unwrap_or(name).to_string_lossy();
        let named = (member, name.into_owned());
        match unpacks.iter_mut().find(|unpack| unpack.archive == archive) {
            Some(unpack) => unpack.named.push(named),
            None => unpacks.push(Unpack {
                archive: archive.to_path_buf(),
                named: vec![named],
            }),
        }
        taken.insert(target);
    }
    (unpacks, plain)
}

pub fn unpack_archived(
    ui: &mut Ui,
    paths: Vec<PathBuf>,
    dest: PathBuf,
    rest: impl FnOnce(&mut Ui, Vec<PathBuf>, PathBuf) + Send + 'static,
) {
    ui.services.offload(
        ui.id,
        move || {
            let (unpacks, plain) = sort_archived(paths, &dest);
            (unpacks, plain, dest)
        },
        move |ui, _, (unpacks, plain, dest)| {
            for Unpack { archive, named } in unpacks {
                let password = ui
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .find(|pane| matches!(&pane.location, Location::Archive(a) if a.source == archive))
                    .and_then(|pane| pane.archive_password.clone());
                let id = ui.services.submit_operation(
                    ui.id,
                    Operation::Extract {
                        archive,
                        members: None,
                        named,
                        dest: dest.clone(),
                        password,
                    },
                );
                crate::arrivals::expect(ui, id, &[&dest]);
                track_job(ui, id, "Extract");
            }
            if !plain.is_empty() {
                rest(ui, plain, dest);
            }
        },
    );
}

fn listed_here(pane: &crate::state::Pane, name: &str) -> bool {
    pane.location
        .native_path()
        .is_some_and(|folder| pane.entries.position(&folder.join(name)).is_some())
}

pub fn compress_dialog(ui: &mut Ui) {
    let paths = selected_paths(ui);
    if paths.is_empty() {
        return;
    }
    if !command_allowed(ui, "compress") {
        toast(ui, "Compress needs a local folder", None);
        return;
    }
    let pane = ui.pane();
    let single = match paths.as_slice() {
        [path] => {
            let folder = pane.entry(path).is_some_and(|entry| entry.is_dir_like());
            Some((path.as_path(), folder))
        }
        _ => None,
    };
    let last = ui.services.state.lock().compression;
    let (format, compression) = last.unwrap_or((ArchiveFormat::Zip, Compression::Balanced));
    let name = archive::suggested_name(single, format, |name| listed_here(pane, name));
    ui.dialog = Some(Dialog::Compress {
        name: TextEdit::new(name),
        format,
        compression,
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
        running: true,
        started: Some(std::time::Instant::now()),
        origin: Some(ui.pane().location.clone()),
        ..Default::default()
    });
    trim_jobs(&mut ui.jobs);
}

pub fn track_plugin_job(ui: &mut Ui, id: u64, label: &str, paths: &[PathBuf]) {
    let now = std::time::Instant::now();
    ui.jobs.push(crate::services::JobView {
        queued: false,
        id,
        label: label.to_string(),
        running: true,
        started: Some(now),
        heard: Some(now),
        first: paths.first().cloned(),
        items: paths.len(),
        origin: Some(ui.pane().location.clone()),
        kind: crate::services::JobKind::Plugin,
        ..Default::default()
    });
    trim_jobs(&mut ui.jobs);
}

pub fn request_quit(ui: &mut Ui, tx: &mut rune::Tx) {
    if ui.services.working() {
        ui.dialog = Some(Dialog::Quit);
    } else {
        tx.quit();
    }
}

pub fn resume(ui: &mut Ui, record: tally_core::journal::Unfinished) {
    if record.locked && record.task.password().is_none() {
        let name = record.name().to_owned();
        let archive = record.task.archive().unwrap_or(&name).to_owned();
        ui.unfinished.push(record);
        let action = PendingArchive::Continue {
            record: name,
            archive,
        };
        ui.locked.push_back((action, false));
        return;
    }
    match record.resume() {
        Ok((task, journal)) => submit_recorded(ui, task, Record::Open(Box::new(journal))),
        Err(error) => tracing::warn!("continuing an operation: {error:#}"),
    }
}

pub fn rejoin(ui: &mut Ui, running: tally_core::journal::Running) {
    submit_recorded(ui, running.task.clone(), Record::Running(running));
}

fn submit_recorded(ui: &mut Ui, task: Operation, record: Record) {
    let label = kind_label(task.kind());
    let id = ui.services.submit_with(ui.id, task, record);
    track_job(ui, id, label);
}

pub fn dismiss_unfinished(ui: &mut Ui, index: usize) {
    let record = ui.unfinished.remove(index);
    ui.services.background(move || {
        if let Err(error) = record.dismiss() {
            tracing::warn!("{error:#}");
        }
    });
}

pub fn kind_label(kind: tally_core::journal::Kind) -> &'static str {
    use tally_core::journal::Kind;
    match kind {
        Kind::Copy => "Copy",
        Kind::Move => "Move",
        Kind::Trash => "Move to Trash",
        Kind::Extract => "Extract",
        Kind::Compress => "Compress",
        Kind::Delete => "Delete",
        Kind::Rename => "Rename",
        Kind::Restore => "Restore",
        Kind::Chmod => operations::SET_PERMISSIONS,
        Kind::Chown => operations::SET_OWNER,
        Kind::Create => "New item",
        Kind::History | Kind::Undo => "Undo",
        Kind::Redo => "Redo",
    }
}

pub fn cancel_conflict(ui: &mut Ui) {
    if let Some(job) = ui.conflicts.first().map(|(job, ..)| *job) {
        cancel_job(ui, job);
    }
    ui.dialog = None;
}

pub fn cancel_job(ui: &mut Ui, id: u64) {
    ui.cancelling_jobs.insert(id);
    ui.drop_questions(id);
    ui.services.cancel_operation(id);
}

pub fn trim_jobs(jobs: &mut Vec<crate::services::JobView>) {
    const RECENT_JOBS: usize = 12;
    while jobs.len() > RECENT_JOBS {
        let Some(index) = jobs.iter().position(|job| !job.running) else {
            break;
        };
        crate::services::discard(jobs.remove(index));
    }
}

pub fn toast(ui: &mut Ui, title: &str, detail: Option<String>) {
    let title = crate::diagnostics::sanitize_toast_text(title);
    let detail = detail
        .map(|value| {
            let lines: Vec<String> = value
                .lines()
                .map(crate::diagnostics::sanitize_toast_text)
                .collect();
            lines.join("\n")
        })
        .filter(|value| !value.is_empty());
    push_toast(
        ui,
        crate::state::ToastState {
            title,
            detail,
            error: None,
            again: None,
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
    error_toast_again(ui, report, None);
}

fn error_toast_again(
    ui: &mut Ui,
    report: crate::diagnostics::ErrorReport,
    again: Option<(u64, Retry)>,
) {
    let title = report.title.clone();
    let detail = report.toast_detail();
    push_toast(
        ui,
        crate::state::ToastState {
            title,
            detail,
            error: Some(report),
            again,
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
    let again = report.again.as_deref().map(|retry| (id, retry.clone()));
    error_toast_again(ui, diagnostic, again);
}

pub fn try_again(ui: &mut Ui, id: u64, retry: Retry) {
    ui.jobs.retain(|job| job.id != id);
    submit_recorded(ui, retry.task, Record::New(retry.begun));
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
    let pane_id = ui.pane().id;
    if query.is_empty() || ui.search_reach() != TypingMode::Search {
        ui.services.cancel_search(pane_id);
        let pane = ui.pane_mut();
        let interrupted = pane
            .search
            .as_ref()
            .is_some_and(|search| search.interrupted);
        pane.query = query.clone();
        pane.filter = (!query.is_empty()).then_some(query);
        pane.clear_search_state();
        if interrupted {
            ui.start_pane_listing(pane_id, &ui.services.config());
        }
        return;
    }
    let Some(root_path) = ui.pane().location.native_path().map(Path::to_path_buf) else {
        ui.services.cancel_search(pane_id);
        return;
    };
    let config = ui.services.config();
    let filter = ui.chooser.as_ref().map(|chooser| chooser.filter.clone());
    let pane = ui.pane_mut();
    pane.query = query.clone();
    if pane.search_backup.is_none() {
        pane.search_backup = Some((pane.entries.clone(), pane.shown.clone()));
    }
    pane.clear_selection();
    pane.empty_entries();
    pane.filter = None;
    pane.generation += 1;
    let generation = pane.generation;
    let show_hidden = pane.show_hidden;
    let interrupted = std::mem::take(&mut pane.loading)
        || pane
            .search
            .as_ref()
            .is_some_and(|search| search.interrupted);
    let sort = pane.search.as_ref().and_then(|search| search.sort);
    pane.search = Some(crate::state::SearchView {
        sort,
        capped: false,
        scanned: 0,
        done: false,
        generation,
        loading: true,
        interrupted,
        kept: None,
    });
    ui.services.start_search(
        ui.id,
        pane_id,
        generation,
        SearchRequest {
            root: root_path,
            query,
            opts: SearchOptions {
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
                rules: tally_core::search::SearchRules::from_config(&config.search),
            },
            filter,
        },
    );
}

pub fn clear_search(ui: &mut Ui) {
    ui.search_edit = TextEdit::new("");
    ui.search_open = false;
    run_search(ui);
}

pub fn show_settings(ui: &mut Ui, tab: Option<usize>) {
    if ui.settings.is_none() {
        ui.settings = Some(crate::settings::SettingsState::new());
    }
    if let Some(tab) = tab {
        crate::settings::go(ui, tab, None);
    }
}

pub(crate) fn tree_id(path: &Path) -> Option<String> {
    let inside = path.strip_prefix(tally_core::xdg::home_dir()?).ok()?;
    (!inside.as_os_str().is_empty()).then(|| inside.to_string_lossy().into_owned())
}

pub(crate) fn tree_path(id: &str) -> PathBuf {
    tally_core::xdg::home_dir().unwrap_or_default().join(id)
}

pub fn follow_folder_tree(ui: &mut Ui, tx: &mut Tx) {
    if !ui.folder_tree_ready {
        return;
    }
    let shown = ui.pane().location.native_path().and_then(tree_id);
    let shown = shown.filter(|id| ui.folder_tree.contains(id));
    if ui.folder_tree.selected().next() == shown.as_deref() {
        return;
    }
    match shown {
        Some(id) => {
            ui.folder_tree.expand_to(&id);
            ui.folder_tree.select(&id);
            ui.folder_tree.reveal(&id, tx);
        }
        None => ui.folder_tree.clear_selection(),
    }
}

fn tree_ids(tree: &rune_kit::TreeModel<rune_kit::FileNode<()>>) -> Vec<String> {
    let mut out = Vec::new();
    let mut parents = vec![None];
    while let Some(parent) = parents.pop() {
        for id in tree.children(parent.as_deref()) {
            let id = id.to_owned();
            parents.push(Some(id.clone()));
            out.push(id);
        }
    }
    out
}

pub fn ensure_folder_tree(ui: &mut Ui) {
    if ui.folder_tree_ready || !ui.services.config().appearance.sidebar_tree {
        return;
    }
    let Some(home) = tally_core::xdg::home_dir() else {
        return;
    };
    ui.services.offload(
        ui.id,
        move || folder_tree(&home, &[]),
        |ui, _, tree| {
            ui.folder_tree = tree;
            ui.folder_tree_ready = true;
        },
    );
}

pub fn refresh_folder_tree(ui: &mut Ui, touched: Vec<PathBuf>) {
    if !ui.folder_tree_ready || !ui.services.config().appearance.sidebar_tree {
        return;
    }
    let Some(home) = tally_core::xdg::home_dir() else {
        return;
    };
    let touched: Vec<PathBuf> = touched
        .into_iter()
        .filter(|path| path.starts_with(&home))
        .collect();
    if touched.is_empty() {
        return;
    }
    let known = touched
        .iter()
        .any(|path| tree_id(path).is_none_or(|id| ui.folder_tree.contains(&id)));
    let open: Vec<String> = tree_ids(&ui.folder_tree)
        .into_iter()
        .filter(|id| ui.folder_tree.is_expanded(id))
        .collect();
    ui.folder_tree_run += 1;
    let run = ui.folder_tree_run;
    ui.services.offload(
        ui.id,
        move || {
            (known || touched.iter().any(|path| path.is_dir())).then(|| folder_tree(&home, &open))
        },
        move |ui, _, tree| {
            let Some(mut tree) = tree.filter(|_| ui.folder_tree_run == run) else {
                return;
            };
            let old = &ui.folder_tree;
            for id in tree_ids(old).iter().filter(|id| old.is_expanded(id)) {
                if tree.contains(id) {
                    tree.set_expanded(id, true);
                }
            }
            if let Some(id) = old.selected().next()
                && tree.contains(id)
            {
                tree.select(id);
            }
            ui.folder_tree = tree;
        },
    );
}

fn hidden(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

fn shown_folders(root: &Path, depth: usize) -> impl Iterator<Item = PathBuf> + use<> {
    walkdir::WalkDir::new(root)
        .max_depth(depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !hidden(entry.file_name()))
        .flatten()
        .filter(|entry| entry.depth() > 0 && entry.file_type().is_dir())
        .map(|entry| entry.into_path())
}

fn folder_tree(home: &Path, open: &[String]) -> rune_kit::TreeModel<rune_kit::FileNode<()>> {
    let opened: std::collections::BTreeSet<&Path> = open
        .iter()
        .flat_map(|id| Path::new(id).ancestors())
        .filter(|inside| !inside.as_os_str().is_empty())
        .collect();
    let paths: std::collections::BTreeSet<PathBuf> = shown_folders(home, FOLDER_TREE_DEPTH)
        .take(FOLDER_TREE_LIMIT)
        .chain(
            opened
                .iter()
                .flat_map(|inside| shown_folders(&home.join(inside), 1)),
        )
        .collect();
    let mut tree = rune_kit::FileTree::new()
        .compact_folders(false)
        .build_paths(
            paths
                .iter()
                .filter_map(|path| path.strip_prefix(home).ok())
                .map(|inside| (inside.to_string_lossy().into_owned(), true)),
        );
    for id in tree_ids(&tree) {
        if !tree.has_children(&id) && shown_folders(&home.join(&id), 1).next().is_none() {
            tree.set_branch(&id, false);
        }
    }
    tree
}

pub fn toggle_sidebar(ui: &mut Ui) {
    ui.sidebar_open = !ui.sidebar_open;
    if ui.window_size[0] < crate::view::NARROW_WIDTH {
        return;
    }
    let open = ui.sidebar_open;
    ui.services
        .update_config(|c| c.appearance.show_sidebar = open);
}

pub fn toggle_preview(ui: &mut Ui) {
    ui.preview_open = !ui.preview_open;
    let (open, choosing) = (ui.preview_open, ui.chooser_mode);
    if open {
        crate::bundled::look(ui);
    }
    ui.services.update_config(|c| {
        if choosing {
            c.chooser.show_preview = open;
        } else {
            c.appearance.show_preview = open;
        }
    });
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
        tailnet: None,
    });
}

pub fn place_context(ui: &mut Ui, place: Location, point: PointerPress) {
    ui.context_menu = Some(ContextMenuState {
        point,
        target: None,
        drive: None,
        place: Some(place),
        tab: None,
        tailnet: None,
    });
}

pub fn tailnet_context(ui: &mut Ui, target: crate::menus::TailnetTarget, point: PointerPress) {
    ui.context_menu = Some(ContextMenuState {
        point,
        target: None,
        drive: None,
        place: None,
        tab: None,
        tailnet: Some(target),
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

pub fn command_label(ui: &Ui, command: &Command) -> &'static str {
    let pinned = || folder_to_pin(ui).is_some_and(|folder| is_pinned(ui, &Location::local(folder)));
    if command.id == "pin" && pinned() {
        UNPIN_LABEL
    } else {
        command.label
    }
}

fn pin_uri(place: &Location) -> Option<String> {
    match place {
        Location::Remote { uri, .. } => Some(uri.clone()),
        _ => place.native_path().map(tally_core::location::file_uri),
    }
}

pub fn is_pinned(ui: &Ui, place: &Location) -> bool {
    pin_uri(place).is_some_and(|uri| ui.bookmarks.iter().any(|bookmark| bookmark.uri == uri))
}

pub fn folder_to_pin(ui: &Ui) -> Option<PathBuf> {
    let pane = ui.pane();
    if !matches!(pane.location, Location::Local(_) | Location::Recent) {
        return None;
    }
    if pane.selection.is_empty() {
        let folder = pane.location.native_path()?;
        let place = ui.places.iter().any(|(_, known)| known == folder);
        return (folder.parent().is_some() && !place).then(|| folder.to_path_buf());
    }
    let only = pane.selection.iter().next()?;
    let folder = pane.entry(&only)?.is_dir_like();
    (pane.selection.len() == 1 && folder).then_some(only)
}

pub fn toggle_pin(ui: &mut Ui, place: Location) {
    let Some(uri) = pin_uri(&place) else { return };
    let name = place.title();
    let shown = match place.native_path() {
        Some(path) => path.display().to_string(),
        None => name.clone(),
    };
    let detail = shown.clone();
    ui.services.offload(
        ui.id,
        move || {
            tally_core::xdg::edit_bookmarks(|bookmarks| {
                if let Some(index) = bookmarks.iter().position(|b| b.uri == uri) {
                    bookmarks.remove(index);
                    "Unpinned"
                } else {
                    bookmarks.push(tally_core::xdg::Bookmark { uri, label: name });
                    "Pinned to sidebar"
                }
            })
        },
        move |ui, _, written| match written {
            Ok((bookmarks, title)) => {
                ui.bookmarks = bookmarks;
                toast(ui, title, Some(shown));
            }
            Err(e) => error_with_location(
                ui,
                "Could not update bookmarks",
                format!("{detail}: {e}"),
                Some("Bookmarks"),
            ),
        },
    );
}

pub fn confirm_delete(ui: &mut Ui) {
    if !matches!(ui.dialog, Some(Dialog::ConfirmDelete { .. })) {
        return;
    }
    if let Some(Dialog::ConfirmDelete {
        targets, in_trash, ..
    }) = ui.dialog.take()
    {
        delete_for_good(ui, targets, in_trash);
    }
}

fn delete_for_good(
    ui: &mut Ui,
    targets: Vec<tally_core::operations::DeleteTarget>,
    in_trash: bool,
) {
    let id = ui
        .services
        .submit_operation(ui.id, Operation::Delete { targets, in_trash });
    track_job(ui, id, "Delete");
}

pub fn confirm_batch_rename(ui: &mut Ui) {
    let Some(Dialog::BatchRename {
        find,
        replace,
        regex,
        keep_ext,
        ..
    }) = &ui.dialog
    else {
        return;
    };
    let find = find.text.clone();
    let replace = replace.text.clone();
    let regex_mode = *regex;
    let keep_ext = *keep_ext;
    let selected = ui.pane().selection.clone();
    let asked = (find.clone(), replace.clone(), regex_mode, keep_ext);
    ui.services.offload(
        ui.id,
        move || {
            let pattern = regex_mode.then(|| regex::Regex::new(&find)).transpose();
            let pattern = pattern.map_err(|e| RenameProblem::Find(pattern_problem(&e)))?;
            let rename = |stem: &str| match &pattern {
                Some(pattern) => pattern.replace_all(stem, replace.as_str()).into_owned(),
                None if find.is_empty() => stem.to_owned(),
                None => stem.replace(&find, &replace),
            };
            renamed_pairs(selected.iter(), keep_ext, rename)
        },
        move |ui, _, pairs| {
            let Some(Dialog::BatchRename {
                find,
                replace,
                regex,
                keep_ext,
                problem,
            }) = &mut ui.dialog
            else {
                return;
            };
            let (asked_find, asked_replace, asked_regex, asked_ext) = &asked;
            if find.text != *asked_find
                || replace.text != *asked_replace
                || regex != asked_regex
                || keep_ext != asked_ext
            {
                return;
            }
            let pairs = match pairs {
                Ok(pairs) => pairs,
                Err(found) => {
                    *problem = Some(found);
                    return;
                }
            };
            ui.dialog = None;
            if !pairs.is_empty() {
                ui.pane_mut().renamed.extend(
                    pairs
                        .iter()
                        .map(|(from, to)| Renamed::new(from.clone(), to.clone())),
                );
                let id = ui
                    .services
                    .submit_operation(ui.id, Operation::BatchRename { pairs });
                track_job(ui, id, "Batch Rename");
            }
        },
    );
}

fn pattern_problem(error: &regex::Error) -> String {
    let text = error.to_string();
    let last = text.lines().last().unwrap_or_default();
    let reason = last.strip_prefix("error: ").unwrap_or(last);
    let mut letters = reason.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

fn readable_name(name: &OsStr) -> String {
    let mut out = String::new();
    for chunk in name.as_bytes().utf8_chunks() {
        out.push_str(chunk.valid());
        let stray = chunk.invalid().iter();
        out.extend(stray.filter_map(|byte| char::from_u32(STRAY_BYTE + u32::from(*byte))));
    }
    out
}

fn written_name(name: &str) -> OsString {
    let mut bytes = Vec::with_capacity(name.len());
    for letter in name.chars() {
        match u32::from(letter).checked_sub(STRAY_BYTE) {
            Some(byte @ 0x80..=0xff) => bytes.push(byte as u8),
            _ => bytes.extend_from_slice(letter.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    OsString::from_vec(bytes)
}

fn renamed_pairs(
    paths: impl Iterator<Item = PathBuf>,
    keep_ext: bool,
    rename: impl Fn(&str) -> String,
) -> Result<Vec<(PathBuf, PathBuf)>, RenameProblem> {
    let mut pairs = Vec::new();
    for path in paths {
        let Some(name) = path.file_name().map(readable_name) else {
            continue;
        };
        let split = match name.rfind('.') {
            Some(i) if keep_ext && i > 0 => i,
            _ => name.len(),
        };
        let (stem, ext) = name.split_at(split);
        let new_name = format!("{}{ext}", rename(stem));
        if new_name == name {
            continue;
        }
        let new_name = match tally_core::operations::valid_name(&new_name) {
            Ok(name) => name,
            Err(e) => {
                return Err(RenameProblem::Replace(format!(
                    "{e} (\u{201c}{name}\u{201d})"
                )));
            }
        };
        if new_name != name
            && let Some(parent) = path.parent()
        {
            pairs.push((path.clone(), parent.join(written_name(&new_name))));
        }
    }
    Ok(pairs)
}

pub fn open_properties(ui: &mut Ui, path: PathBuf) {
    if ui.pane().selection.len() > 1 && ui.pane().selection.contains(&path) {
        ui.dialog = Some(Dialog::SelectionProperties);
        measure_selection(ui);
        return;
    }
    let known = ui.pane().entry(&path).filter(|e| e.has_details()).cloned();
    if let Some(entry) = known {
        return show_properties(ui, entry);
    }
    ui.services.offload(
        ui.id,
        move || {
            let entry = tally_core::Entry::from_path(&path, true);
            entry.read_details();
            entry.type_label();
            entry
        },
        |ui, _, entry| show_properties(ui, entry),
    );
}

pub fn recheck_properties(ui: &mut Ui, pane: u64) {
    let Some(Dialog::Properties { entry: shown, .. }) = &ui.dialog else {
        return;
    };
    let path = shown.path();
    let Some(pane) = ui.find_pane(pane).filter(|pane| {
        pane.location
            .native_path()
            .is_some_and(|folder| path.parent() == Some(folder))
    }) else {
        return;
    };
    let same_file = |entry: &tally_core::Entry| {
        entry.inode != 0 && (entry.dev, entry.inode) == (shown.dev, shown.inode)
    };
    let renamed = match pane.entries.find(&path) {
        Some(_) => None,
        None => pane
            .entries
            .iter()
            .find(|entry| same_file(entry))
            .map(tally_core::Entry::path),
    };
    let facts = |entry: &tally_core::Entry| (entry.path(), entry.size, entry.modified, entry.mode);
    let before = facts(shown);
    ui.services.offload(
        ui.id,
        move || {
            let now = [Some(path), renamed]
                .into_iter()
                .flatten()
                .find(|path| path.symlink_metadata().is_ok())?;
            let entry = tally_core::Entry::from_path(&now, true);
            entry.read_details();
            entry.type_label();
            Some(entry)
        },
        move |ui, _, entry| {
            let same = matches!(
                &ui.dialog,
                Some(Dialog::Properties { entry: shown, .. }) if facts(shown) == before
            );
            match entry {
                _ if !same => {}
                None => ui.dialog = None,
                Some(entry) if entry.error().is_none() && facts(&entry) != before => {
                    show_properties(ui, entry)
                }
                Some(_) => {}
            }
        },
    );
}

fn show_properties(ui: &mut Ui, entry: tally_core::Entry) {
    if let Some(error) = entry.error() {
        error_for_path(
            ui,
            "Could not read properties",
            &entry.path(),
            error.to_owned(),
            Some("Properties"),
        );
        return;
    }
    let mut measured = true;
    if entry.is_dir_like() {
        let path = entry.path();
        measured = entry.folder_size().is_some() || !path.is_absolute();
        if !measured {
            let limit = ui.services.config().views.folder_size_limit;
            ui.services
                .request_folder_size(ui.id, ui.pane().id, path, limit);
        }
    } else {
        ui.services.request_media_info(ui.id, entry.path());
    }
    ui.dialog = Some(Dialog::Properties {
        entry,
        info: None,
        measured,
    });
}

fn measure_selection(ui: &mut Ui) {
    let pane = ui.pane();
    if pane.selected_totals().unmeasured == 0 {
        return;
    }
    let (services, window, id) = (ui.services.clone(), ui.id, pane.id);
    let (entries, selection) = (pane.entries.clone(), pane.selection.clone());
    let limit = services.config().views.folder_size_limit;
    ui.services.background(move || {
        for path in selection.iter() {
            if entries
                .find(&path)
                .is_some_and(|entry| entry.is_dir_like() && entry.folder_size().is_none())
            {
                services.request_folder_size(window, id, path, limit);
            }
        }
    });
}

pub fn open_with_dialog(ui: &mut Ui) {
    let paths = selected_paths(ui);
    let Some(first) = paths.first().cloned() else {
        return;
    };
    ui.services.offload(
        ui.id,
        move || {
            let mime = tally_core::xdg::detect_mime(&first);
            (
                tally_core::xdg::apps_for(&mime),
                tally_core::xdg::default_app(&mime),
            )
        },
        move |ui, _, (apps, default)| {
            ui.open_with_apps = apps;
            ui.open_with_default = default;
            ui.open_with_filter.replace_text("");
            ui.open_with_selected = 0;
            ui.open_with_height = 0.0;
            ui.dialog = Some(Dialog::OpenWith { paths });
        },
    );
}

pub fn open_terminal(ui: &mut Ui, path: PathBuf) {
    let config = ui.services.config();
    let target = path.clone();
    attempt(
        ui,
        "Could not open a terminal",
        &path,
        "Open Terminal",
        move || tally_core::xdg::open_terminal(&target, &config.general.terminal_command),
    );
}

pub fn restore_selection(ui: &mut Ui) {
    with_selected_details(ui, |ui| {
        let entries = ui.pane().selected_entries().into_iter().cloned().collect();
        restore_entries(ui, entries);
    });
}

pub fn confirm_restore(ui: &mut Ui) {
    if matches!(ui.dialog, Some(Dialog::RestoreItem(_)))
        && let Some(Dialog::RestoreItem(entry)) = ui.dialog.take()
    {
        restore_entries(ui, vec![*entry]);
    }
}

fn restore_entries(ui: &mut Ui, entries: Vec<tally_core::Entry>) {
    if !entries.is_empty() {
        let items = entries.iter().map(Into::into).collect();
        let id = ui
            .services
            .submit_operation(ui.id, Operation::Restore { items });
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

pub fn extract_all_to_dialog(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        ask_where_to_extract(ui, a, None);
    }
}

fn ask_where_to_extract(ui: &mut Ui, a: ArchiveLocation, members: Option<Vec<String>>) {
    let stem = archive::folder_name(&a.source);
    let dest = archive::folder_beside(&a.source).join(stem);
    ui.dialog = Some(Dialog::ExtractTo {
        path: TextEdit::new(dest.display().to_string()),
        archive: a.source,
        members,
    });
}

pub fn extract_to_dialog(ui: &mut Ui) {
    if let Location::Archive(a) = ui.pane().location.clone() {
        let members = chosen_members(ui, &a);
        ask_where_to_extract(ui, a, members);
        return;
    }
    let archives = |path: &PathBuf| archive::format_for(path).is_some();
    let Some(path) = ui.pane().selection.iter().find(archives) else {
        return;
    };
    let stem = archive::folder_name(&path);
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
    let input = path.text.trim().to_string();
    if input.is_empty() {
        toast(ui, "Extract needs a folder", None);
        return;
    }
    let location = Location::from_input(&input, ui.pane().location.native_path());
    let Some(dest) = location.native_path().map(Path::to_path_buf) else {
        toast(ui, "Extract needs a local folder", None);
        return;
    };
    let archive = archive.clone();
    let members = members.clone();
    let password = match &ui.pane().location {
        Location::Archive(a) if a.source == archive => ui.pane().archive_password.clone(),
        _ => None,
    };
    ui.dialog = None;
    let wanted = Unpacking {
        archive,
        members,
        dest,
        password,
    };
    extract_beside(ui, vec![wanted]);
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
    if listed_here(ui.pane(), &name) {
        if let Some(Dialog::Compress { error, .. }) = &mut ui.dialog {
            *error = Some(format!("“{name}” already exists here"));
        }
        return;
    }
    let dest = parent.join(name);
    ui.dialog = None;
    ui.services.state.lock().compression = Some((format, compression));
    ui.services.save_state();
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
    crate::arrivals::expect(ui, id, &[&parent]);
    track_job(ui, id, "Compress");
}

pub fn ask_to_unlock(ui: &mut Ui, pane_id: u64) {
    if let Some(pane) = ui.find_pane(pane_id).filter(|pane| pane.locked())
        && let Location::Archive(archive) = &pane.location
    {
        ui.dialog = Some(Dialog::Password {
            action: PendingArchive::Browse {
                pane: pane_id,
                source: archive.source.clone(),
            },
            edit: TextEdit::new(""),
            wrong: pane.archive_password.is_some(),
        });
    }
}

pub fn confirm_archive_password(ui: &mut Ui) {
    let Some(Dialog::Password { action, edit, .. }) = &ui.dialog else {
        return;
    };
    let password = edit.text.clone();
    match action {
        PendingArchive::Extract {
            archive,
            members,
            named,
            dest,
        } if named.is_empty() => {
            let wanted = Unpacking {
                archive: archive.clone(),
                members: members.clone(),
                dest: dest.clone(),
                password: Some(password),
            };
            ui.dialog = None;
            extract_beside(ui, vec![wanted]);
        }
        PendingArchive::Extract {
            archive,
            members,
            named,
            dest,
        } => {
            let pending = Operation::Extract {
                archive: archive.clone(),
                members: members.clone(),
                named: named.clone(),
                dest: dest.clone(),
                password: Some(password),
            };
            let into = dest.clone();
            ui.dialog = None;
            let id = ui.services.submit_operation(ui.id, pending);
            crate::arrivals::expect(ui, id, &[&into]);
            track_job(ui, id, "Extract");
        }
        PendingArchive::Continue { record: name, .. } => {
            let found = ui
                .unfinished
                .iter()
                .position(|record| record.name() == name);
            ui.dialog = None;
            if let Some(index) = found {
                let mut record = ui.unfinished.remove(index);
                record.task.unlock(Some(password));
                resume(ui, record);
            }
        }
        PendingArchive::Open { location, name } => {
            let (location, name) = (location.clone(), name.clone());
            ui.dialog = None;
            for pane in ui.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
                if matches!(&pane.location, Location::Archive(a) if a.source == location.source) {
                    pane.archive_password = Some(password.clone());
                }
            }
            ui.services
                .request_member(ui.id, location, name, Some(password));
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

fn same_filesystem(
    files: &[PathBuf],
    carried: Option<&PathSet>,
    dest: &Path,
    device: impl Fn(&Path) -> Option<Option<u64>>,
) -> Option<bool> {
    let remote = || match carried {
        Some(carried) => carried.has_remote(),
        None => files.iter().any(|p| tally_core::operations::is_remote(p)),
    };
    if files.is_empty() || tally_core::operations::is_remote(dest) || remote() {
        return Some(false);
    }
    match carried {
        Some(carried) => all_on_device(carried.parents(), dest, device),
        None => all_on_device(files.iter().map(|file| file.parent()), dest, device),
    }
}

fn all_on_device<'a>(
    parents: impl Iterator<Item = Option<&'a Path>>,
    dest: &Path,
    device: impl Fn(&Path) -> Option<Option<u64>>,
) -> Option<bool> {
    let target = device(dest)?;
    let mut checked = std::collections::HashSet::new();
    for parent in parents {
        let Some(parent) = parent else {
            return Some(false);
        };
        if checked.insert(parent) && (target.is_none() || device(parent)? != target) {
            return Some(false);
        }
    }
    Some(true)
}

pub fn holds_itself(ui: &Ui, dest: &Path, files: &[PathBuf]) -> bool {
    match ui.carried_as(files) {
        Some(carried) => carried.holds(dest),
        None => files.iter().any(|path| dest.starts_with(path)),
    }
}

pub fn takes_from(ui: &Ui, dest: &Path, files: &[PathBuf]) -> bool {
    !holds_itself(ui, dest, files)
        && !match ui.carried_as(files) {
            Some(carried) => carried.has_child_in(dest),
            None => files.iter().any(|path| path.parent() == Some(dest)),
        }
}

pub fn drop_allowed(ui: &Ui, dest: &Path, files: &[PathBuf]) -> bool {
    can_write_into(dest) && takes_from(ui, dest, files)
}

pub fn refuse_drop(ui: &mut Ui, dest: Option<&Path>, files: &[PathBuf]) {
    let Some(dest) = dest else {
        toast(ui, "Drops need a folder", None);
        return;
    };
    if let Err(reason) = check_destination(dest) {
        toast(ui, reason, None);
    } else if holds_itself(ui, dest, files) {
        toast(ui, "A folder can’t be moved into itself", None);
    }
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

pub fn drop_files(ui: &mut Ui, pane_id: u64, target: Option<PathBuf>, files: &[PathBuf], tx: &Tx) {
    let Some(pane) = ui.find_pane(pane_id) else {
        return;
    };
    let dest = target.or_else(|| pane.location.transfer_destination());
    let Some(dest) = dest else {
        toast(ui, "Drops need a folder", None);
        return;
    };
    drop_into(ui, dest, files, tx);
}

fn held_operation(mods: Mods) -> Option<rune::DragOperation> {
    use rune::DragOperation;
    match (mods.ctrl, mods.shift) {
        (true, true) => Some(DragOperation::Link),
        (true, false) => Some(DragOperation::Copy),
        (false, true) => Some(DragOperation::Move),
        (false, false) => None,
    }
}

fn asked_operation(
    mods: Mods,
    chosen: Option<rune::DragOperation>,
    usual: Option<rune::DragOperation>,
) -> Option<rune::DragOperation> {
    use rune::DragOperation;
    held_operation(mods).or(chosen
        .filter(|chosen| *chosen == DragOperation::Copy && usual == Some(DragOperation::Move)))
}

fn usual_operation(ui: &Ui, dest: &Path, files: &[PathBuf]) -> Option<rune::DragOperation> {
    use rune::DragOperation;
    use tally_core::config::DropAction;
    match ui.services.config().general.drop_action {
        DropAction::Auto => {
            let same = same_filesystem(files, ui.carried_as(files), dest, |path| DEVICE.get(path));
            Some(if same == Some(true) {
                DragOperation::Move
            } else {
                DragOperation::Copy
            })
        }
        DropAction::Copy => Some(DragOperation::Copy),
        DropAction::Move => Some(DragOperation::Move),
        DropAction::Menu => None,
    }
}

pub fn drop_feedback(ui: &Ui, dest: &Path, info: &rune::DropInfo) -> rune::DropFeedback {
    if !can_write_into(dest) || !takes_from(ui, dest, info.paths()) {
        return rune::DropFeedback::none();
    }
    let operation = held_operation(info.mods())
        .or_else(|| usual_operation(ui, dest, info.paths()))
        .unwrap_or(rune::DragOperation::Copy);
    rune::DropFeedback::from(operation).accepts(DROPS | operation.into())
}

pub fn drop_into(ui: &mut Ui, dest: PathBuf, files: &[PathBuf], tx: &Tx) {
    let usual = usual_operation(ui, &dest, files);
    let asked = asked_operation(tx.drag_mods(), tx.drop_operation(), usual);
    place_files(ui, dest, files, asked);
}

fn place_files(ui: &mut Ui, dest: PathBuf, files: &[PathBuf], asked: Option<rune::DragOperation>) {
    use rune::DragOperation;
    let files = droppable(&dest, files);
    if files.is_empty() {
        return;
    }
    if let Err(reason) = check_destination(&dest) {
        toast(ui, reason, None);
        return;
    }
    if asked.is_none()
        && ui.services.config().general.drop_action == tally_core::config::DropAction::Auto
    {
        ui.services.offload(
            ui.id,
            move || {
                let same = same_filesystem(&files, None, &dest, |path| Some(DEVICE.learn(path)));
                let operation = if same == Some(true) {
                    DragOperation::Move
                } else {
                    DragOperation::Copy
                };
                (operation, dest, files)
            },
            |ui, _, (operation, dest, files)| transfer(ui, operation, dest, files),
        );
        return;
    }
    let Some(kind) = asked.or_else(|| usual_operation(ui, &dest, &files)) else {
        ui.dialog = Some(Dialog::Drop { paths: files, dest });
        return;
    };
    transfer(ui, kind, dest, files);
}

fn transfer(ui: &mut Ui, kind: rune::DragOperation, dest: PathBuf, files: Vec<PathBuf>) {
    if files.iter().any(|path| maybe_archived(path)) {
        return unpack_archived(ui, files, dest, move |ui, files, dest| {
            transfer_plain(ui, kind, dest, files);
        });
    }
    transfer_plain(ui, kind, dest, files);
}

fn transfer_plain(ui: &mut Ui, kind: rune::DragOperation, dest: PathBuf, files: Vec<PathBuf>) {
    use rune::DragOperation;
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
                crate::arrivals::expect(ui, id, &[&dest]);
                track_job(ui, id, "Link");
            }
            return;
        }
        _ => (Operation::Copy { paths: files, dest }, "Copy"),
    };
    let into = operation.destination().map(Path::to_path_buf);
    let id = ui.services.submit_operation(ui.id, operation);
    if let Some(into) = into {
        crate::arrivals::expect(ui, id, &[&into]);
    }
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
    let kind = if copy {
        rune::DragOperation::Copy
    } else {
        rune::DragOperation::Move
    };
    transfer(ui, kind, dest, paths);
}

pub fn run_program(ui: &mut Ui, path: PathBuf, terminal: bool) {
    let config = ui.services.config();
    let target = path.clone();
    let title = if terminal {
        "Could not run in a terminal"
    } else {
        "Could not run the program"
    };
    attempt(ui, title, &path, "Run Program", move || {
        if terminal {
            tally_core::xdg::run_in_terminal(&target, &[], &config.general.terminal_command)
        } else {
            tally_core::xdg::run_program(&target)
        }
    });
}

pub fn create_link(ui: &mut Ui, hard: bool) {
    let selected = ui.pane().selection.clone();
    let work = move || {
        let mut ops = Vec::new();
        for target in selected.iter() {
            let Some(name) = target.file_name() else {
                continue;
            };
            let name = tally_core::operations::name_with_tail(name, " (link)".as_ref());
            let parent = target.parent().unwrap_or(Path::new("/"));
            let link = tally_core::operations::unique_path(&parent.join(name));
            let target = target.clone();
            ops.push(Operation::CreateLink { target, link, hard });
        }
        ops
    };
    ui.services.offload(ui.id, work, |ui, _, ops| {
        for op in ops {
            let id = ui.services.submit_operation(ui.id, op);
            track_job(ui, id, "Create Link");
        }
    });
}

fn change_recent(
    ui: &mut Ui,
    title: &'static str,
    work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    forget: impl FnOnce(&mut tally_core::state::State) + Send + 'static,
) {
    ui.services.offload(ui.id, work, move |ui, _, done| {
        match done {
            Ok(()) => {
                forget(&mut ui.services.state.lock());
                ui.services.save_state();
            }
            Err(e) => error_with_location(ui, title, e.to_string(), Some("Recent")),
        }
        ui.start_listing();
    });
}

pub fn remove_recent(ui: &mut Ui) {
    let paths = selected_paths(ui);
    let folders = paths.clone();
    change_recent(
        ui,
        "Could not update recent files",
        move || tally_core::recent::remove(&paths),
        move |state| state.forget_folders(&folders),
    );
}

pub fn confirm_clear_recent(ui: &mut Ui) {
    if !matches!(ui.dialog, Some(Dialog::ClearRecent)) {
        return;
    }
    ui.dialog = None;
    change_recent(
        ui,
        "Could not clear recent files",
        tally_core::recent::clear,
        tally_core::state::State::forget_all_folders,
    );
}

fn open_own_folder(ui: &mut Ui, title: &'static str, folder: PathBuf) {
    let target = folder.clone();
    ui.services.offload(
        ui.id,
        move || std::fs::create_dir_all(&target),
        move |ui, _, made| match made {
            Ok(()) => {
                ui.dialog = None;
                ui.settings = None;
                ui.add_tabs([Location::local(folder)], true);
            }
            Err(e) => error_for_path(ui, title, &folder, e.to_string(), Some("Open")),
        },
    );
}

pub fn open_config_folder(ui: &mut Ui) {
    let path = ui.services.config_path();
    let folder = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    open_own_folder(ui, "Could not open the settings folder", folder);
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
    let fits = |conflict: &tally_core::operations::Conflict| match choice {
        ConflictChoice::Merge => conflict.is_dir,
        ConflictChoice::Replace => !conflict.is_dir,
        _ => true,
    };
    if apply && let Some(job) = ui.conflicts.first().map(|(job, ..)| *job) {
        ui.services.remember_choice(job, choice);
        let mut kept = Vec::new();
        for item in ui.conflicts.drain(..) {
            if item.0 == job && fits(&item.1) {
                let _ = item.2.send(choice);
            } else {
                kept.push(item);
            }
        }
        ui.conflicts = kept;
    } else if !ui.conflicts.is_empty() {
        let item = ui.conflicts.remove(0);
        let _ = item.2.send(choice);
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
        label: "Parent Folder",
        category: "Navigation",
        shortcut: "Alt+Up",
    },
    Command {
        id: "home",
        label: "Home Folder",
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
        label: "Go to Folder…",
        category: "Navigation",
        shortcut: "Ctrl+Shift+P",
    },
    Command {
        id: "search",
        label: "Search Files",
        category: "Navigation",
        shortcut: "Ctrl+F",
    },
    Command {
        id: "rebuild-search-index",
        label: "Rebuild Search Index",
        category: "Navigation",
        shortcut: "",
    },
    Command {
        id: "edit-location",
        label: "Edit Location",
        category: "Navigation",
        shortcut: "Ctrl+L",
    },
    Command {
        id: "new-tab",
        label: "New Tab",
        category: "Tabs",
        shortcut: "Ctrl+T",
    },
    Command {
        id: "close-tab",
        label: "Close Tab",
        category: "Tabs",
        shortcut: "Ctrl+W",
    },
    Command {
        id: "next-tab",
        label: "Next Tab",
        category: "Tabs",
        shortcut: "Ctrl+Tab",
    },
    Command {
        id: "previous-tab",
        label: "Previous Tab",
        category: "Tabs",
        shortcut: "Ctrl+Shift+Tab",
    },
    Command {
        id: "split",
        label: "Split View",
        category: "Tabs",
        shortcut: "F3",
    },
    Command {
        id: "close-pane",
        label: "Close Pane",
        category: "Tabs",
        shortcut: "Ctrl+Alt+W",
    },
    Command {
        id: "switch-pane",
        label: "Switch Pane",
        category: "Tabs",
        shortcut: "F6",
    },
    Command {
        id: "new-window",
        label: "New Window",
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
        label: "Open With…",
        category: "Files",
        shortcut: "",
    },
    Command {
        id: "open-terminal",
        label: "Open Terminal Here",
        category: "Files",
        shortcut: "F4",
    },
    Command {
        id: "pin",
        label: PIN_LABEL,
        category: "Files",
        shortcut: "",
    },
    Command {
        id: "rename",
        label: "Rename",
        category: "Files",
        shortcut: "F2",
    },
    Command {
        id: "new-folder",
        label: "New Folder",
        category: "Files",
        shortcut: "Ctrl+Shift+N",
    },
    Command {
        id: "new-file",
        label: "New File",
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
        id: "move-to",
        label: "Move To…",
        category: "Files",
        shortcut: "Ctrl+Shift+M",
    },
    Command {
        id: "trash",
        label: "Move to Trash",
        category: "Files",
        shortcut: "Delete",
    },
    Command {
        id: "delete",
        label: "Delete Permanently",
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
        id: "scripts",
        label: "Scripts…",
        category: "Files",
        shortcut: "",
    },
    Command {
        id: "extract-here",
        label: "Extract Here",
        category: "Archives",
        shortcut: "",
    },
    Command {
        id: "extract-to",
        label: "Extract To…",
        category: "Archives",
        shortcut: "",
    },
    Command {
        id: "select-all",
        label: "Select All",
        category: "Selection",
        shortcut: "Ctrl+A",
    },
    Command {
        id: "invert-selection",
        label: "Invert Selection",
        category: "Selection",
        shortcut: "Ctrl+Shift+I",
    },
    Command {
        id: "clear-selection",
        label: "Clear Selection",
        category: "Selection",
        shortcut: "Escape",
    },
    Command {
        id: "hidden",
        label: "Show Hidden Files",
        category: "View",
        shortcut: "Ctrl+H",
    },
    Command {
        id: "grid",
        label: "Grid View",
        category: "View",
        shortcut: "Alt+1",
    },
    Command {
        id: "list",
        label: "List View",
        category: "View",
        shortcut: "Alt+2",
    },
    Command {
        id: "miller",
        label: "Columns View",
        category: "View",
        shortcut: "Alt+3",
    },
    Command {
        id: "zoom-in",
        label: "Larger Icons",
        category: "View",
        shortcut: "Ctrl+Plus",
    },
    Command {
        id: "zoom-out",
        label: "Smaller Icons",
        category: "View",
        shortcut: "Ctrl+Minus",
    },
    Command {
        id: "zoom-reset",
        label: "Default Icon Size",
        category: "View",
        shortcut: "Ctrl+0",
    },
    Command {
        id: "interface-larger",
        label: "Larger Interface",
        category: "View",
        shortcut: "Ctrl+Alt+Plus",
    },
    Command {
        id: "interface-smaller",
        label: "Smaller Interface",
        category: "View",
        shortcut: "Ctrl+Alt+Minus",
    },
    Command {
        id: "interface-reset",
        label: "Default Interface Size",
        category: "View",
        shortcut: "Ctrl+Alt+0",
    },
    Command {
        id: "sidebar",
        label: "Show Sidebar",
        category: "View",
        shortcut: "F9",
    },
    Command {
        id: "preview",
        label: "Show Preview",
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
        id: "send-to",
        label: "Send To…",
        category: "File",
        shortcut: "Ctrl+Shift+S",
    },
    Command {
        id: "network",
        label: "Network",
        category: "Go",
        shortcut: "",
    },
    Command {
        id: "connect-server",
        label: "Connect to Server…",
        category: "Go",
        shortcut: "Ctrl+K",
    },
    Command {
        id: "receive-files",
        label: "Receive Files",
        category: "Go",
        shortcut: "",
    },
    Command {
        id: "operations",
        label: "File Operations",
        category: "View",
        shortcut: "",
    },
    Command {
        id: "settings",
        label: "Settings",
        category: "App",
        shortcut: "Ctrl+,",
    },
    Command {
        id: "shortcuts",
        label: "Keyboard Shortcuts",
        category: "App",
        shortcut: "F1",
    },
    Command {
        id: "palette",
        label: "Command Palette",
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
            | "open-with"
            | "move-to"
            | "open-terminal"
            | "scripts"
            | "pin"
            | "new-file"
            | "delete"
            | "compress"
            | "extract-here"
            | "extract-to"
            | "network"
            | "connect-server"
            | "receive-files"
            | "operations"
            | "settings"
            | "shortcuts"
    )
}

pub fn run_command(ui: &mut Ui, id: &str) {
    if ui.chooser.is_some() && browser_command(id) {
        return;
    }
    if TRASH_FIXED.contains(&id) && refused_in_trash(ui) {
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
        "rebuild-search-index" => {
            let root = ui
                .pane()
                .location
                .native_path()
                .map(Path::to_path_buf)
                .or_else(|| Location::home().native_path().map(Path::to_path_buf));
            ui.services.rebuild_search_index(root);
            toast(ui, "Rebuilding search index", None);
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
        "move-to" => start_move(ui),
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
        "scripts" => crate::palette::open_plugins(ui),
        "pin" => {
            if let Some(folder) = folder_to_pin(ui) {
                toggle_pin(ui, Location::local(folder));
            }
        }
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
        "undo" => step_history(ui, crate::services::HistoryDirection::Undo),
        "redo" => step_history(ui, crate::services::HistoryDirection::Redo),
        "send-to" => crate::nearby::open_send_picker_for_selection(ui),
        "network" => ui.navigate(Location::Network),
        "connect-server" => crate::nearby::open_connect_dialog(ui),
        "receive-files" => {
            if ui.nearby.receiver.is_none() && !ui.pane().location.is_network() {
                ui.navigate(Location::Network);
            }
            crate::nearby::toggle_receive(ui);
        }
        "operations" => ui.operations_open = true,
        "settings" => show_settings(ui, None),
        "shortcuts" => show_settings(ui, Some(crate::settings::SHORTCUTS_TAB)),
        "palette" => crate::palette::open(ui),
        "quit" if ui.chooser.is_some() => cancel_chooser(ui),
        "quit" => ui.services.push_command(crate::services::AppCommand::Quit),
        other => {
            let _ = crate::plugins::invoke_by_full_id(ui, other);
        }
    }
}

fn step_history(ui: &mut Ui, direction: crate::services::HistoryDirection) {
    if ui.services.working() {
        if ui.history_job.is_some() {
            ui.history_steps.push_back(direction);
        } else {
            toast(ui, "Wait for the running file operation to finish", None);
        }
        return;
    }
    match ui.services.submit_history(ui.id, direction) {
        Ok(Some(step)) => {
            if step.partial {
                toast(ui, "Files that replaced others stay put", None);
            }
            ui.history_job = Some(step.id);
            let pane = ui.pane_mut();
            pane.renamed.extend(
                step.renames
                    .into_iter()
                    .filter(|(from, _)| pane.entries.position(from).is_some())
                    .map(|(from, to)| Renamed::new(from, to)),
            );
            let label = match direction {
                crate::services::HistoryDirection::Undo => "Undo",
                crate::services::HistoryDirection::Redo => "Redo",
            };
            track_job(ui, step.id, label);
        }
        Ok(None) => ui.history_steps.clear(),
        Err(what) => {
            ui.history_steps.clear();
            toast(ui, &format!("{what} can’t be undone"), None);
        }
    }
}

pub fn history_done(ui: &mut Ui, id: u64, went_well: bool) {
    if ui.history_job != Some(id) {
        return;
    }
    ui.history_job = None;
    if !went_well {
        ui.history_steps.clear();
    } else if let Some(next) = ui.history_steps.pop_front() {
        step_history(ui, next);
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

pub fn choose_file_type(ui: &mut Ui, index: usize) {
    let Some(chooser) = ui.chooser.as_mut() else {
        return;
    };
    let request = &mut chooser.request;
    let Some(filter) = request.filters.get(index) else {
        return;
    };
    request.current_filter = Some(filter.clone());
    chooser.filter = std::sync::Arc::new(crate::state::ChooserFilter::new(
        Some(filter),
        request.directory,
    ));
    ui.pane_mut().clear_selection();
    ui.pane_mut().cursor = None;
    ui.start_listing();
}

pub fn accept_chooser(ui: &mut Ui) {
    finish_chooser(ui, None)
}

pub fn accept_chooser_tx(ui: &mut Ui, _tx: &mut Tx) {
    accept_chooser(ui);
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

enum Choice {
    NoFolder,
    MissingFolder,
    Unavailable,
    Nothing,
    Enter(PathBuf),
    Save(SavePlan),
    Send(Vec<String>),
}

struct Choosing {
    save: bool,
    directory: bool,
    multiple: bool,
    files: Vec<String>,
    name: String,
    filter: std::sync::Arc<crate::state::ChooserFilter>,
    current: Location,
    entries: std::sync::Arc<tally_core::listing::Entries>,
    selection: crate::selection::Selection,
    confirmed: Option<Vec<PathBuf>>,
}

impl Choosing {
    fn decide(self) -> Choice {
        let folder = self.current.native_path().map(Path::to_path_buf);
        let uri = |path: PathBuf| tally_core::location::file_uri(&path);
        if self.save {
            let mut selected = self.selection.iter().filter(|p| p.is_dir());
            let dir = match (selected.next(), selected.next()) {
                (Some(only), None) if !self.files.is_empty() => Some(only.clone()),
                _ => folder,
            };
            return match dir {
                Some(dir) if !dir.is_dir() => Choice::MissingFolder,
                Some(dir) => Choice::Save(plan_save(
                    &dir,
                    &self.files,
                    &self.name,
                    self.confirmed.as_deref(),
                )),
                None => Choice::NoFolder,
            };
        }
        let uris: Vec<String> = if self.directory {
            let limit = if self.multiple { usize::MAX } else { 1 };
            let folders = self.selection.iter().filter(|p| p.is_dir());
            let mut folders: Vec<_> = folders.take(limit).map(uri).collect();
            if folders.is_empty() && self.current.is_native() {
                folders.push(self.current.uri());
            }
            folders
        } else {
            let mut chosen = self.selection.iter();
            if let (Some(only), None) = (chosen.next(), chosen.next())
                && only.is_dir()
            {
                return Choice::Enter(only.clone());
            }
            let limit = if self.multiple { usize::MAX } else { 1 };
            let files = self.selection.iter().filter(|p| !p.is_dir());
            files.take(limit).map(uri).collect()
        };
        let available = |uri: &String| {
            tally_core::location::uri_to_path(uri).is_some_and(|path| {
                path.exists()
                    && (self.directory
                        || self
                            .entries
                            .find(&path)
                            .is_some_and(|entry| self.filter.allows(entry)))
            })
        };
        if !uris.iter().all(available) {
            Choice::Unavailable
        } else if uris.is_empty() {
            Choice::Nothing
        } else {
            Choice::Send(uris)
        }
    }
}

pub fn finish_chooser(ui: &mut Ui, confirmed: Option<&[PathBuf]>) {
    let Some(chooser) = &ui.chooser else {
        return;
    };
    let pane = ui.pane();
    let current = pane.location.clone();
    if !ui.offers(&current) {
        toast(ui, NOT_OFFERED, None);
        return;
    }
    let choosing = Choosing {
        save: chooser.request.save,
        directory: chooser.request.directory,
        multiple: chooser.request.multiple,
        files: chooser.request.files.clone(),
        name: chooser.name.text.clone(),
        filter: chooser.filter.clone(),
        current,
        entries: pane.entries.clone(),
        selection: pane.selection.clone(),
        confirmed: confirmed.map(<[PathBuf]>::to_vec),
    };
    ui.services.offload(
        ui.id,
        move || choosing.decide(),
        |ui, tx, choice| {
            conclude_chooser(ui, choice);
            focus_chooser_name(ui, tx);
        },
    );
}

fn conclude_chooser(ui: &mut Ui, choice: Choice) {
    let Some(chooser) = ui.chooser.as_mut() else {
        return;
    };
    match choice {
        Choice::MissingFolder => toast(ui, "This folder does not exist", None),
        Choice::NoFolder => toast(ui, NOT_OFFERED, None),
        Choice::Unavailable => toast(ui, "Choose an available file", None),
        Choice::Nothing => toast(ui, "Choose a file", None),
        Choice::Enter(folder) => ui.navigate(Location::local(folder)),
        Choice::Send(uris) => send_chooser(ui, uris),
        Choice::Save(plan) => match chooser.follow(plan) {
            crate::state::SaveStep::Stay => {}
            crate::state::SaveStep::Refuse(name, error) => toast(
                ui,
                &format!("Can’t save “{name}” here"),
                Some(error.message().into()),
            ),
            crate::state::SaveStep::Confirm(paths) => {
                ui.dialog = Some(Dialog::ReplaceSave(paths));
            }
            crate::state::SaveStep::Accept(paths) => {
                let uris = paths
                    .iter()
                    .map(|p| tally_core::location::file_uri(p))
                    .collect();
                send_chooser(ui, uris);
            }
        },
    }
}

fn send_chooser(ui: &mut Ui, uris: Vec<String>) {
    let Some(chooser) = ui.chooser.take() else {
        return;
    };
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
        && !s
            .services
            .config()
            .appearance
            .collapsed_sections
            .contains(*key)
    {
        return;
    }
    let current = s.spring.as_ref().map(|(t, _)| t);
    if over {
        if current != Some(&target) {
            if let SpringTarget::Folder(path, _) = &target {
                let path = path.clone();
                s.services.background(move || {
                    DEVICE.learn(&path);
                });
            }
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
            if let crate::state::DropSite::Pane(id) = site {
                let Some(index) = s.tab().panes.iter().position(|pane| pane.id == id) else {
                    return true;
                };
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
            s.services.update_config(move |c| {
                c.appearance.collapsed_sections.remove(id);
            });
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
        WRITABLE.learn(folder);
        let note = folder.join("note.txt");
        let mut ui = Ui::new(Some(Location::local(folder.to_path_buf())), None);
        let pane = ui.pane_mut();
        let entries = vec![tally_core::Entry::from_path(&note, false)];
        pane.entries = std::sync::Arc::new(entries.into());
        pane.cursor = Some(note);
        ui
    }

    fn click_background_menu(folder: &Path, label: &str) -> Ui {
        let mut ui = folder_ui(folder);
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        ui.context_menu = Some(ContextMenuState {
            tailnet: None,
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
            .find(|e| e.role == "menuitem" && e.label.as_deref() == Some(label))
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
            .find(|e| e.label.as_deref() == Some("New Folder"))
            .expect("toolbar has a New Folder button")
            .focusable
    }

    #[test]
    fn a_plain_drag_follows_the_setting_and_held_keys_decide() {
        use rune::DragOperation::{Copy, Link, Move};
        let plain = Mods::default();
        let ctrl = Mods {
            ctrl: true,
            ..plain
        };
        let shift = Mods {
            shift: true,
            ..plain
        };
        let both = Mods {
            ctrl: true,
            shift: true,
            ..plain
        };
        for usual in [Some(Copy), Some(Move), None] {
            assert_eq!(asked_operation(plain, Some(Move), usual), None);
            assert_eq!(asked_operation(ctrl, Some(Move), usual), Some(Copy));
            assert_eq!(asked_operation(shift, Some(Move), usual), Some(Move));
            assert_eq!(asked_operation(both, Some(Move), usual), Some(Link));
        }
        assert_eq!(asked_operation(plain, Some(Copy), Some(Move)), Some(Copy));
        assert_eq!(asked_operation(plain, Some(Copy), None), None);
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
            place_files(&mut ui, folder.clone(), std::slice::from_ref(&loose), None);
            let mut rt = rune::Runtime::new(
                ui,
                crate::view::view,
                (1280.0, 800.0),
                rune::Env::new(true, 1.0),
            );
            rt.poll = Some(crate::runtime::poll);
            crate::patience::wait_shown("the drop", || {
                rt.frame(0.0);
                rt.state.services.quiet(rt.state.id)
            });
            assert_eq!(rt.state.jobs.is_empty(), !writable, "drop into {folder:?}");

            for label in ["New Folder", "New File"] {
                let ui = click_background_menu(folder, label);
                assert_eq!(ui.inline_edit.is_some(), writable, "{label} in {folder:?}");
            }
            assert_eq!(toolbar_new_folder_enabled(folder), writable, "{folder:?}");
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_drop_waits_for_the_first_gio_permission_reply() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let dest = PathBuf::from(tally_core::location::file_uri(&locked));
        let files = [root.path().join("source")];
        let ui = Ui::new(None, None);
        assert!(!drop_allowed(&ui, &dest, &files));
        crate::patience::wait_shown("folder permissions", || WRITABLE.get(&dest).is_some());
        assert!(!drop_allowed(&ui, &dest, &files));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        WRITABLE.learn(&dest);
        assert!(drop_allowed(&ui, &dest, &files));
    }

    #[test]
    fn a_read_only_folder_background_refuses_drops_and_says_why() {
        use std::os::unix::fs::PermissionsExt;

        use crate::keys::tests::Fixture;

        let mut f = Fixture::new(&["note.txt"]);
        let locked = f.dir.path().to_path_buf();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let loose = outside.path().join("loose.txt");
        std::fs::write(&loose, "x").unwrap();
        if std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&loose).unwrap()) == 0 {
            return;
        }
        WRITABLE.learn(&locked);
        f.set(|s| {
            s.preview_open = false;
            s.sidebar_open = false;
        });
        f.frame();
        let key = format!("{}-scroll", f.rt.state.pane().scroll_key_for());
        let [x, y, w, h] =
            f.rt.elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key.as_str()))
                .expect("the folder scroll area")
                .rect;
        let at = (x + w / 2.0, y + h - 24.0);
        f.rt.drag_files(vec![loose.clone()], Some(at));
        f.frame();
        assert_eq!(
            f.rt.drop_feedback()
                .and_then(|feedback| feedback.operation()),
            None
        );
        assert!(f.rt.state.spring.is_none());
        f.rt.drop_files(vec![loose], Some(at));
        f.frame();
        assert!(!locked.join("loose.txt").exists());
        assert!(f.rt.state.jobs.is_empty());
        let toasts = f.rt.state.toasts.entries();
        assert!(
            toasts
                .iter()
                .any(|toast| toast.options.title == "You can’t add files to this folder"),
            "{:?}",
            toasts
                .iter()
                .map(|toast| &toast.options.title)
                .collect::<Vec<_>>()
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_read_only_folder_row_refuses_drops_without_a_drop_highlight() {
        use std::os::unix::fs::PermissionsExt;

        use crate::keys::tests::{Fixture, until};

        let mut f = Fixture::new(&[]);
        let locked = f.path("Locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("note.txt"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let loose = outside.path().join("loose.txt");
        std::fs::write(&loose, "x").unwrap();
        if std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&loose).unwrap()) == 0 {
            return;
        }
        WRITABLE.learn(&locked);
        f.set(crate::actions::refresh);
        until(&mut f, |s| {
            s.pane().entry(&locked).is_some() && !s.pane().loading
        });
        f.frame();
        let [x, y, w, h] = f
            .rt
            .elements()
            .into_iter()
            .find(|element| element.role == "option" && element.label.as_deref() == Some("Locked"))
            .expect("the locked folder row")
            .rect;
        let at = (x + w / 2.0, y + h / 2.0);
        f.rt.drag_files(vec![loose.clone()], Some(at));
        f.frame();
        assert_eq!(
            f.rt.drop_feedback()
                .and_then(|feedback| feedback.operation()),
            None
        );
        assert!(
            f.rt.state.spring.is_none(),
            "the read-only folder was highlighted as a drop target"
        );
        f.rt.drop_files(vec![loose], Some(at));
        f.frame();
        assert!(!locked.join("loose.txt").exists());
        assert!(f.rt.state.jobs.is_empty());
        let toasts = f.rt.state.toasts.entries();
        assert!(
            toasts
                .iter()
                .any(|toast| toast.options.title == "You can’t add files to this folder"),
            "{:?}",
            toasts
                .iter()
                .map(|toast| &toast.options.title)
                .collect::<Vec<_>>()
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn every_pane_on_a_network_folder_is_listed_again_after_work_there() {
        let folder =
            |name: &str| Location::from_input(&format!("sftp://host.invalid/{name}"), None);
        for (created, started_in) in [(Some("d/new"), None), (None, Some("d"))] {
            let mut ui = Ui::new(Some(folder("elsewhere")), None);
            ui.add_tab(folder("d"));
            ui.add_tab(folder("other"));
            for pane in ui.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
                pane.loading = false;
            }
            let report = OpReport {
                created: created
                    .map(|name| PathBuf::from(format!("sftp://host.invalid/{name}")))
                    .into_iter()
                    .collect(),
                ..OpReport::default()
            };
            refresh_around(&mut ui, &report, started_in.map(folder).as_ref());
            let listing: Vec<bool> = ui
                .tabs
                .iter()
                .map(|tab| tab.active_pane().loading)
                .collect();
            assert_eq!(listing, [false, true, false]);
        }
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
    fn batch_rename_changes_only_what_matches() {
        let path = |name: &[u8]| Path::new("/f").join(OsStr::from_bytes(name));
        let names = [
            &b"oq \xff\xfe bad.txt"[..],
            b"kept \xff",
            b" spaced ",
            b"oq.txt",
        ];
        let pairs = renamed_pairs(names.into_iter().map(path), true, |stem| {
            stem.replace("oq", "zzz")
        })
        .unwrap();
        assert_eq!(
            pairs,
            [
                (path(names[0]), path(b"zzz \xff\xfe bad.txt")),
                (path(names[3]), path(b"zzz.txt")),
            ]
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

    fn send_to_expected(ui: &Ui) -> bool {
        ui.chooser.is_none()
            && ui.pane().location.native_path().is_some()
            && !selected_paths(ui).is_empty()
    }

    fn test_chooser() -> crate::state::ChooserState {
        let (reply, _rx) = crossbeam_channel::bounded(1);
        crate::state::ChooserState {
            filter: std::sync::Arc::new(crate::state::ChooserFilter::default()),
            open_select: None,
            request: crate::services::PortalRequest {
                id: 1,
                save: false,
                multiple: false,
                directory: false,
                title: "Pick".into(),
                current_folder: None,
                current_name: None,
                filters: Vec::new(),
                current_filter: None,
                choices: Vec::new(),
                accept_label: None,
                parent_window: None,
                files: Vec::new(),
                show_hidden: None,
                modal: false,
            },
            reply,
            name: TextEdit::new(""),
            name_error: None,
        }
    }

    #[test]
    fn send_to_allowed_matches_selected_paths_across_states() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ui = folder_ui(tmp.path());
        assert!(!command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));

        let entries: Vec<tally_core::Entry> = (0..50_000)
            .map(|i| tally_core::Entry::from_path(tmp.path().join(format!("f_{i}.txt")), false))
            .collect();
        let entries = std::sync::Arc::new(tally_core::listing::Entries::from(entries));
        let mut one = crate::selection::Selection::on(&entries);
        one.mark(0);
        ui.pane_mut().entries = entries.clone();
        ui.pane_mut().selection = one;
        assert!(command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));

        let mut many = crate::selection::Selection::on(&entries);
        for i in 0..50_000 {
            many.mark(i);
        }
        ui.pane_mut().selection = many;
        assert!(command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));

        let mut loose = crate::selection::Selection::on(&entries);
        loose.insert(tmp.path().join("outside.txt"));
        ui.pane_mut().selection = loose;
        assert!(command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));

        ui.pane_mut().search = Some(crate::state::SearchView {
            sort: None,
            capped: false,
            scanned: 0,
            done: true,
            generation: 1,
            loading: false,
            interrupted: false,
            kept: None,
        });
        assert!(command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));
        ui.pane_mut().selection.clear();
        assert!(!command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));

        ui.pane_mut().selection.insert(tmp.path().join("f_0.txt"));
        ui.pane_mut().search = None;
        ui.chooser = Some(test_chooser());
        assert!(!command_allowed(&ui, "send-to"));
        assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));
        ui.chooser = None;

        let remote = Location::Remote {
            uri: "sftp://host/dir".into(),
            label: "host".into(),
        };
        let archive = Location::Archive(ArchiveLocation {
            source: tmp.path().join("a.zip"),
            inner: Vec::new(),
        });
        for location in [remote, archive, Location::Trash] {
            ui.pane_mut().location = location;
            assert!(!command_allowed(&ui, "send-to"));
            assert_eq!(command_allowed(&ui, "send-to"), send_to_expected(&ui));
        }
    }
}
