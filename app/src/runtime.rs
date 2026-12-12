use std::path::PathBuf;
use std::time::Duration;

use rune::{Tx, Waker};
use serde_json::Value;
use tally_core::location::Location;

use crate::actions;
use crate::services::{AppCommand, OpEvent, PortalRequest, PortalResponse};
use crate::state::{ChooserState, Dialog, Pane, StatusNote, Ui};

pub const STATUS_NOTE_TTL: Duration = Duration::from_secs(4);

pub fn setup(s: &mut Ui, waker: Waker) {
    s.services.attach(s.id, waker.clone());
    s.update_window_info();
    s.services.registry.focus(s.id);
    if s.services.config().advanced.ipc {
        crate::ipc::start(s.services.clone());
    }
    crate::portal::start(s.services.clone());
    s.services.refresh_places(s.id);
    actions::ensure_folder_tree(s);
    if let Some(home) = dirs::home_dir() {
        s.services.prewarm_palette_index(home);
    }
}

pub fn poll(s: &mut Ui, now: f64, tx: &mut Tx) -> bool {
    let mut changed = s.services.take_dirty(s.id);
    if s.window_size != s.last_frame_size {
        s.last_frame_size = s.window_size;
        changed = true;
    }
    let scale = crate::view::ui_scale();
    if scale != s.scale_seen {
        if scale > crate::view::MAGNIFIED_SCALE && s.scale_seen <= crate::view::MAGNIFIED_SCALE {
            s.preview_open = false;
        }
        s.scale_seen = scale;
        changed = true;
    }
    let events = s.services.drain(s.id);
    for event in events {
        changed = true;
        handle_event(s, event, tx);
    }
    let commands = s.services.take_commands_for(s.id);
    for command in commands {
        changed = true;
        handle_command(s, command, tx);
    }
    if let Some(glance) = &mut s.glance
        && glance.zoom.gliding()
    {
        glance.zoom.poll(now, tx);
        changed = true;
    }
    if s.toasts
        .iter()
        .any(|t| t.created.elapsed() > Duration::from_secs(5))
    {
        s.toasts
            .retain(|t| t.created.elapsed() <= Duration::from_secs(5));
        changed = true;
    }
    if let Some(edit) = &s.location_edit {
        if s.location_suggest_query.as_deref() != Some(edit.text.as_str()) {
            let text = edit.text.clone();
            let (suggestions, first) = path_suggestions(&text);
            s.location_suggest_query = Some(text);
            if suggestions != s.location_suggestions {
                s.location_suggestions = suggestions;
                s.location_suggestion = first;
                changed = true;
            }
        }
    } else {
        s.location_suggest_query = None;
        if !s.location_suggestions.is_empty() {
            s.location_suggestions.clear();
            s.location_suggestion = None;
        }
    }
    changed |= actions::spring_poll(s, tx);
    changed |= actions::miller_poll(s, tx);
    changed |= crate::settings::poll(s, tx);
    if let Some(note) = &s.status_note {
        let age = note.created.elapsed();
        if age >= STATUS_NOTE_TTL {
            s.status_note = None;
            changed = true;
        } else {
            tx.wake_after(STATUS_NOTE_TTL - age);
        }
    }
    if let Some(selected) = s.pending_select.clone()
        && s.pane().entries.iter().any(|e| e.path == selected)
    {
        s.pane_mut().select_only(selected);
        s.pending_select = None;
        changed = true;
    }
    if changed {
        s.update_window_info();
        if s.chooser.is_some() {
            let title = s
                .chooser
                .as_ref()
                .map(|c| c.request.title.clone())
                .unwrap_or_else(|| "Tally".into());
            tx.set_title(format!("{title} - Tally"));
        } else if let Some(title) = &s.title_override {
            tx.set_title(title.clone());
        } else if s.services.config().general.show_folder_in_title {
            tx.set_title(format!("{} - Tally", s.pane().location.title()));
        }
    }
    changed
}

