use std::path::PathBuf;
use std::time::Duration;

use rune::{Tx, Waker};
use serde_json::Value;
use tally_core::location::Location;

use crate::actions;
use crate::services::{AppCommand, OpEvent, PortalRequest, PortalResponse};
use crate::state::{Dialog, StatusNote, Ui};

pub const STATUS_NOTE_TTL: Duration = Duration::from_secs(4);
const CHOOSER_START_POLL: Duration = Duration::from_millis(100);
const CHOOSER_START_POLLS: usize = 100;

pub fn setup(s: &mut Ui, waker: Waker) {
    s.services.attach(s.id, waker.clone());
    match crate::watch::Changes::new(waker) {
        Ok(watcher) => s.changes = Some(watcher),
        Err(e) => {
            actions::error_with_location(s, "Could not watch folders", e.to_string(), Some("Watch"))
        }
    }
    s.update_window_info();
    if s.chooser_request.is_none() {
        s.services.registry.focus(s.id);
    }
    if s.services.config().advanced.ipc {
        crate::ipc::start(s.services.clone());
    }
    crate::portal::start(s.services.clone());
    s.services.dispatch_volumes();
    s.services.refresh_places();
    if s.chooser_request.is_none() {
        actions::ensure_folder_tree(s);
        if let Some(home) = dirs::home_dir() {
            s.services.prewarm_palette_index(home);
        }
    }
}

