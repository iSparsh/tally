use std::path::PathBuf;
use std::time::Duration;

use rune::{Tx, Waker};
use serde_json::Value;
use tally_core::location::Location;

use crate::actions;
use crate::services::newest::Lane;
use crate::services::{AppCommand, OpEvent, PortalRequest, PortalResponse};
use crate::state::{Dialog, StatusNote, Ui};
use crate::thumbs::Cached;

pub const STATUS_NOTE_TTL: Duration = Duration::from_secs(4);
const SUGGESTION_LIMIT: usize = 8;
const CHOOSER_START_POLL: Duration = Duration::from_millis(100);
const CHOOSER_START_POLLS: usize = 100;

pub fn setup(s: &mut Ui, waker: Waker) {
    s.services.attach(s.id, waker.clone());
    s.services.offload(
        s.id,
        move || crate::watch::Watched::new(waker),
        |s, _, watched| match watched {
            Ok(watched) => s.changes = Some(crate::watch::Changes::follow(watched)),
            Err(e) => actions::error_with_location(
                s,
                "Could not watch folders",
                e.to_string(),
                Some("Watch"),
            ),
        },
    );
    s.update_window_info();
    if s.browses() {
        s.services.registry.focus(s.id);
    }
    if s.hosting.is_some() {
        crate::windows::watch_host(&s.services);
    }
    if s.services.config().advanced.ipc {
        crate::ipc::start(s.services.clone());
    }
    s.services.background(answer_for_files);
    if s.services.away.load(std::sync::atomic::Ordering::Acquire) {
        s.services.wake();
    }
    s.services.follow_volumes();
    s.services.refresh_places();
    s.services.refresh_plugins();
    crate::bundled::look(s);
    s.services.background(crate::browser::learn_user_dirs);
    actions::read_templates(s);
    if s.browses() {
        actions::ensure_folder_tree(s);
    }
}

fn answer_for_files() {
    let defaults = tally_core::defaults::Defaults::here();
    if defaults.answers_for_files() {
        crate::portal::answer_for_files(true);
        if let Err(e) = defaults.drop_stale_service() {
            tracing::debug!("FileManager1 service: {e:#}");
        }
    }
}