fn handle_event(s: &mut Ui, event: crate::services::Event, tx: &mut Tx) {
    match event {
        crate::services::Event::Listed {
            pane,
            generation,
            listing,
        } => {
            let config = s.services.config();
            let found = s
                .find_pane(pane)
                .is_some_and(|p| p.generation == generation);
            if found {
                if let Some(p) = s.find_pane_mut(pane) {
                    p.apply_listing(listing, &config);
                }
                if let Some(p) = s.find_pane(pane)
                    && let (Location::Archive(a), Some(error)) = (&p.location, &p.error)
                    && s.dialog.is_none()
                    && error.to_ascii_lowercase().contains("password")
                {
                    s.dialog = Some(Dialog::Password {
                        action: crate::state::PendingArchive::Browse {
                            pane: p.id,
                            source: a.source.clone(),
                        },
                        edit: rune::TextEdit::new(""),
                    });
                }
                if s.find_pane(pane).is_some_and(|p| {
                    matches!(
                        p.sort.key,
                        tally_core::entry::SortKey::Size | tally_core::entry::SortKey::Items
                    )
                }) {
                    actions::ensure_sizes(s);
                }
            } else if s.find_pane(pane).is_none() {
                for tab in &mut s.tabs {
                    for owner in &mut tab.panes {
                        if owner.miller.iter().any(|c| c.id == pane) {
                            owner.miller_listed(pane, listing.entries);
                            return;
                        }
                    }
                }
            }
        }
        crate::services::Event::PaletteSearch { generation, event } => {
            let near = s
                .pane()
                .location
                .native_path()
                .map(|path| path.to_path_buf());
            if let Some(palette) = s.palette.as_mut()
                && palette.generation == generation
            {
                match event {
                    tally_core::search::SearchEvent::Batch(mut entries) => {
                        palette.files.append(&mut entries);
                        crate::palette::sort_files(&mut palette.files, near.as_deref());
                        palette.files.truncate(crate::palette::STREAM_LIMIT);
                    }
                    tally_core::search::SearchEvent::Done { .. } => {
                        palette.files_done = true;
                        palette.files_loading = false;
                    }
                    tally_core::search::SearchEvent::Failed(_) => {
                        palette.files_done = true;
                        palette.files_loading = false;
                    }
                    tally_core::search::SearchEvent::Progress { .. } => {}
                }
            }
        }
        crate::services::Event::Search {
            pane,
            generation,
            event,
        } => {
            let mut failed = None;
            if let Some(p) = s.find_pane_mut(pane)
                && p.search
                    .as_ref()
                    .is_some_and(|search| search.generation == generation)
            {
                let mut sync = false;
                if let Some(search) = &mut p.search {
                    match event {
                        tally_core::search::SearchEvent::Batch(mut entries) => {
                            search.results.append(&mut entries);
                            tally_core::search::sort_hits(&mut search.results);
                            sync = true;
                        }
                        tally_core::search::SearchEvent::Progress { scanned } => {
                            search.scanned = scanned
                        }
                        tally_core::search::SearchEvent::Done { scanned, .. } => {
                            search.scanned = scanned;
                            search.done = true;
                            search.loading = false;
                        }
                        tally_core::search::SearchEvent::Failed(e) => {
                            search.done = true;
                            search.loading = false;
                            failed = Some(e);
                        }
                    }
                }
                if sync {
                    if let Some(search) = p.search.as_ref() {
                        p.entries = search.results.clone();
                    }
                    p.rebuild_rows();
                    let missing = p
                        .cursor
                        .as_ref()
                        .is_none_or(|cursor| !p.entries.iter().any(|entry| &entry.path == cursor));
                    if missing {
                        let first = p.visible_entries().next().map(|entry| entry.path.clone());
                        p.cursor = first.clone();
                        p.anchor = first.clone();
                        p.selection = first.into_iter().collect();
                    }
                }
            }
            if let Some(e) = failed {
                actions::toast(s, "Search failed", Some(e));
            }
        }
        crate::services::Event::Thumbnail {
            path,
            large,
            result,
        } => {
            match &result {
                Ok(Some(cached)) => {
                    let natural = if large { 512.0 } else { 256.0 };
                    let image = s.services.images().file(cached, natural, 2.0);
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane.entries.iter().any(|e| e.path == path) {
                                pane.thumbnails.insert(path.clone(), Some(image.clone()));
                            }
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane.entries.iter().any(|e| e.path == path) {
                                pane.thumbnails.insert(path.clone(), None);
                            }
                        }
                    }
                }
            }
            if s.glance.as_ref().is_some_and(|g| g.entry.path == path) {
                crate::glance::on_thumbnail(s, &path, &result);
            }
        }
        crate::services::Event::Text { path, result } => {
            crate::glance::on_text(s, &path, result);
        }
        crate::services::Event::Picture { path, result } => {
            crate::glance::on_picture(s, &path, result);
        }
        crate::services::Event::Media { path, info } => {
            if let Some(Dialog::Properties { entry, info: slot }) = &mut s.dialog
                && entry.path == path
            {
                *slot = Some(info);
            }
        }
        crate::services::Event::Member { result } => actions::open_extracted(s, result),
        crate::services::Event::Places {
            drives,
            remote,
            bookmarks,
        } => {
            s.drives = drives;
            s.remote_mounts = remote;
            s.bookmarks = bookmarks;
            s.user_dirs = tally_core::xdg::UserDirs::load();
        }
        crate::services::Event::FolderSize { path, size, items } => {
            for tab in &mut s.tabs {
                for pane in &mut tab.panes {
                    pane.folder_sizes.insert(path.clone(), (size, items));
                    for entry in &mut pane.entries {
                        if entry.path == path {
                            entry.folder_size = size;
                            entry.folder_items = items;
                        }
                    }
                    if pane.sort.key == tally_core::entry::SortKey::Size
                        || pane.sort.key == tally_core::entry::SortKey::Items
                    {
                        pane.rebuild_rows();
                    }
                }
            }
        }
        crate::services::Event::Op { id, event } => match event {
            OpEvent::Progress(progress) => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.progress = progress;
                }
            }
            OpEvent::Conflict { conflict, reply } => {
                if let Some(choice) = s.conflict_default {
                    let _ = reply.send(choice);
                } else {
                    let apply = false;
                    s.conflicts
                        .push((id, conflict.clone(), reply.clone(), apply));
                    if s.dialog.is_none() {
                        s.dialog = Some(Dialog::Conflict {
                            conflict,
                            apply_to_all: false,
                        });
                    }
                }
            }
            OpEvent::Password {
                archive,
                members,
                dest,
            } => {
                if s.dialog.is_none() {
                    s.dialog = Some(Dialog::Password {
                        action: crate::state::PendingArchive::Extract {
                            archive,
                            members,
                            dest,
                        },
                        edit: rune::TextEdit::new(""),
                    });
                }
            }
            OpEvent::Done { report, .. } => {
                let failed = !report.failed.is_empty();
                let message = if failed {
                    report
                        .failed
                        .first()
                        .map(|(p, e)| format!("{}: {e}", p.display()))
                } else {
                    None
                };
                s.conflict_default = None;
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.report = Some(report.clone());
                    job.running = false;
                    job.paused = false;
                }
                if failed {
                    actions::toast(s, "Some items could not be changed", message);
                }
                if let Some(first) = report.trashed.first() {
                    let text = match report.trashed.len() {
                        1 => format!(
                            "Moved “{}” to Trash",
                            first
                                .original_path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        ),
                        n => format!("Moved {n} items to Trash"),
                    };
                    s.status_note = Some(StatusNote {
                        text,
                        created: std::time::Instant::now(),
                        reveal: Some(first.trashed_path.clone()),
                    });
                    tx.wake_after(STATUS_NOTE_TTL);
                }
                actions::refresh(s);
            }
        },
    }
    let _ = tx;
}