pub fn poll(s: &mut Ui, now: f64, tx: &mut Tx) -> bool {
    let shown = match &s.dialog {
        Some(Dialog::RemoteAuth { id, .. }) => Some(*id),
        _ => None,
    };
    crate::auth::reconcile(s.id, shown);
    s.services.dispatch_volumes();
    let mut changed = s.services.take_dirty(s.id);
    if s.window_size != s.last_frame_size {
        s.last_frame_size = s.window_size;
        changed = true;
    }
    let config = s.services.config();
    if config.thumbnails != s.thumbnail_settings {
        s.thumbnail_settings = config.thumbnails.clone();
        for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
            pane.thumbnails.clear();
        }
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
    let mut sizes = std::collections::HashMap::new();
    for event in events {
        changed = true;
        handle_event(s, event, tx, &mut sizes);
    }
    if !sizes.is_empty() {
        for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
            let mut updated = false;
            for entry in &mut pane.entries {
                if let Some(&counts) = sizes.get(&entry.path) {
                    pane.folder_sizes.insert(entry.path.clone(), counts);
                    (entry.folder_size, entry.folder_items) = counts;
                    updated = true;
                }
            }
            if updated
                && matches!(
                    pane.sort.key,
                    tally_core::entry::SortKey::Size | tally_core::entry::SortKey::Items
                )
            {
                pane.rebuild_rows();
            }
        }
    }
    let commands = s.services.take_commands_for(s.id);
    for command in commands {
        changed = true;
        handle_command(s, command, tx);
    }
    if let Some(request) = s.chooser_request
        && s.chooser.is_none()
    {
        s.remember_chooser_folder();
        s.services.release_chooser(request);
        tx.close_window();
        return false;
    }
    if let Some(glance) = &mut s.glance
        && glance.zoom.gliding()
    {
        glance.zoom.poll(now, tx);
        changed = true;
    }
    if let Some(Dialog::ErrorDetails { copy_state, .. }) = &mut s.dialog {
        changed |= copy_state.poll(now);
    }
    if let Some(due) = s.toasts.next_due() {
        let clock = s.toast_clock.elapsed().as_secs_f64();
        if due <= clock {
            let _ = s.toasts.step(rune_kit::ToastEvent::Tick { now: clock });
            changed = true;
        }
        if let Some(next) = s.toasts.next_due() {
            tx.wake_after(Duration::from_secs_f64((next - clock).max(0.0)));
        }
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
    if s.operations_open && s.modal_open() {
        s.operations_open = false;
        changed = true;
    }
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
    changed |= crate::watch::poll(s, tx, changed);
    changed |= crate::keys::settle_focus(s, tx);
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

fn handle_event(
    s: &mut Ui,
    event: crate::services::Event,
    tx: &mut Tx,
    sizes: &mut std::collections::HashMap<PathBuf, (Option<u64>, Option<u64>)>,
) {
    match event {
        crate::services::Event::Listed {
            pane,
            generation,
            mut listing,
        } => {
            if let Some(c) = &s.chooser {
                listing.entries.retain(|e| c.filter.allows(e));
            }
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
                && palette.mode == crate::palette::PaletteMode::Search
                && !palette.searched.is_empty()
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
            let mut event = event;
            if let Some(c) = &s.chooser
                && let tally_core::search::SearchEvent::Batch(entries) = &mut event
            {
                entries.retain(|e| c.filter.allows(e));
            }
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
                actions::error_with_location(s, "Search failed", e, Some("Search"));
            }
        }
        crate::services::Event::Thumbnail {
            settings,
            stamp,
            path,
            large,
            result,
        } => {
            if settings != s.thumbnail_settings {
                return;
            }
            match &result {
                Ok(Some(cached)) => {
                    let natural = if large { 512.0 } else { 256.0 };
                    let image =
                        s.services
                            .images()
                            .file(cached, natural, crate::browser::display_scale());
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane
                                .entries
                                .iter()
                                .any(|e| e.path == path && (e.size, e.modified) == stamp)
                            {
                                pane.thumbnails.insert(path.clone(), Some(image.clone()));
                            }
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane
                                .entries
                                .iter()
                                .any(|e| e.path == path && (e.size, e.modified) == stamp)
                            {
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
        crate::services::Event::Mounted {
            pane,
            location,
            device,
            result,
        } => {
            s.drive_busy.remove(&device);
            match result {
                Ok(path) if s.pane().id == pane && s.pane().location == location => {
                    s.navigate(Location::local(path))
                }
                Ok(_) => (),
                Err(error) => {
                    let name = s
                        .drives
                        .iter()
                        .find(|d| d.device == device)
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| device.display().to_string());
                    actions::error_for_drive(
                        s,
                        "Could not mount drive",
                        &device,
                        &name,
                        error,
                        "Mount",
                    );
                }
            }
        }
        crate::services::Event::Unmounted { mounts, roots } => {
            let config = s.services.config();
            let active = s.pane().id;
            s.remote_busy.retain(|uri| {
                !roots
                    .iter()
                    .any(|root| tally_core::mounts::root_covers(root, uri))
            });
            let mut reload = Vec::new();
            for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
                if pane.leave_unmounted(&mounts, &roots, &config) {
                    s.services.cancel_search(pane.id);
                    reload.push(pane.id);
                } else if pane.location.is_trash() {
                    reload.push(pane.id);
                }
            }
            if reload.contains(&active) {
                s.inline_edit = None;
                s.search_open = false;
                s.location_edit = None;
                s.context_menu = None;
                s.pending_select = None;
            }
            if s.glance.as_ref().is_some_and(|g| {
                mounts.iter().any(|mount| g.entry.path.starts_with(mount))
                    || g.entry.path.to_str().is_some_and(|path| {
                        roots
                            .iter()
                            .any(|root| tally_core::mounts::root_covers(root, path))
                    })
            }) {
                s.glance = None;
            }
            for id in reload {
                s.start_pane_listing(id, &config);
            }
        }
        crate::services::Event::DisconnectDone { uri, result } => {
            s.remote_busy.remove(&uri);
            if let Err(error) = result {
                actions::error_for_remote(s, "Could not disconnect", &uri, error, "Disconnect");
            }
        }
        crate::services::Event::RemoteAuth(id) => {
            if s.dialog.is_none() {
                match crate::auth::take(id) {
                    Some(form) => s.dialog = Some(Dialog::RemoteAuth { id, form }),
                    None => crate::auth::decline(id),
                }
            } else {
                crate::auth::decline(id);
            }
        }
        crate::services::Event::RemoteAuthEnded(id) => {
            if matches!(&s.dialog, Some(Dialog::RemoteAuth { id: current, .. }) if *current == id) {
                s.dialog = None;
            }
        }
        crate::services::Event::RemovalCancelled(key) => {
            s.drive_busy.remove(&key);
            if let Some(uri) = key.to_str() {
                s.remote_busy.remove(uri);
            }
        }
        crate::services::Event::EjectCheck { drive, result } => {
            s.drive_busy.remove(&drive.device);
            if s.dialog.is_some() {
                actions::error_for_drive(
                    s,
                    "Could not confirm removal",
                    &drive.device,
                    &drive.name,
                    "Close the open dialog and try again.",
                    "Eject",
                );
                return;
            }
            let confirm = s.services.config().general.confirm_drive_removal;
            match result {
                Ok((0, _)) if confirm => s.dialog = Some(Dialog::Eject { drive }),
                Ok((0, _)) => actions::eject_drive(s, drive),
                Ok((count, size)) => s.dialog = Some(Dialog::EjectTrash { drive, count, size }),
                Err(error) => s.dialog = Some(Dialog::EjectWarning { drive, error }),
            }
        }
        crate::services::Event::DriveDone {
            device,
            name,
            action,
            result,
        } => {
            s.drive_busy.remove(&device);
            match result {
                Ok(()) => actions::toast(s, action.done(), Some(name)),
                Err(error) => actions::error_for_drive(
                    s,
                    action.failed(),
                    &device,
                    &name,
                    error,
                    match action {
                        crate::services::DriveAction::Unmount => "Unmount",
                        crate::services::DriveAction::Eject => "Eject",
                    },
                ),
            }
        }
        crate::services::Event::CacheSize(size, result) => {
            if let Some(settings) = s.settings.as_mut() {
                settings.cache_size = Some(size);
            }
            match result {
                Some(Ok(n)) => actions::toast(
                    s,
                    "Thumbnail cache cleared",
                    Some(format!("{n} files removed")),
                ),
                Some(Err(e)) => actions::error_with_location(
                    s,
                    "Could not clear the cache",
                    e,
                    Some("Clear Thumbnail Cache"),
                ),
                None => (),
            }
        }
        crate::services::Event::TrashSummary(result) => match result {
            Ok((targets, size)) if s.dialog.is_none() => {
                s.dialog = Some(Dialog::EmptyTrash { targets, size })
            }
            Ok(_) => (),
            Err(e) => actions::error_with_location(s, "Could not check Trash", e, Some("Trash")),
        },
        crate::services::Event::DriveError(e) => {
            actions::error_with_location(s, "Could not read drives", e, Some("Read Drives"))
        }
        crate::services::Event::Places {
            drives,
            remote,
            bookmarks,
        } => {
            let added = drives
                .iter()
                .filter_map(|d| d.mountpoint.as_ref())
                .any(|m| !s.drives.iter().any(|d| d.mountpoint.as_ref() == Some(m)));
            let present: std::collections::HashSet<_> =
                drives.iter().map(|d| d.device.clone()).collect();
            s.drive_busy.retain(|device| present.contains(device));
            s.drives = drives;
            if added {
                let config = s.services.config();
                let trash: Vec<_> = s
                    .tabs
                    .iter()
                    .flat_map(|tab| &tab.panes)
                    .filter(|p| p.location.is_trash())
                    .map(|p| p.id)
                    .collect();
                for id in trash {
                    s.start_pane_listing(id, &config);
                }
            }
            s.remote_mounts = remote;
            s.bookmarks = bookmarks;
            s.user_dirs = tally_core::xdg::UserDirs::load();
        }
        crate::services::Event::FolderSize { path, size, items } => {
            sizes.insert(path, (size, items));
        }
        crate::services::Event::FoldersProbed { folders, skipped } => {
            crate::tabs::open_folders(s, folders, skipped)
        }
        crate::services::Event::Op { id, event } => match event {
            OpEvent::Started => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.queued = false;
                }
            }
            OpEvent::Progress(progress) => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.progress = progress;
                }
            }
            OpEvent::Conflict { conflict, reply } => {
                if let Some(choice) = s.conflict_default.filter(|choice| match choice {
                    tally_core::operations::ConflictChoice::Merge => conflict.is_dir,
                    tally_core::operations::ConflictChoice::Replace => !conflict.is_dir,
                    _ => true,
                }) {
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
                crate::clipboard::finished(id, &report, tx);
                s.cancelling_jobs.remove(&id);
                let failed = !report.failed.is_empty();
                s.conflict_default = None;
                s.conflicts.retain(|(job, ..)| *job != id);
                if s.conflicts.is_empty() && matches!(s.dialog, Some(Dialog::Conflict { .. })) {
                    s.dialog = None;
                }
                let mut label = if report.operation.is_empty() {
                    "File operation".to_string()
                } else {
                    report.operation.clone()
                };
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    label = job.label.clone();
                    job.report = Some(report.clone());
                    job.running = false;
                    job.queued = false;
                    job.paused = false;
                }
                actions::trim_jobs(&mut s.jobs);
                if failed {
                    actions::error_for_op(s, id, &label, &report);
                }
                actions::report_notices(s, id, &report);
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
        AppCommand::Reveal { folder, selection } => {
            if let Some(index) = s.tabs.iter().position(|tab| {
                let pane = tab.active_pane();
                pane.location.same_folder(&folder) && pane.search.is_none()
            }) {
                s.active_tab = index;
                let id = s.pane().id;
                s.start_pane_listing(id, &s.services.config());
            } else {
                s.add_tab(folder);
            }
            let pane = s.pane_mut();
            pane.pending_selection = selection;
        }
        AppCommand::Properties(path) => actions::open_properties(s, path),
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
        AppCommand::CloseChooser { id, .. } => {
            if s.chooser.as_ref().is_some_and(|c| c.request.id == id) {
                actions::cancel_chooser(s);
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
            let active = s.active_tab;
            if let Some(extra) = args.get("additional").and_then(|v| v.as_array()) {
                for uri in extra.iter().filter_map(Value::as_str) {
                    s.add_tab(Location::from_input(uri, None));
                }
            }
            s.active_tab = active;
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
            actions::track_job(s, id, "Move to Trash");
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
            actions::track_job(s, id, if action == "copy" { "Copy" } else { "Move" });
            Ok(serde_json::json!({ "operation": id }))
        }
        "new-folder" | "new-file" => {
            let parent = args
                .get("parent")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .or_else(|| s.pane().location.native_path().map(PathBuf::from))
                .ok_or("Choose a local parent folder")?;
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
            actions::track_job(
                s,
                id,
                if action == "new-folder" {
                    "New Folder"
                } else {
                    "New File"
                },
            );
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
            actions::track_job(s, id, "Rename");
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
            let is_error = args.get("error").and_then(|v| v.as_bool()).unwrap_or(false)
                || args.get("operation").is_some()
                || args.get("items").is_some();
            if is_error {
                let mut report = crate::diagnostics::ErrorReport::new(
                    title,
                    detail.unwrap_or_else(|| title.to_string()),
                );
                if let Some(op) = args.get("operation").and_then(|v| v.as_str()) {
                    report = report.operation(op);
                }
                if let Some(target) = args.get("target").and_then(|v| v.as_str()) {
                    report = report.target(target);
                }
                if let Some(location) = args.get("location").and_then(|v| v.as_str()) {
                    report = report.location_str(location);
                } else {
                    report = report.location(&s.pane().location);
                }
                if let Some(items) = args.get("items").and_then(|v| v.as_array()) {
                    for item in items {
                        let path = item.get("path").and_then(|v| v.as_str());
                        let message = item
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        report.push_item_str(path, message);
                    }
                }
                actions::error_toast(s, report);
            } else {
                actions::toast(s, title, detail);
            }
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
        "clipboard-paste" => {
            crate::clipboard::paste(s, tx);
            Ok(Value::Null)
        }
        "clipboard-cut" | "clipboard-copy" => {
            actions::copy_selection_tx(s, action == "clipboard-cut", tx);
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
    if s.chooser_request.is_some() {
        let _ = reply.send(cancelled_chooser());
        return;
    }
    let id = request.id;
    let state = Ui::new_chooser(request, reply.clone());
    let window = state.id;
    if !s.services.claim_chooser(id, window) {
        let _ = reply.send(cancelled_chooser());
        s.services.detach(window);
        return;
    }
    let key = format!("tally-chooser-{window}");
    let handle = rune::open_window(crate::windows::chooser_spec(key, state));
    let fallback = reply.clone();
    let services = s.services.clone();
    std::thread::spawn(move || {
        for _ in 0..CHOOSER_START_POLLS {
            std::thread::sleep(CHOOSER_START_POLL);
            if handle.is_ready() {
                return;
            }
            if handle.is_closed() || handle.failure().is_some() {
                break;
            }
        }
        if !handle.is_ready() && (handle.is_closed() || handle.failure().is_some()) {
            let _ = fallback.send(cancelled_chooser());
            services.release_chooser(id);
            services.detach(window);
        }
    });
}

fn cancelled_chooser() -> PortalResponse {
    PortalResponse {
        cancelled: true,
        uris: Vec::new(),
        choices: Vec::new(),
        current_filter: None,
    }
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

#[cfg(test)]
mod search_tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rune::{Env, Key, KeyEvent, Mods, Runtime, Tx};
    use tally_core::config::TypingMode;
    use tally_core::location::Location;
    use tally_core::search::SearchEvent;

    use crate::services::Event;
    use crate::state::Ui;

    const ISOLATED_ENV: &str = "TALLY_SEARCH_TEST_ISOLATED";
    const SIZE: (f32, f32) = (1280.0, 800.0);

    fn run_isolated(test_path: &str, body: impl FnOnce()) {
        if std::env::var_os(ISOLATED_ENV).is_none() {
            let root = tempfile::tempdir().unwrap();
            let sub = |name: &str| {
                let path = root.path().join(name);
                std::fs::create_dir_all(&path).unwrap();
                path
            };
            let home = sub("home");
            let config = sub("config");
            let state = sub("state");
            let cache = sub("cache");
            let data = sub("data");
            let runtime = sub("runtime");
            let trash = sub("trash");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_path, "--nocapture"])
                .env(ISOLATED_ENV, "1")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &config)
                .env("XDG_STATE_HOME", &state)
                .env("XDG_CACHE_HOME", &cache)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("TALLY_RUNTIME_DIR", &runtime)
                .env("TALLY_TRASH_DIR", &trash)
                .env("DBUS_SESSION_BUS_ADDRESS", "")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated test failed ({:?}):\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        body();
    }

    fn test_poll(s: &mut Ui, _now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        let mut sizes = std::collections::HashMap::new();
        for event in s.services.drain(s.id) {
            changed = true;
            super::handle_event(s, event, tx, &mut sizes);
        }
        changed |= crate::keys::settle_focus(s, tx);
        changed
    }

    fn make_runtime(initial: PathBuf, dark: bool) -> Runtime<Ui> {
        let mut ui = Ui::new(Some(Location::local(initial)), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(dark, 1.0));
        rt.on_key = Some(crate::keys::on_key);
        rt.poll = Some(test_poll);
        rt
    }

    fn pump_until(rt: &mut Runtime<Ui>, now: &mut f64, predicate: impl Fn(&Ui) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            *now += 0.05;
            rt.frame(*now);
            if predicate(&rt.state) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for UI state");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn entry_names(ui: &Ui) -> Vec<String> {
        let mut names: Vec<String> = ui.pane().entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        names
    }

    fn row_labels(rt: &Runtime<Ui>) -> Vec<String> {
        let mut labels: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "option")
            .filter_map(|e| e.label)
            .collect();
        labels.sort();
        labels
    }

    fn home_dir() -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").unwrap())
    }

    fn write_file(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"fixture").unwrap();
    }

    fn type_text(rt: &mut Runtime<Ui>, now: &mut f64, text: &str) {
        for ch in text.chars() {
            rt.key(KeyEvent {
                key: Key::Text(ch.to_string()),
                mods: Mods::default(),
            });
            *now += 0.05;
            rt.frame(*now);
        }
    }

    fn focus_search_input(rt: &mut Runtime<Ui>, now: &mut f64) {
        let input = rt
            .elements()
            .into_iter()
            .find(|e| e.path.contains("search-field") && e.role == "textbox")
            .expect("search-field textbox");
        rt.click(&input.path);
        *now += 0.05;
        rt.frame(*now);
    }

    #[test]
    fn empty_search_and_clear_button_restore_folder_and_cancel_search() {
        run_isolated(
            "runtime::search_tests::empty_search_and_clear_button_restore_folder_and_cancel_search",
            || {
                let folder = home_dir().join("workspace");
                write_file(&folder.join("alpha.txt"));
                write_file(&folder.join("beta.txt"));
                write_file(&folder.join("sub/gamma.txt"));

                for dark in [true, false] {
                    let mut rt = make_runtime(folder.clone(), dark);
                    let mut now = 0.0;
                    pump_until(&mut rt, &mut now, |s| {
                        !s.pane().loading && s.pane().entries.len() == 3
                    });
                    let pane_id = rt.state.pane().id;

                    type_text(&mut rt, &mut now, "gamma");
                    let first_ctrl = rt.state.services.search_control(pane_id).unwrap();
                    pump_until(&mut rt, &mut now, |s| {
                        s.pane().search.as_ref().is_some_and(|sv| sv.done)
                    });
                    assert_eq!(entry_names(&rt.state), vec!["gamma.txt"]);
                    assert_eq!(row_labels(&rt), vec!["gamma.txt"]);

                    focus_search_input(&mut rt, &mut now);
                    for _ in 0.."gamma".len() {
                        rt.key(KeyEvent {
                            key: Key::Backspace,
                            mods: Mods::default(),
                        });
                        now += 0.05;
                        rt.frame(now);
                    }
                    assert!(first_ctrl.cancelled());
                    assert!(rt.state.pane().search.is_none());
                    assert!(rt.state.pane().search_backup.is_none());
                    assert_eq!(entry_names(&rt.state), vec!["alpha.txt", "beta.txt", "sub"]);
                    assert_eq!(row_labels(&rt), vec!["alpha.txt", "beta.txt", "sub"]);

                    type_text(&mut rt, &mut now, "gamma");
                    let second_ctrl = rt.state.services.search_control(pane_id).unwrap();
                    pump_until(&mut rt, &mut now, |s| {
                        s.pane().search.as_ref().is_some_and(|sv| sv.done)
                    });
                    assert_eq!(entry_names(&rt.state), vec!["gamma.txt"]);

                    let field_rect = rt
                        .elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some("search-field"))
                        .expect("search-field")
                        .rect;
                    let scope_btn = rt
                        .elements()
                        .into_iter()
                        .find(|e| {
                            e.path.contains("search-field")
                                && e.role == "button"
                                && e.help.as_deref() == Some("Searching subfolders")
                        })
                        .expect("trailing scope button");
                    let clear_btn = rt
                        .elements()
                        .into_iter()
                        .find(|e| {
                            e.path.contains("search-field")
                                && e.role == "button"
                                && e.label.as_deref() == Some("Clear")
                        })
                        .expect("clear button");
                    assert!(scope_btn.rect[2] > 0.0 && clear_btn.rect[2] > 0.0);
                    assert!(
                        scope_btn.rect[0] + scope_btn.rect[2] <= clear_btn.rect[0] + 0.5,
                        "scope {:?} overlapped clear {:?}",
                        scope_btn.rect,
                        clear_btn.rect
                    );
                    assert!(
                        clear_btn.rect[0] + clear_btn.rect[2]
                            <= field_rect[0] + field_rect[2] + 0.5,
                        "clear {:?} overflowed search-field {:?}",
                        clear_btn.rect,
                        field_rect
                    );

                    rt.click(&clear_btn.path);
                    now += 0.05;
                    rt.frame(now);
                    assert!(second_ctrl.cancelled());
                    assert!(rt.state.search_open);
                    assert_eq!(rt.state.search_edit.text, "");
                    assert!(rt.state.pane().search.is_none());
                    assert!(rt.state.pane().search_backup.is_none());
                    assert_eq!(entry_names(&rt.state), vec!["alpha.txt", "beta.txt", "sub"]);
                    assert_eq!(row_labels(&rt), vec!["alpha.txt", "beta.txt", "sub"]);

                    let clear_btn = rt
                        .elements()
                        .into_iter()
                        .find(|e| {
                            e.path.contains("search-field")
                                && e.role == "button"
                                && e.label.as_deref() == Some("Clear")
                        })
                        .expect("clear button on empty search");
                    rt.click(&clear_btn.path);
                    now += 0.05;
                    rt.frame(now);
                    assert!(!rt.state.search_open);
                }
            },
        );
    }

    #[test]
    fn switching_to_filter_and_escape_cancel_only_the_active_pane_and_restore_folder() {
        run_isolated(
            "runtime::search_tests::switching_to_filter_and_escape_cancel_only_the_active_pane_and_restore_folder",
            || {
                let folder = home_dir().join("split_ws");
                write_file(&folder.join("alpha.txt"));
                write_file(&folder.join("beta.txt"));
                write_file(&folder.join("sub/alpha_nested.txt"));

                let mut rt = make_runtime(folder.clone(), true);
                let mut now = 0.0;
                pump_until(&mut rt, &mut now, |s| {
                    !s.pane().loading && s.pane().entries.len() == 3
                });

                rt.update(|s, _| s.toggle_split());
                pump_until(&mut rt, &mut now, |s| {
                    s.tab().panes.len() == 2
                        && s.tab()
                            .panes
                            .iter()
                            .all(|p| !p.loading && p.entries.len() == 3)
                });
                let pane_left = rt.state.tab().panes[0].id;
                let pane_right = rt.state.tab().panes[1].id;
                assert_eq!(rt.state.pane().id, pane_right);

                rt.update(|s, _| {
                    s.focus_pane_id(pane_left);
                    s.search_open = true;
                    s.search_scope = TypingMode::Search;
                    s.search_edit.replace_text("alpha");
                    crate::actions::run_search(s);
                });
                let left_ctrl = rt.state.services.search_control(pane_left).unwrap();

                rt.update(|s, _| {
                    s.focus_pane_id(pane_right);
                    s.search_open = true;
                    s.search_scope = TypingMode::Search;
                    s.search_edit.replace_text("alpha");
                    crate::actions::run_search(s);
                });
                let right_ctrl = rt.state.services.search_control(pane_right).unwrap();
                pump_until(&mut rt, &mut now, |s| {
                    s.find_pane(pane_right)
                        .and_then(|p| p.search.as_ref())
                        .is_some_and(|sv| sv.done)
                });
                assert_eq!(
                    entry_names(&rt.state),
                    vec!["alpha.txt", "alpha_nested.txt"]
                );

                let scope_btn = rt
                    .elements()
                    .into_iter()
                    .find(|e| {
                        e.path.contains("search-field")
                            && e.role == "button"
                            && e.help.as_deref() == Some("Searching subfolders")
                    })
                    .expect("trailing scope button");
                rt.click(&scope_btn.path);
                now += 0.05;
                rt.frame(now);

                assert_eq!(rt.state.search_scope, TypingMode::Filter);
                assert!(right_ctrl.cancelled());
                assert!(!left_ctrl.cancelled());
                assert!(rt.state.pane().search.is_none());
                assert!(rt.state.pane().search_backup.is_none());
                assert_eq!(entry_names(&rt.state), vec!["alpha.txt", "beta.txt", "sub"]);
                let visible: Vec<String> = rt
                    .state
                    .pane()
                    .visible_entries()
                    .map(|e| e.name.clone())
                    .collect();
                assert_eq!(visible, vec!["alpha.txt"]);

                let scope_btn = rt
                    .elements()
                    .into_iter()
                    .find(|e| {
                        e.path.contains("search-field")
                            && e.role == "button"
                            && e.help.as_deref() == Some("Include subfolders")
                    })
                    .expect("trailing scope button in filter mode");
                rt.click(&scope_btn.path);
                now += 0.05;
                rt.frame(now);
                let right_ctrl_2 = rt.state.services.search_control(pane_right).unwrap();
                pump_until(&mut rt, &mut now, |s| {
                    s.find_pane(pane_right)
                        .and_then(|p| p.search.as_ref())
                        .is_some_and(|sv| sv.done)
                });

                focus_search_input(&mut rt, &mut now);
                rt.key(KeyEvent {
                    key: Key::Escape,
                    mods: Mods::default(),
                });
                now += 0.05;
                rt.frame(now);

                assert!(right_ctrl_2.cancelled());
                assert!(!left_ctrl.cancelled());
                assert!(!rt.state.search_open);
                assert!(rt.state.pane().search.is_none());
                assert!(rt.state.pane().search_backup.is_none());
                assert_eq!(rt.state.pane().filter, None);
                assert_eq!(entry_names(&rt.state), vec!["alpha.txt", "beta.txt", "sub"]);
            },
        );
    }

    fn ctrl() -> Mods {
        Mods {
            ctrl: true,
            cmd: true,
            ..Mods::default()
        }
    }

    #[test]
    fn late_palette_batch_done_and_failed_are_ignored_across_reopen() {
        run_isolated(
            "runtime::search_tests::late_palette_batch_done_and_failed_are_ignored_across_reopen",
            || {
                let home = home_dir();
                write_file(&home.join("alpha_one.txt"));
                write_file(&home.join("bravo_two.txt"));

                let mut rt = make_runtime(home.clone(), true);
                let mut now = 0.0;
                pump_until(&mut rt, &mut now, |s| !s.pane().loading);

                rt.poll = None;
                rt.key(KeyEvent {
                    key: Key::Command('p'),
                    mods: ctrl(),
                });
                now += 0.05;
                rt.frame(now);
                assert!(rt.state.palette.is_some());

                type_text(&mut rt, &mut now, "alpha");
                let first_gen = rt.state.palette.as_ref().unwrap().generation;
                assert!(first_gen > 0);
                let first_ctrl = rt
                    .state
                    .services
                    .palette_search_control(rt.state.id)
                    .unwrap();

                let deadline = Instant::now() + Duration::from_secs(10);
                let mut captured_batch: Option<Event> = None;
                let mut captured_done: Option<Event> = None;
                while captured_batch.is_none() || captured_done.is_none() {
                    for ev in rt.state.services.drain(rt.state.id) {
                        if let Event::PaletteSearch {
                            generation,
                            ref event,
                        } = ev
                            && generation == first_gen
                        {
                            match event {
                                SearchEvent::Batch(entries) if !entries.is_empty() => {
                                    captured_batch = Some(ev);
                                }
                                SearchEvent::Done { .. } => {
                                    captured_done = Some(ev);
                                }
                                _ => {}
                            }
                        }
                    }
                    if captured_batch.is_some() && captured_done.is_some() {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for session-1 palette events"
                    );
                    std::thread::sleep(Duration::from_millis(15));
                }

                rt.key(KeyEvent {
                    key: Key::Escape,
                    mods: Mods::default(),
                });
                now += 0.05;
                rt.frame(now);
                assert!(rt.state.palette.is_none());
                assert!(first_ctrl.cancelled());

                rt.key(KeyEvent {
                    key: Key::Command('p'),
                    mods: ctrl(),
                });
                now += 0.05;
                rt.frame(now);
                assert!(rt.state.palette.is_some());
                assert_eq!(rt.state.palette.as_ref().unwrap().generation, 0);

                type_text(&mut rt, &mut now, "zzqqq");
                let second_gen = rt.state.palette.as_ref().unwrap().generation;
                assert!(second_gen > first_gen);
                assert!(rt.state.palette.as_ref().unwrap().files_loading);
                assert!(!rt.state.palette.as_ref().unwrap().files_done);

                rt.update(|s, tx| {
                    let mut sizes = std::collections::HashMap::new();
                    super::handle_event(s, captured_batch.unwrap(), tx, &mut sizes);
                    super::handle_event(s, captured_done.unwrap(), tx, &mut sizes);
                    super::handle_event(
                        s,
                        Event::PaletteSearch {
                            generation: first_gen,
                            event: SearchEvent::Failed("stale error".into()),
                        },
                        tx,
                        &mut sizes,
                    );
                });
                now += 0.05;
                rt.frame(now);

                let palette = rt.state.palette.as_ref().unwrap();
                assert!(palette.files.is_empty());
                assert!(palette.files_loading);
                assert!(!palette.files_done);
                let keys: Vec<String> = rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.key)
                    .filter(|k| k.starts_with("palette-file-") || k == "palette-searching")
                    .collect();
                assert_eq!(keys, vec!["palette-searching"]);
            },
        );
    }

    #[test]
    fn palette_and_pane_search_cancellation_are_isolated_per_window_including_detach() {
        run_isolated(
            "runtime::search_tests::palette_and_pane_search_cancellation_are_isolated_per_window_including_detach",
            || {
                let home = home_dir();
                write_file(&home.join("alpha_one.txt"));
                write_file(&home.join("bravo_two.txt"));

                let mut rt_a = make_runtime(home.clone(), true);
                let mut rt_b = make_runtime(home.clone(), true);
                let mut now_a = 0.0;
                let mut now_b = 0.0;
                pump_until(&mut rt_a, &mut now_a, |s| !s.pane().loading);
                pump_until(&mut rt_b, &mut now_b, |s| !s.pane().loading);
                let win_a = rt_a.state.id;
                let win_b = rt_b.state.id;
                let pane_a = rt_a.state.pane().id;
                let pane_b = rt_b.state.pane().id;

                rt_a.update(|s, _| {
                    crate::palette::open(s);
                    s.palette.as_mut().unwrap().edit.replace_text("alpha");
                    crate::palette::query_changed(s);
                });
                let pal_a1 = rt_a.state.services.palette_search_control(win_a).unwrap();

                rt_b.update(|s, _| {
                    crate::palette::open(s);
                    s.palette.as_mut().unwrap().edit.replace_text("bravo");
                    crate::palette::query_changed(s);
                });
                let pal_b = rt_b.state.services.palette_search_control(win_b).unwrap();

                assert!(!pal_a1.cancelled());
                assert!(!pal_b.cancelled());

                rt_a.update(crate::palette::close);
                assert!(pal_a1.cancelled());
                assert!(!pal_b.cancelled());

                rt_a.update(|s, _| {
                    crate::palette::open(s);
                    s.palette.as_mut().unwrap().edit.replace_text("alpha");
                    crate::palette::query_changed(s);
                    s.search_open = true;
                    s.search_scope = TypingMode::Search;
                    s.search_edit.replace_text("alpha");
                    crate::actions::run_search(s);
                });
                rt_b.update(|s, _| {
                    s.search_open = true;
                    s.search_scope = TypingMode::Search;
                    s.search_edit.replace_text("bravo");
                    crate::actions::run_search(s);
                });
                let pal_a2 = rt_a.state.services.palette_search_control(win_a).unwrap();
                let pane_ctrl_a = rt_a.state.services.search_control(pane_a).unwrap();
                let pane_ctrl_b = rt_b.state.services.search_control(pane_b).unwrap();

                rt_a.state.services.detach(win_a);
                assert!(pal_a2.cancelled());
                assert!(pane_ctrl_a.cancelled());
                assert!(!pal_b.cancelled());
                assert!(!pane_ctrl_b.cancelled());
                assert!(rt_a.state.services.palette_search_control(win_a).is_none());
                assert!(rt_a.state.services.search_control(pane_a).is_none());
                assert!(rt_b.state.services.palette_search_control(win_b).is_some());
                assert!(rt_b.state.services.search_control(pane_b).is_some());

                rt_b.state.services.detach(win_b);
                assert!(pal_b.cancelled());
                assert!(pane_ctrl_b.cancelled());
            },
        );
    }
}