pub fn poll(s: &mut Ui, now: f64, tx: &mut Tx) -> bool {
    if let Some(since) = s.hosting {
        crate::windows::poll_host(s, since, tx);
        return false;
    }
    let shown = match &s.dialog {
        Some(Dialog::RemoteAuth { id, .. }) => Some(*id),
        _ => None,
    };
    crate::auth::reconcile(s.id, shown);
    let mut changed = s.services.take_dirty(s.id);
    crate::tabs::reveal_active(s, tx);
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
    if config.views != s.view_settings {
        let before = std::mem::replace(&mut s.view_settings, config.views.clone());
        actions::follow_view_settings(s, &before, &config);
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
    for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
        pane.thumbnails.settle();
    }
    let events = s.services.drain(s.id);
    let mut sizes = std::collections::HashMap::new();
    for event in events {
        changed |= repaints(s, &event);
        handle_event(s, event, tx, &mut sizes);
    }
    if s.dialog.is_none()
        && let Some(targets) = s.untrashable.pop_front()
    {
        s.dialog = Some(Dialog::ConfirmDelete {
            targets,
            in_trash: false,
            no_trash: true,
        });
        changed = true;
    }
    if s.dialog.is_none()
        && let Some((action, wrong)) = s.locked.pop_front()
    {
        s.dialog = Some(Dialog::Password {
            action,
            edit: rune::TextEdit::new(""),
            wrong,
        });
        changed = true;
    }
    changed |= crate::preview::settle(s);
    let (surfaced, offer_wake) = crate::nearby::surface_queued_dialogs(s);
    if surfaced {
        changed = true;
    }
    if let Some(wait) = offer_wake {
        tx.wake_after(wait);
    }
    if !sizes.is_empty() {
        if let Some(Dialog::Properties {
            entry, measured, ..
        }) = &mut s.dialog
            && let Some(&found) = sizes.get(&entry.path())
        {
            entry.set_folder(found);
            *measured = true;
        }
        for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
            let mut updated = false;
            for (path, &found) in &sizes {
                if let Some(entry) = pane.entries.find(path) {
                    if entry.archive_index().is_none() {
                        entry.set_folder(found);
                    }
                    pane.folder_sizes.insert(path.clone(), found);
                    updated = true;
                }
            }
            if updated && pane.sorts_by_size() {
                pane.reorder();
            }
        }
    }
    let first = s.first_command.take();
    let commands = s.services.take_commands_for(s.id);
    for command in first.into_iter().chain(commands) {
        changed = true;
        handle_command(s, command, tx);
    }
    actions::follow_folder_tree(s, tx);
    let active_pane = s.pane().id;
    if s.search_pane != Some(active_pane) {
        s.search_pane = Some(active_pane);
        let query = s.pane().query.clone();
        let scope = if s.pane().search.is_some() {
            tally_core::config::TypingMode::Search
        } else if s.pane().filter.is_some() {
            tally_core::config::TypingMode::Filter
        } else {
            s.services.config().general.typing
        };
        if s.search_scope != scope {
            s.search_scope = scope;
            changed = true;
        }
        if s.search_edit.text != query {
            s.search_edit.replace_text(&query);
            changed = true;
        }
        if !query.is_empty() && !s.search_open {
            s.search_open = true;
            changed = true;
        }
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
            s.location_suggest_query = Some(text.clone());
            s.location_suggestion = None;
            s.location_highlight = None;
            let asked = text.clone();
            s.services.newest_offload(
                s.id,
                Lane::Suggestions,
                move || path_suggestions(&text),
                move |s, _, (suggestions, first)| {
                    if s.location_suggest_query.as_ref() == Some(&asked) {
                        if suggestions != s.location_suggestions {
                            s.location_highlight = None;
                        }
                        s.location_suggestions = suggestions;
                        s.location_suggestion = first;
                    }
                },
            );
        }
    } else {
        s.location_suggest_query = None;
        if !s.location_suggestions.is_empty() {
            s.location_suggestions.clear();
            s.location_suggestion = None;
            s.location_highlight = None;
        }
    }
    changed |= crate::glance::poll(s, tx);
    changed |= actions::spring_poll(s, tx);
    changed |= actions::miller_poll(s, tx);
    crate::nearby::tailnet_poll(s, tx);
    changed |= crate::nearby::receive_poll(s, tx);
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
        && s.pane().entries.position(&selected).is_some()
    {
        s.pane_mut().select_only(selected);
        s.pending_select = None;
        changed = true;
    }
    if let Some(named) = s.name_next.clone()
        && !s.pane().loading
        && s.pane().cursor.as_ref() == Some(&named)
        && s.pane().entries.position(&named).is_some()
    {
        s.name_next = None;
        actions::start_rename(s);
        changed = true;
    }
    changed |= crate::watch::poll(s, tx, changed);
    s.arrange_panes();
    changed |= crate::operations_ui::poll(s, tx);
    crate::windows::poll(s, tx);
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

fn repaints(s: &Ui, event: &crate::services::Event) -> bool {
    let crate::services::Event::Thumbnail {
        path,
        result: Ok(None),
        ..
    } = event
    else {
        return true;
    };
    s.glance.as_ref().is_some_and(|g| g.entry.path() == *path)
        || crate::preview::shows(s, path)
        || s.tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .any(|pane| matches!(pane.thumbnails.get(path), Some(Some(_))))
}