fn handle_command(s: &mut Ui, command: AppCommand, tx: &mut Tx) {
    match command {
        AppCommand::OpenWindow { def, reply } => {
            let id = s.services.registry.next_id();
            let mut state = Ui::new(None, None);
            state.apply_def(def);
            state.update_window_info();
            let key = format!("tally-window-{id}");
            let _ = rune::open_window(crate::windows::window_spec(key, state));
            if let Some(reply) = reply {
                let _ = reply.send(Ok(id));
            }
        }
        AppCommand::SetWindow { window, def, reply } => {
            if window == s.id {
                s.apply_def(def);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
        }
        AppCommand::Action {
            window,
            action,
            args,
            reply,
        } => {
            let target = window
                .or_else(|| s.services.registry.focused())
                .unwrap_or(s.id);
            if target == s.id {
                let result = run_remote_action(s, &action, &args, tx);
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
        }
        AppCommand::Chooser { request, reply } => {
            begin_chooser(s, request, reply);
        }
        AppCommand::Focus { window } => {
            if window.is_none() || window == Some(s.id) {
                s.services.registry.focus(s.id);
                s.update_window_info();
            }
        }
        AppCommand::Quit => {
            tally_core::archive::cleanup_temp();
            tx.quit()
        }
    }
}

fn run_remote_action(s: &mut Ui, action: &str, args: &Value, tx: &mut Tx) -> Result<Value, String> {
    match action {
        "navigate" | "open-location" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing path")?;
            let location = Location::from_input(path, s.pane().location.native_path());
            s.navigate(location);
            Ok(serde_json::json!({ "location": s.pane().location.display_path() }))
        }
        "select" => {
            let paths: Vec<String> = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .or_else(|| args.as_str().map(|s| vec![s.to_owned()]))
                .unwrap_or_default();
            let pane = s.pane_mut();
            pane.selection = paths.iter().map(PathBuf::from).collect();
            pane.cursor = paths.first().map(PathBuf::from);
            pane.anchor = pane.cursor.clone();
            s.update_window_info();
            Ok(serde_json::json!({ "selected": paths.len() }))
        }
        "open" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing path")?;
            actions::open_entry(s, PathBuf::from(path), Default::default());
            Ok(Value::Null)
        }
        "refresh" => {
            actions::refresh(s);
            Ok(Value::Null)
        }
        "trash" => {
            let paths = action_paths(args);
            if paths.is_empty() {
                return Err("missing paths".into());
            }
            let id = s
                .services
                .submit_operation(s.id, crate::services::Operation::Trash { paths });
            Ok(serde_json::json!({ "operation": id }))
        }
        "copy" | "move" => {
            let paths = action_paths(args);
            let dest = args
                .get("dest")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .ok_or("missing dest")?;
            if paths.is_empty() {
                return Err("missing paths".into());
            }
            let op = if action == "copy" {
                crate::services::Operation::Copy { paths, dest }
            } else {
                crate::services::Operation::Move { paths, dest }
            };
            let id = s.services.submit_operation(s.id, op);
            Ok(serde_json::json!({ "operation": id }))
        }
        "new-folder" | "new-file" => {
            let parent = args
                .get("parent")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    s.pane()
                        .location
                        .native_path()
                        .unwrap_or(std::path::Path::new("/"))
                        .to_path_buf()
                });
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("New Folder")
                .to_string();
            let op = if action == "new-folder" {
                crate::services::Operation::CreateDir { parent, name }
            } else {
                crate::services::Operation::CreateFile {
                    parent,
                    name,
                    contents: Vec::new(),
                }
            };
            let id = s.services.submit_operation(s.id, op);
            Ok(serde_json::json!({ "operation": id }))
        }
        "rename" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .ok_or("missing path")?;
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("missing name")?
                .to_string();
            let id = s
                .services
                .submit_operation(s.id, crate::services::Operation::Rename { path, name });
            Ok(serde_json::json!({ "operation": id }))
        }
        "toast" => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Something went wrong");
            let detail = args
                .get("detail")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            actions::toast(s, title, detail);
            Ok(Value::Null)
        }
        "resolve-conflict" => {
            let choice = args
                .get("choice")
                .and_then(|v| v.as_str())
                .unwrap_or("keep-both");
            let choice = match choice {
                "replace" => tally_core::operations::ConflictChoice::Replace,
                "skip" => tally_core::operations::ConflictChoice::Skip,
                "merge" => tally_core::operations::ConflictChoice::Merge,
                _ => tally_core::operations::ConflictChoice::KeepBoth,
            };
            actions::resolve_conflict(s, choice);
            Ok(Value::Null)
        }
        "properties" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing path")?;
            actions::open_properties(s, PathBuf::from(path));
            Ok(Value::Null)
        }
        "set-view" => {
            let view = args
                .get("view")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing view")?;
            let view = tally_core::agent::parse_view(view).ok_or("unknown view")?;
            actions::set_view(s, view);
            Ok(Value::Null)
        }
        "sort" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing key")?;
            let key = tally_core::agent::parse_sort(key).ok_or("unknown sort key")?;
            actions::sort_by(s, key);
            Ok(Value::Null)
        }
        "group" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing key")?;
            let key = tally_core::agent::parse_group(key).ok_or("unknown group")?;
            actions::set_group(s, key);
            Ok(Value::Null)
        }
        "press" => {
            let name = args
                .get("action")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .ok_or("missing action")?;
            actions::run_command(s, name);
            Ok(Value::Null)
        }
        "copy-text" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .or_else(|| args.as_str())
                .unwrap_or_default()
                .to_string();
            tx.copy(text.clone());
            Ok(serde_json::json!({ "copied": text }))
        }
        "describe" => Ok(serde_json::to_value(&s.window_def).map_err(|e| e.to_string())?),
        _ => {
            actions::run_command(s, action);
            Ok(Value::Null)
        }
    }
}