fn handle_event(
    s: &mut Ui,
    event: crate::services::Event,
    tx: &mut Tx,
    sizes: &mut std::collections::HashMap<PathBuf, tally_core::entry::Measured>,
) {
    match event {
        crate::services::Event::Listed {
            pane,
            generation,
            listing,
            reply,
        } => {
            let config = s.services.config();
            let found = s
                .find_pane(pane)
                .is_some_and(|p| p.generation == generation);
            if found {
                if reply.missing && s.skip_missing_stop(pane) {
                    return;
                }
                if let Some(p) = s.find_pane_mut(pane) {
                    if p.opening() {
                        tx.instant();
                    }
                    p.apply_listing(listing, reply, &config);
                }
                if s.find_pane(pane)
                    .is_some_and(|p| p.error.is_some() && p.location.is_remote())
                {
                    crate::bundled::look(s);
                }
                s.remember_arrival(pane);
                show_pending_properties(s, pane);
                actions::recheck_properties(s, pane);
                if s.dialog.is_none() {
                    actions::ask_to_unlock(s, pane);
                }
                if s.find_pane(pane).is_some_and(|p| p.sorts_by_size()) {
                    actions::ensure_sizes(s);
                }
            } else if s.find_pane(pane).is_none() {
                for tab in &mut s.tabs {
                    for owner in &mut tab.panes {
                        if owner.miller.iter().any(|c| c.id == pane) {
                            owner.miller_listed(pane, listing, reply);
                            return;
                        }
                    }
                }
            }
        }
        crate::services::Event::Filled { pane, generation } => {
            if let Some(p) = s.find_pane_mut(pane)
                && p.generation == generation
            {
                p.reorder_when_needed();
            }
        }
        crate::services::Event::Redirected {
            pane,
            generation,
            location,
            select,
        } => {
            if s.find_pane(pane)
                .is_some_and(|p| p.generation == generation)
            {
                s.redirect(pane, location, select);
            }
        }
        crate::services::Event::Then(followup) => followup.run(s, tx),
        crate::services::Event::Found {
            pane,
            generation,
            entries,
            shown,
        } => {
            if let Some(p) = s.find_pane_mut(pane)
                && p.search
                    .as_ref()
                    .is_some_and(|search| search.generation == generation)
            {
                p.show_found(entries, shown);
            }
        }
        crate::services::Event::PaletteSearch { generation, event } => {
            let near = s
                .pane()
                .location
                .native_path()
                .map(|path| path.to_path_buf());
            let active = s.palette.as_ref().is_some_and(|palette| {
                palette.generation == generation
                    && palette.mode == crate::palette::PaletteMode::Search
                    && !palette.searched.is_empty()
            });
            if active {
                match event {
                    tally_core::search::SearchEvent::Batch(entries) => {
                        crate::palette::merge_files(s, entries, near.as_deref());
                    }
                    tally_core::search::SearchEvent::Done { .. }
                    | tally_core::search::SearchEvent::Failed(_) => {
                        if let Some(palette) = s.palette.as_mut() {
                            palette.files_done = true;
                            palette.files_loading = false;
                        }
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
                && let Some(search) = &mut p.search
                && search.generation == generation
            {
                match event {
                    tally_core::search::SearchEvent::Batch(_) => {}
                    tally_core::search::SearchEvent::Progress { scanned } => {
                        search.scanned = scanned
                    }
                    tally_core::search::SearchEvent::Done {
                        scanned, capped, ..
                    } => {
                        search.capped = capped;
                        search.scanned = scanned;
                        search.done = true;
                        search.loading = false;
                        p.search_ended();
                    }
                    tally_core::search::SearchEvent::Failed(e) => {
                        search.done = true;
                        search.loading = false;
                        p.search_ended();
                        failed = Some(e);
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
                    let cached = Cached {
                        file: cached.clone(),
                        natural,
                    };
                    let config = s.services.config();
                    let zoom = s.icon_size;
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane.shows_file(&path, stamp) {
                                let bounds = crate::browser::thumb_bounds(pane.view, zoom, &config);
                                let image = bounds.load(s.services.images(), &cached.file);
                                pane.thumbnails.insert_sized(
                                    path.clone(),
                                    cached.clone(),
                                    bounds,
                                    image,
                                );
                            }
                        }
                    }
                }
                Ok(None) => {
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane.shows_file(&path, stamp) {
                                pane.thumbnails.insert(path.clone(), None);
                            }
                        }
                    }
                }
                Err(error) => {
                    for tab in &mut s.tabs {
                        for pane in &mut tab.panes {
                            if pane.shows_file(&path, stamp) {
                                pane.thumbnails.insert_error(path.clone(), error.clone());
                            }
                        }
                    }
                }
            }
            if s.glance.as_ref().is_some_and(|g| g.entry.path() == path) {
                crate::glance::on_thumbnail(s, &path, &result);
            }
        }
        crate::services::Event::Media { path, info } => {
            if let Some(Dialog::Properties {
                entry, info: slot, ..
            }) = &mut s.dialog
                && entry.path() == path
            {
                *slot = Some(info);
            }
        }
        crate::services::Event::Member {
            location,
            name,
            result,
        } => match result {
            Err(error) if s.dialog.is_none() && error.to_ascii_lowercase().contains("password") => {
                let wrong = matches!(
                    &s.pane().location,
                    Location::Archive(a) if a.source == location.source
                ) && s.pane().archive_password.is_some();
                s.dialog = Some(Dialog::Password {
                    action: crate::state::PendingArchive::Open { location, name },
                    edit: rune::TextEdit::new(""),
                    wrong,
                });
            }
            result => actions::open_extracted(s, result),
        },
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
                mounts.iter().any(|mount| g.entry.path().starts_with(mount))
                    || g.entry.path().to_str().is_some_and(|path| {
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
            network_mounts,
            managed_mounts,
            cloud_remotes,
            dropbox_folders,
            bookmarks,
            places,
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
            s.network_mounts = network_mounts;
            s.managed_mounts = managed_mounts;
            s.cloud_remotes = cloud_remotes;
            s.dropbox_folders = dropbox_folders;
            s.bookmarks = bookmarks;
            s.places = places;
        }
        crate::services::Event::Nearby(event) => crate::nearby::handle_event(s, event, tx),
        crate::services::Event::FolderSize { path, found } => {
            sizes.insert(path, found);
        }
        crate::services::Event::FoldersProbed { folders, skipped } => {
            crate::tabs::open_folders(s, folders, skipped)
        }
        crate::services::Event::Unfinished(record) if record.waiting => actions::resume(s, *record),
        crate::services::Event::Running(running) => actions::rejoin(s, running),
        crate::services::Event::Unfinished(record) => s.unfinished.push(*record),
        crate::services::Event::Op { id, event } => match event {
            OpEvent::Adopted { job } => {
                s.jobs.push(*job);
                actions::trim_jobs(&mut s.jobs);
            }
            OpEvent::Started { items, destination } => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.queued = false;
                    job.items = items.len();
                    job.first = items.into_iter().next();
                    job.destination = destination;
                    job.heard = Some(std::time::Instant::now());
                }
            }
            OpEvent::Progress(progress) => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.follow(progress);
                }
            }
            OpEvent::Conflict { conflict, reply } => {
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    job.heard = None;
                }
                if s.away {
                    let (title, detail) = crate::operations_ui::question_notice(&conflict);
                    s.services.call_back(s.id, title, detail);
                }
                let apply = false;
                s.conflicts.push((id, conflict, reply, apply));
                s.surface_conflict();
            }
            OpEvent::Password {
                archive,
                members,
                named,
                dest,
                wrong,
            } => {
                let action = crate::state::PendingArchive::Extract {
                    archive,
                    members,
                    named,
                    dest,
                };
                s.locked.push_back((action, wrong));
            }
            OpEvent::Gone => {
                crate::arrivals::forget(s, id);
                s.cancelling_jobs.remove(&id);
                s.jobs.retain(|job| job.id != id);
            }
            OpEvent::Done { report } => {
                let report = std::sync::Arc::new(*report);
                crate::clipboard::finished(id, &report, tx);
                s.cancelling_jobs.remove(&id);
                let asking = report.locked;
                if asking {
                    s.jobs.retain(|job| job.id != id);
                }
                let failed = !report.failed.is_empty() && !asking;
                s.drop_questions(id);
                let mut label = if report.operation.is_empty() {
                    "File operation".to_string()
                } else {
                    report.operation.clone()
                };
                let mut external = false;
                let mut note = None;
                if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                    label = job.label.clone();
                    external = job.is_plugin();
                    note = job.note.clone();
                    job.report = Some(report.clone());
                    job.running = false;
                    job.queued = false;
                    job.paused = false;
                    job.ended = Some(std::time::Instant::now());
                }
                if s.away {
                    let (title, detail) = crate::operations_ui::finished_notice_with(
                        &label,
                        &report,
                        external,
                        note.as_deref(),
                    );
                    s.services.notify(title, detail);
                }
                actions::trim_jobs(&mut s.jobs);
                if failed || report.cancelled {
                    for pane in s.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
                        pane.renamed.clear();
                    }
                }
                let offered = actions::offer_delete(s, &report);
                if failed && !offered && !external {
                    actions::error_for_op(s, id, &label, &report);
                }
                if let Some(device) = label
                    .strip_prefix("Send to ")
                    .filter(|_| !external && !failed && !report.cancelled && report.succeeded > 0)
                {
                    let text = match report.succeeded {
                        1 => format!("Sent 1 item to {device}"),
                        n => format!("Sent {n} items to {device}"),
                    };
                    actions::toast(s, &text, None);
                }
                actions::history_done(s, id, !failed && !report.cancelled);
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
                crate::arrivals::select(s, id, &report);
                actions::refresh_after_job(s, &report.moved);
                let origin = s
                    .jobs
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| j.origin.clone());
                actions::refresh_around(s, &report, origin.as_ref());
            }
        },
    }
    let _ = tx;
}