fn begin_chooser(
    s: &mut Ui,
    request: PortalRequest,
    reply: crossbeam_channel::Sender<PortalResponse>,
) {
    let config = s.services.config();
    let start = request
        .current_folder
        .as_deref()
        .map(|p| Location::from_input(p, None))
        .or_else(|| {
            s.services
                .state
                .lock()
                .last_chooser_folder
                .as_deref()
                .map(|p| Location::from_input(p, None))
        })
        .unwrap_or_else(Location::home);
    let id = s.services.registry.next_id() * 16 + 31;
    let mut pane = Pane::new(id, start, &config);
    pane.view = config.chooser.view_mode;
    pane.sort.key = config.chooser.sort_by;
    pane.sort.descending = config.chooser.sort_descending;
    pane.show_hidden = config.chooser.show_hidden;
    let mut name = rune::TextEdit::new(request.current_name.clone().unwrap_or_default());
    name.focused = true;
    s.services.start_listing(
        s.id,
        pane.id,
        pane.generation,
        pane.location.clone(),
        pane.show_hidden,
        config.views.show_backups,
        true,
        None,
    );
    let old_active = s.active_tab;
    let old_tabs = std::mem::replace(&mut s.tabs, vec![crate::state::Tab::new(pane)]);
    s.active_tab = 0;
    s.chooser_saved_tabs = Some((old_tabs, old_active));
    s.chooser = Some(ChooserState {
        request,
        reply,
        name,
    });
    s.chooser_mode = true;
}

pub fn path_suggestions(input: &str) -> (Vec<String>, Option<String>) {
    let expanded = if let Some(rest) = input.strip_prefix("~/") {
        dirs::home_dir()
            .map(|h| h.join(rest).to_string_lossy().into_owned())
            .unwrap_or_else(|| input.to_string())
    } else {
        input.to_string()
    };
    let path = std::path::Path::new(&expanded);
    let (parent, prefix) = if input.ends_with('/') {
        (path.to_path_buf(), String::new())
    } else {
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                (parent.to_path_buf(), name.to_string_lossy().into_owned())
            }
            _ => return (Vec::new(), None),
        }
    };
    let Ok(read) = std::fs::read_dir(&parent) else {
        return (Vec::new(), None);
    };
    let prefix_lower = prefix.to_lowercase();
    let mut out: Vec<String> = read
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.to_lowercase().starts_with(&prefix_lower)
                || (name.starts_with('.') && !prefix.starts_with('.'))
            {
                return None;
            }
            if !entry.path().is_dir() {
                return None;
            }
            Some(format!("{}/", entry.path().display()))
        })
        .take(8)
        .collect();
    out.sort();
    let first = out.first().cloned();
    (out, first)
}

fn action_paths(args: &Value) -> Vec<PathBuf> {
    args.get("paths")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(PathBuf::from)
                .collect()
        })
        .or_else(|| {
            args.get("path")
                .and_then(|v| v.as_str())
                .map(|p| vec![PathBuf::from(p)])
        })
        .or_else(|| args.as_str().map(|p| vec![PathBuf::from(p)]))
        .unwrap_or_default()
}