fn open_browser_for(s: &mut Ui, command: AppCommand) {
    if s.services.registry.first().is_some() {
        s.services.push_command(command);
        return;
    }
    let mut state = Ui::new(None, None);
    state.waiting_for_files = matches!(command, AppCommand::Reveal { .. });
    state.first_command = Some(command);
    state.update_window_info();
    let key = format!("tally-window-{}", state.id);
    let _ = rune::open_window(crate::windows::window_spec(key, state));
}

pub fn handle_command(s: &mut Ui, command: AppCommand, tx: &mut Tx) {
    if !s.browses() && command.needs_browser() && command.target() != Some(s.id) {
        open_browser_for(s, command);
        return;
    }
    let quiet = matches!(
        command,
        AppCommand::OpenWindow { .. }
            | AppCommand::Chooser { .. }
            | AppCommand::CloseChooser { .. }
            | AppCommand::Close { .. }
    );
    if s.away && !quiet {
        crate::windows::come_back(s);
    }
    match command {
        AppCommand::Reveal {
            folder,
            selection,
            properties,
        } => {
            let waiting = std::mem::take(&mut s.waiting_for_files);
            if let Some(index) = s.tabs.iter().position(|tab| {
                let pane = tab.active_pane();
                pane.location.same_folder(&folder) && pane.search.is_none()
            }) {
                s.active_tab = index;
                let id = s.pane().id;
                s.start_pane_listing(id, &s.services.config());
            } else {
                s.add_tab(folder);
                if waiting {
                    s.remove_tab(0);
                }
            }
            let pane = s.pane_mut();
            pane.pending_properties = selection.first().filter(|_| properties).cloned();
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
            if target != s.id {
                return;
            }
            if matches!(action.as_str(), "navigate" | "open-location") {
                remote_navigate(s, &args, reply);
            } else if action == "describe" {
                describe(s, reply);
            } else {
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
        AppCommand::Close { .. } => tx.close_window(),
        AppCommand::Quit => actions::request_quit(s, tx),
    }
}

fn show_pending_properties(s: &mut Ui, pane: u64) {
    let Some(path) = s
        .find_pane_mut(pane)
        .and_then(|p| p.pending_properties.take())
    else {
        return;
    };
    if s.pane().id == pane && s.pane().entry(&path).is_some() {
        actions::open_properties(s, path);
    }
}

type RemoteReply = Option<crossbeam_channel::Sender<Result<Value, String>>>;

fn remote_navigate(s: &mut Ui, args: &Value, reply: RemoteReply) {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .or_else(|| args.as_str());
    let Some(path) = path else {
        if let Some(reply) = reply {
            let _ = reply.send(Err("missing path".into()));
        }
        return;
    };
    let location = Location::from_input(path, s.pane().location.native_path());
    let extra: Vec<Location> = args
        .get("additional")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|uri| Location::from_input(uri, None))
        .collect();
    let browse = s.services.config().general.browse_archives;
    s.services.offload(
        s.id,
        move || crate::services::resolve(location, browse),
        move |s, _, (location, select)| {
            s.navigate(location);
            s.pane_mut().pending_selection.extend(select);
            s.add_tabs(extra, false);
            if let Some(reply) = reply {
                let shown = s.pane().location.display_path();
                let _ = reply.send(Ok(serde_json::json!({ "location": shown })));
            }
        },
    );
}

fn describe(s: &mut Ui, reply: RemoteReply) {
    let Some(reply) = reply else { return };
    let (registry, id) = (s.services.registry.clone(), s.id);
    s.services.background(move || {
        let window = registry.get(id).map(|window| window.definition);
        let described = serde_json::to_value(window).map_err(|e| e.to_string());
        let _ = reply.send(described);
    });
}

fn run_remote_action(s: &mut Ui, action: &str, args: &Value, tx: &mut Tx) -> Result<Value, String> {
    match action {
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
            let here = paths
                .iter()
                .all(|path| pane.is_shown(std::path::Path::new(path)));
            if pane.loading && pane.search.is_none() && !here {
                pane.pending_selection = paths.iter().map(PathBuf::from).collect();
                return Ok(serde_json::json!({ "selected": paths.len() }));
            }
            let visible: Vec<PathBuf> = paths
                .iter()
                .map(PathBuf::from)
                .filter(|path| pane.is_shown(path))
                .collect();
            pane.selection = crate::selection::Selection::on(&pane.entries);
            for path in &visible {
                pane.selection.insert(path.clone());
            }
            pane.cursor = visible.first().cloned();
            pane.anchor = pane.cursor.clone();
            let selected = pane.selection.len();
            s.update_window_info();
            Ok(serde_json::json!({ "selected": selected }))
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
                    contents: Default::default(),
                    mode: tally_core::operations::new_file_mode(),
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
            press(s, name)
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
        _ => press(s, action),
    }
}

fn press(s: &mut Ui, id: &str) -> Result<Value, String> {
    let known = actions::COMMANDS.iter().any(|command| command.id == id)
        || s.services
            .plugins()
            .all_enabled_actions()
            .iter()
            .any(|action| action.full_id == id);
    if !known {
        return Err(format!("unknown action `{id}`"));
    }
    actions::run_command(s, id);
    Ok(Value::Null)
}

fn begin_chooser(
    s: &mut Ui,
    request: PortalRequest,
    reply: crossbeam_channel::Sender<PortalResponse>,
) {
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
        tally_core::xdg::home_dir()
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
    let mut named: Vec<PathBuf> = Vec::new();
    for entry in read.flatten() {
        let is_dir = match entry.file_type() {
            Ok(kind) if kind.is_dir() => true,
            Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
            Ok(_) => false,
            Err(_) => entry.path().is_dir(),
        };
        if !is_dir {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.to_lowercase().starts_with(&prefix_lower)
            || (name.starts_with('.') && !prefix.starts_with('.'))
        {
            continue;
        }
        named.push(entry.path());
    }
    named.sort();
    let out: Vec<String> = named
        .into_iter()
        .take(SUGGESTION_LIMIT)
        .map(|path| format!("{}/", path.display()))
        .collect();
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
mod action_tests;
#[cfg(test)]
mod listing_tear;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
mod suggestion_tests;
#[cfg(test)]
mod thumbnail_tests;
