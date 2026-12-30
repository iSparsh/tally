use std::path::{Path, PathBuf};

use crate::lucide;
use rune::{Cx, El, GrowthSpec, Key, KeyEvent, ScrollSpec, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, Callout, Checkbox, CodeView, ControlSize, DescriptionList, Dialog,
    Divider, Kit, ListRow, SegmentedControl, TextInput,
};
use rune_theme_opencode::file_icons;

use tally_core::archive::{ArchiveFormat, Compression};
use tally_core::entry::{format_size, format_time};
use tally_core::mounts::Drive;
use tally_core::operations::ConflictChoice;
use tally_core::xdg::AppEntry;

use crate::actions;
use crate::state::{Dialog as DialogState, RenameProblem, Ui, stray};

const FIELD_KEY: &str = "dialog-field";
const CLOSE_KEY: &str = "close";
const QUIT_KEY: &str = "quit-answer";
const WIDTH_NARROW: f32 = 400.0;
const WIDTH_WIDE: f32 = 520.0;
const WIDTH_ERROR: f32 = 560.0;
const GAP: f32 = 12.0;
const GAP_TIGHT: f32 = 8.0;
const GAP_LABEL: f32 = 4.0;
const SECTION_GAP: f32 = 16.0;
const HEADER_ICON: f32 = 40.0;
const APP_ICON: f32 = 24.0;
const LIST_MAX_HEIGHT: f32 = 312.0;
const PROMPT_MAX_HEIGHT: f32 = 180.0;
const ERROR_ITEMS_MAX_HEIGHT: f32 = 148.0;
const COPIED_DURATION_SECS: f64 = 2.5;
const LABEL_WIDTH: f32 = 96.0;
const MEASURING: &str = "Calculating…";
const SUMMARY_NAMES: usize = 3;
const OPEN_WITH_LIST: &str = "open-with-list";
const OPEN_WITH_SEARCH: &str = "open-with-search";
const OPEN_WITH_PAGE: usize = 8;
const SEND_ROW_HEIGHT: f32 = 34.0;
const SEND_ROW_GAP: f32 = 2.0;

fn close(s: &mut Ui) {
    s.dialog = None;
}

fn base(key: &str, title: &str, width: f32) -> Dialog {
    Dialog::new(key.to_owned(), title.to_owned())
        .open(true)
        .width(width)
        .fit()
        .body_padded(true)
        .on_close(close)
}

fn stop_and_leave(s: &mut Ui) {
    s.dialog = None;
    s.leaving = Some(crate::state::Leaving::Stopping {
        since: std::time::Instant::now(),
    });
    s.cancelling_jobs.extend(s.jobs.iter().map(|job| job.id));
    s.services.put_down_all();
}

pub fn keep_field_focused(s: &Ui, tx: &mut rune::Tx) -> bool {
    let typing = matches!(
        s.dialog,
        Some(
            DialogState::Compress { .. }
                | DialogState::BatchRename { .. }
                | DialogState::ExtractTo { .. }
                | DialogState::Password { .. }
                | DialogState::Unlock { .. }
                | DialogState::PluginInput { .. }
                | DialogState::LocalSendPin { .. }
                | DialogState::ConnectServer(_)
        )
    );
    let strayed = typing && tx.focused() == Some(CLOSE_KEY) && !tx.focus_visible();
    if strayed {
        tx.focus(FIELD_KEY, false);
    }
    strayed
}

fn cancel_button(k: &Kit) -> El {
    Button::new("Cancel")
        .variant(ButtonVariant::Neutral)
        .on_press(close)
        .build(k)
        .press_scale(crate::view::PRESS_SCALE)
}

fn action_button(
    k: &Kit,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn(&mut Ui) + 'static,
) -> El {
    let button = Button::new(label.to_owned())
        .variant(variant)
        .disabled(!enabled)
        .on_press(on_press)
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
    if matches!(variant, ButtonVariant::Danger) {
        button.no_press_on_return()
    } else {
        button.press_on_return()
    }
}

fn footer(buttons: Vec<El>) -> El {
    let mut footer = row().w_full().justify_end().items_center().gap(GAP_TIGHT);
    for button in buttons {
        footer = footer.child(button);
    }
    footer
}

fn confirm_footer(
    k: &Kit,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
    on_press: impl Fn(&mut Ui) + 'static,
) -> El {
    footer(vec![
        cancel_button(k),
        action_button(k, label, variant, enabled, on_press),
    ])
}

fn question_footer(k: &Kit, label: &str, on_press: impl Fn(&mut Ui) + 'static) -> El {
    footer(vec![
        cancel_button(k),
        action_button(k, label, ButtonVariant::Submit, true, on_press).autofocus(),
    ])
}

fn replace_save(k: &Kit, layer: &mut Vec<El>, paths: Vec<std::path::PathBuf>) {
    let summary = match paths.as_slice() {
        [only] => file_name(only),
        many => format!("{} files", many.len()),
    };
    let detail = if paths.len() == 1 {
        "Saving will replace the existing file."
    } else {
        "Saving will replace the existing files."
    };
    base("confirm-replace", "Replace File?", WIDTH_NARROW)
        .on_close(|s: &mut Ui| {
            s.dialog = None;
            if let Some(c) = s.chooser.as_mut() {
                c.cancel_replace();
            }
        })
        .child(
            body()
                .child(body_text(k, summary))
                .child(muted_text(k, detail)),
        )
        .footer(footer(vec![
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .on_press(actions::cancel_replace_save)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
                .autofocus(),
            action_button(
                k,
                "Replace",
                ButtonVariant::Danger,
                true,
                move |s: &mut Ui| {
                    s.dialog = None;
                    actions::finish_chooser(s, Some(&paths));
                },
            ),
        ]))
        .build(k, layer);
}

fn body() -> El {
    col().w_full().gap(GAP)
}

fn body_text(k: &Kit, value: impl Into<String>) -> El {
    text(value.into())
        .font(k.ty.ui)
        .color(k.c.text_base)
        .max_lines(3)
}

fn muted_text(k: &Kit, value: impl Into<String>) -> El {
    text(value.into())
        .font(k.ty.text_small)
        .color(k.c.text_muted)
        .max_lines(3)
}

fn checked(k: &Kit, label: &str, problem: Option<&str>, control: El) -> El {
    rune_kit::Field::new()
        .label(label)
        .error_opt(problem)
        .control(control)
        .build(k)
}

fn labeled(k: &Kit, label: &str, child: El) -> El {
    checked(k, label, None, child)
}

pub fn checkbox_label(
    k: &Kit,
    label: impl Into<String>,
) -> impl FnOnce(rune::TextStyle, rune::Color) -> El + 'static {
    let (color, label) = (k.c.text_base, label.into());
    move |style, _| text(label).font(style).color(color)
}

fn error_callout(k: &Kit, message: &str) -> El {
    Callout::danger().description(message.to_owned()).build(k)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn interrupts(dialog: &DialogState) -> bool {
    match dialog {
        DialogState::Conflict { .. } | DialogState::IncomingTransfer { .. } => true,
        DialogState::RemoteAuth { form, .. } => form.is_question(),
        _ => false,
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    if !s.dialog.as_ref().is_some_and(interrupts) {
        cx.press_on_return();
    }
    let Some(dialog) = &s.dialog else {
        return;
    };
    let k = crate::view::kit_for(s, cx);
    match dialog {
        DialogState::BatchRename { .. } => batch_rename(s, cx, layer),
        DialogState::ConfirmDelete {
            targets, no_trash, ..
        } => {
            let summary = match targets.as_slice() {
                [only] => file_name(&only.path),
                many => format!("{} items", many.len()),
            };
            base("confirm-delete", "Delete Permanently", WIDTH_NARROW)
                .child(body().child(body_text(k, summary)).child(muted_text(
                    k,
                    if *no_trash {
                        "There is no Trash here. This can't be undone."
                    } else {
                        "This can't be undone."
                    },
                )))
                .footer(confirm_footer(
                    k,
                    "Delete Permanently",
                    ButtonVariant::Danger,
                    !targets.is_empty(),
                    actions::confirm_delete,
                ))
                .build(k, layer);
        }
        DialogState::ReplaceSave(paths) => replace_save(k, layer, paths.clone()),
        DialogState::EmptyTrash { targets, size } => {
            let count = targets.len();
            let empty = targets.is_empty();
            let content = if empty {
                body().child(body_text(k, "Trash is empty."))
            } else {
                body()
                    .child(body_text(
                        k,
                        format!(
                            "{count} {}, {}",
                            if count == 1 { "item" } else { "items" },
                            format_size(*size)
                        ),
                    ))
                    .child(muted_text(k, "This can't be undone."))
            };
            base("empty-trash", "Empty Trash", WIDTH_NARROW)
                .child(content)
                .footer(confirm_footer(
                    k,
                    "Empty Trash",
                    ButtonVariant::Danger,
                    !empty,
                    actions::confirm_empty_trash,
                ))
                .build(k, layer);
        }
        DialogState::RestoreItem(entry) => {
            let folder = entry
                .real_path()
                .and_then(Path::parent)
                .map(tally_core::location::display_local);
            base("restore-item", "Restore from Trash?", WIDTH_NARROW)
                .child(
                    body().child(body_text(k, entry.name.to_string())).children(
                        folder.map(|folder| muted_text(k, format!("Goes back to {folder}"))),
                    ),
                )
                .footer(question_footer(k, "Restore", actions::confirm_restore))
                .build(k, layer);
        }
        DialogState::ClearRecent => base("clear-recent", "Clear Recent", WIDTH_NARROW)
            .child(body().child(body_text(
                k,
                "This clears the recent list for all apps. Your files stay where they are.",
            )))
            .footer(confirm_footer(
                k,
                "Clear Recent",
                ButtonVariant::Danger,
                true,
                actions::confirm_clear_recent,
            ))
            .build(k, layer),
        DialogState::Properties {
            entry,
            info,
            measured,
        } => properties(s, k, layer, entry, info.as_ref(), *measured),
        DialogState::SelectionProperties => selection_properties(s, k, layer),
        DialogState::Conflict {
            conflict,
            apply_to_all,
        } => conflict_dialog(s, cx, layer, conflict, *apply_to_all),
        DialogState::Password {
            edit,
            wrong,
            action,
        } => {
            let input = TextInput::new(edit)
                .width(None)
                .secure()
                .label("Archive password")
                .placeholder("Password")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Password { edit, .. }) => edit,
                    _ => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_archive_password(s))
                .build(k)
                .key(FIELD_KEY);
            base("archive-password", "Archive Password", WIDTH_NARROW)
                .description(file_name(action.archive()))
                .child(
                    body().child(
                        rune_kit::Field::new()
                            .error_opt(wrong.then_some("Wrong password"))
                            .control(input)
                            .build(k),
                    ),
                )
                .footer(confirm_footer(
                    k,
                    "Unlock",
                    ButtonVariant::Submit,
                    true,
                    actions::confirm_archive_password,
                ))
                .build(k, layer);
        }
        DialogState::RemoteAuth { id, form } => remote_auth(form.as_ref(), *id, k, layer),
        DialogState::Compress { .. } => compress(s, cx, layer),
        DialogState::ExtractTo { .. } => extract_to(s, cx, layer),
        DialogState::Unlock { .. } => unlock(s, cx, layer),
        DialogState::Eject { drive } => {
            let content = body().child(body_text(k, drive.name.clone()));
            let content = if drive_waiting(s, drive) {
                content.child(eject_waits(k))
            } else {
                content.child(muted_text(k, "Close any open files first."))
            };
            eject(s, k, layer, "eject-drive", drive, content);
        }
        DialogState::Quit => {
            let working = s.services.working();
            let mut buttons = vec![cancel_button(k)];
            if working {
                buttons.push(action_button(
                    k,
                    "Pause and Quit",
                    ButtonVariant::Neutral,
                    true,
                    stop_and_leave,
                ));
                buttons.push(
                    action_button(
                        k,
                        "Finish in Background",
                        ButtonVariant::Submit,
                        true,
                        |s| {
                            s.dialog = None;
                            s.leaving = Some(crate::state::Leaving::Background);
                            s.services.close_others(s.id);
                        },
                    )
                    .key(QUIT_KEY)
                    .autofocus(),
                );
            } else {
                buttons.push(
                    action_button(k, "Quit", ButtonVariant::Submit, true, stop_and_leave)
                        .key(QUIT_KEY)
                        .autofocus(),
                );
            }
            let message = if working {
                "File operations are still running."
            } else {
                "File operations have finished."
            };
            base(
                "quit",
                "Quit Tally?",
                if working { WIDTH_WIDE } else { WIDTH_NARROW },
            )
            .child(body().child(body_text(k, message)))
            .footer(footer(buttons))
            .build(k, layer);
        }
        DialogState::EjectTrash { drive, count, size } => {
            let items = crate::browser::items_label(*count as u64, false);
            let content = body()
                .child(body_text(k, drive.name.clone()))
                .child(body_text(
                    k,
                    format!("{items} in this drive's Trash, {}.", format_size(*size)),
                ))
                .child(muted_text(k, "They stay in Trash after ejecting."))
                .children(drive_waiting(s, drive).then(|| eject_waits(k)));
            eject(s, k, layer, "eject-drive-trash", drive, content);
        }
        DialogState::EjectWarning { drive, error } => {
            let queued = drive_waiting(s, drive);
            let drive_for_info = drive.clone();
            let sanitized = crate::diagnostics::sanitize_text(error);
            let raw_error = error.clone();
            let content = body()
                .child(body_text(k, drive.name.clone()))
                .child(error_callout(k, &sanitized))
                .child(muted_text(
                    k,
                    "This drive's Trash could not be checked. Items are left untouched.",
                ))
                .children(queued.then(|| eject_waits(k)));
            base("eject-drive-warning", "Eject Drive", WIDTH_NARROW)
                .child(content)
                .footer(footer(vec![
                    cancel_button(k).autofocus(),
                    action_button(
                        k,
                        "More Info",
                        ButtonVariant::Neutral,
                        true,
                        move |s: &mut Ui| {
                            let target = format!(
                                "{} ({})",
                                drive_for_info.name,
                                drive_for_info.device.display()
                            );
                            let mut report = crate::diagnostics::ErrorReport::new(
                                "Could not check drive Trash before ejecting",
                                raw_error.clone(),
                            )
                            .operation("Eject Check")
                            .target(target);
                            if let Some(mount) = &drive_for_info.mountpoint {
                                report.push_item(Some(mount), raw_error.clone());
                            } else {
                                report.push_item(Some(&drive_for_info.device), raw_error.clone());
                            }
                            actions::open_error_report(s, report);
                        },
                    ),
                    eject_button(k, drive, queued),
                ]))
                .build(k, layer);
        }
        DialogState::OpenWith { .. } => open_with(s, cx, layer),
        DialogState::PluginInput {
            input, edit, error, ..
        } => plugin_input(s, cx, layer, input, edit, error.as_deref()),
        DialogState::Drop { paths, dest } => {
            let content = body().child(body_text(k, summarize(paths))).child(
                text(format!("to {}", dest.display()))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .truncate_middle(),
            );
            base("drop", "Copy or Move", WIDTH_NARROW)
                .child(content)
                .footer(footer(vec![
                    cancel_button(k),
                    action_button(k, "Copy", ButtonVariant::Neutral, true, |s: &mut Ui| {
                        actions::confirm_drop(s, true)
                    }),
                    action_button(k, "Move", ButtonVariant::Submit, true, |s: &mut Ui| {
                        actions::confirm_drop(s, false)
                    })
                    .autofocus(),
                ]))
                .build(k, layer);
        }
        DialogState::ErrorDetails {
            report,
            copy_state,
            copy_error,
        } => error_details(k, layer, report, copy_state, copy_error.as_deref()),
        DialogState::LocalSendPin {
            peer, edit, wrong, ..
        } => localsend_pin(k, layer, &peer.alias, edit, *wrong),
        DialogState::IncomingTransfer { offer, dest } => incoming_transfer(k, layer, offer, dest),
        DialogState::ConnectServer(form) => connect_server(k, layer, form),
        DialogState::SendFilesTo(dialog) => send_files_to(k, layer, dialog),
    }
}

fn error_details(
    k: &Kit,
    layer: &mut Vec<El>,
    report: &crate::diagnostics::ErrorReport,
    copy_state: &rune_kit::CopyButtonState,
    copy_error: Option<&str>,
) {
    let mut callout = Callout::danger().title(report.title.clone());
    if !report.summary.is_empty() && report.summary != report.title {
        callout = callout.child(
            text(report.summary.clone())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .wrap_anywhere()
                .selectable(true)
                .w_full(),
        );
    }
    let mono_value = |value: String| {
        text(value)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .wrap_anywhere()
            .selectable(true)
            .w_full()
    };
    let mut details = list();
    if let Some(operation) = &report.operation {
        details = details.item("Operation", operation.clone());
    }
    if let Some(location) = &report.location {
        details = details.item_el("Location", mono_value(location.clone()));
    }
    if let Some(target) = &report.target {
        details = details.item_el("Target", mono_value(target.clone()));
    }
    details = details
        .item("Time", report.timestamp.clone())
        .item("App", report.environment_summary());

    let mut content = body().child(callout.build(k)).child(details.build(k));

    if !report.items.is_empty() {
        let mut rows = col().role("list").label("Affected items").w_full();
        for (idx, item) in report.items.iter().enumerate() {
            if idx > 0 {
                rows = rows.child(Divider::horizontal().build(k));
            }
            let a11y_title = match &item.path {
                Some(path) => format!("{path}: {}", item.message),
                None => item.message.clone(),
            };
            let path_text = item.path.clone();
            let msg_text = item.message.clone();
            let mono_font = k.ty.mono;
            let small_font = k.ty.text_small;
            let muted_color = k.c.text_muted;
            let row_item = ListRow::new(a11y_title)
                .key(format!("error-item-{idx}"))
                .control_size(ControlSize::Small)
                .title_with(move |_, ink| {
                    let mut entry = col().w_full().gap(GAP_LABEL);
                    if let Some(path) = path_text {
                        entry = entry.child(
                            text(path)
                                .font(mono_font)
                                .color(ink)
                                .wrap_anywhere()
                                .selectable(true)
                                .w_full(),
                        );
                    }
                    entry.child(
                        text(msg_text)
                            .font(small_font)
                            .color(muted_color)
                            .wrap_anywhere()
                            .selectable(true)
                            .w_full(),
                    )
                })
                .build(k);
            rows = rows.child(row_item);
        }
        if report.hidden_items > 0 {
            rows = rows.child(Divider::horizontal().build(k)).child(
                ListRow::new(format!("… and {} more", report.hidden_items))
                    .key("error-items-more")
                    .control_size(ControlSize::Small)
                    .build(k),
            );
        }
        let radius = k.radius.md;
        let items_surface = col()
            .key("error-items-box")
            .w_full()
            .max_h(ERROR_ITEMS_MAX_HEIGHT)
            .padding(GAP_LABEL)
            .radius(radius)
            .clip_rounded(radius)
            .fill(k.c.bg_base)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(rows);
        content = content.child(labeled(
            k,
            "Affected items",
            k.elevate(items_surface, k.elevation.input()),
        ));
    }

    let prompt = report.prompt();
    let prompt_box = CodeView::new(&prompt)
        .label("Diagnostic prompt")
        .line_numbers(false)
        .wrap_anywhere(true)
        .max_height(PROMPT_MAX_HEIGHT)
        .padding(GAP, GAP_TIGHT)
        .scroll_bar(true)
        .build(k)
        .key("error-prompt-preview");
    content = content.child(labeled(k, "Diagnostic prompt", prompt_box));
    if let Some(err) = copy_error {
        content = content.child(
            Callout::danger()
                .role("alert")
                .description(err.to_owned())
                .build(k),
        );
    }

    let copied = copy_state.is_copied();
    let copy_button = {
        let mut btn = Button::new(if copied { "Copied" } else { "Copy Prompt" })
            .variant(ButtonVariant::Submit)
            .help("Copy the sanitized diagnostic prompt to the clipboard")
            .on_press(move |_: &mut Ui, tx: &mut rune::Tx| {
                tx.copy_then(prompt.clone(), |s: &mut Ui, result, tx| {
                    if let Some(DialogState::ErrorDetails {
                        copy_state,
                        copy_error,
                        ..
                    }) = &mut s.dialog
                    {
                        match result {
                            Ok(()) => {
                                *copy_error = None;
                                copy_state.trigger_tx(COPIED_DURATION_SECS, tx);
                                tx.announce("Copied", rune::LiveRegion::Polite);
                            }
                            Err(err) => {
                                copy_state.reset();
                                *copy_error = Some(format!("Could not copy to clipboard: {err}"));
                            }
                        }
                    }
                });
            });
        if copied {
            let icon_size = k.text_size(14.0);
            btn = btn.leading(rune::icon(&lucide::CHECK, icon_size).color(k.c.submit_icon));
        } else {
            btn = btn.icon(&lucide::COPY);
        }
        btn.build(k)
            .press_scale(crate::view::PRESS_SCALE)
            .key("copy-prompt-button")
    };

    base("error-details", "Error Details", WIDTH_ERROR)
        .body_scrollable(true)
        .child(content)
        .footer(footer(vec![
            Button::new("Close")
                .variant(ButtonVariant::Neutral)
                .on_press(close)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
            copy_button,
        ]))
        .build(k, layer);
}

fn drive_waiting(s: &Ui, drive: &Drive) -> bool {
    let waiting = match drive.root_uri() {
        Some(root) => s.services.removal_waiting(Path::new(root)),
        None => s.services.removal_waiting(&drive.device),
    };
    waiting || crate::sidebar::drive_has_active_job(s, drive)
}

fn eject_waits(k: &Kit) -> El {
    Callout::warning()
        .title("Operations in progress")
        .description("Ejecting will wait until active file operations on this drive finish.")
        .build(k)
}

fn eject_button(k: &Kit, drive: &Drive, queued: bool) -> El {
    let drive = drive.clone();
    action_button(
        k,
        if queued { "Queue Eject" } else { "Eject" },
        ButtonVariant::Submit,
        true,
        move |s: &mut Ui| {
            actions::eject_drive(s, drive.clone());
            s.dialog = None;
        },
    )
}

fn eject(s: &Ui, k: &Kit, layer: &mut Vec<El>, key: &'static str, drive: &Drive, content: El) {
    base(key, "Eject Drive", WIDTH_NARROW)
        .child(content)
        .footer(footer(vec![
            cancel_button(k).autofocus(),
            eject_button(k, drive, drive_waiting(s, drive)),
        ]))
        .build(k, layer);
}

fn remote_auth(form: &crate::auth::Form, id: u64, k: &Kit, layer: &mut Vec<El>) {
    let mut fields = body()
        .child(
            text(form.message().to_owned())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .max_lines(6),
        )
        .child(
            text(form.location().to_owned())
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .truncate_middle(),
        );
    let user_focus = form.needs_user() && form.user().text.is_empty();
    let domain_focus = !user_focus && form.needs_domain() && form.domain().text.is_empty();
    let password_focus = !user_focus && !domain_focus && form.needs_password();
    if form.needs_user() {
        let mut input = TextInput::new(form.user())
            .width(None)
            .label("Username")
            .placeholder("Username")
            .on_edit(crate::auth::user_mut)
            .on_submit(|s: &mut Ui, _| crate::auth::submit(s));
        if user_focus {
            input = input.autofocus();
        }
        fields = fields.child(labeled(k, "Username", input.build(k).key("auth-user")));
    }
    if form.needs_domain() {
        let mut input = TextInput::new(form.domain())
            .width(None)
            .label("Domain")
            .placeholder("Domain")
            .on_edit(crate::auth::domain_mut)
            .on_submit(|s: &mut Ui, _| crate::auth::submit(s));
        if domain_focus {
            input = input.autofocus();
        }
        fields = fields.child(labeled(k, "Domain", input.build(k).key("auth-domain")));
    }
    if form.needs_password() {
        let mut input = TextInput::new(form.password())
            .width(None)
            .secure()
            .label("Password")
            .placeholder("Password")
            .on_edit(crate::auth::password_mut)
            .on_submit(|s: &mut Ui, _| crate::auth::submit(s));
        if password_focus {
            input = input.autofocus();
        }
        fields = fields.child(labeled(k, "Password", input.build(k).key("auth-password")));
    }
    if let Some(selected) = form.save_index() {
        let options = crate::auth::SAVE_OPTIONS.map(|(label, _)| label);
        fields = fields.child(labeled(
            k,
            "Remember password",
            SegmentedControl::new(&options, Some(selected))
                .label("Remember password")
                .width(None)
                .on_pick(move |s: &mut Ui, index, _| {
                    if let Some(DialogState::RemoteAuth { id: current, form }) = &mut s.dialog
                        && *current == id
                    {
                        form.select_save(index);
                    }
                })
                .build(k),
        ));
    }
    if let Some(error) = form.error() {
        fields = fields.child(error_callout(k, error));
    }
    let mut buttons = vec![
        Button::new("Cancel")
            .variant(ButtonVariant::Neutral)
            .on_press(crate::auth::cancel)
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
            .press_on_return(),
    ];
    if form.is_question() {
        for (index, label) in form.choices().iter().enumerate() {
            let lower = label.to_ascii_lowercase();
            if lower.contains("cancel") || lower.contains("abort") {
                continue;
            }
            buttons.push(
                Button::new(label.clone())
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut Ui| crate::auth::choose(s, index))
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE)
                    .no_press_on_return(),
            );
        }
    } else {
        if form.offers_anonymous() {
            buttons.push(
                Button::new("Continue Anonymously")
                    .variant(ButtonVariant::Neutral)
                    .on_press(crate::auth::submit_anonymous)
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            );
        }
        buttons.push(
            Button::new(form.accept())
                .variant(ButtonVariant::Submit)
                .on_press(crate::auth::submit)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        );
    }
    Dialog::new(format!("remote-auth-{id}"), form.title().to_owned())
        .open(true)
        .width(if form.is_question() {
            WIDTH_WIDE
        } else {
            WIDTH_NARROW
        })
        .fit()
        .body_padded(true)
        .child(fields)
        .footer(footer(buttons))
        .on_close(crate::auth::cancel)
        .build(k, layer);
}

fn summarize(paths: &[PathBuf]) -> String {
    let names = paths
        .iter()
        .take(SUMMARY_NAMES)
        .map(|p| file_name(p))
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > SUMMARY_NAMES {
        format!("{names} and {} more", paths.len() - SUMMARY_NAMES)
    } else {
        names
    }
}

fn divider(k: &Kit) -> El {
    el().w_full().h(1.0).fill(k.c.border_muted)
}

fn list() -> DescriptionList {
    DescriptionList::new()
        .label_width(LABEL_WIDTH)
        .selectable(true)
        .control_size(rune_kit::ControlSize::Regular)
        .row_gap(GAP_TIGHT)
        .column_gap(GAP)
}

fn properties(
    s: &Ui,
    k: &Kit,
    layer: &mut Vec<El>,
    entry: &tally_core::Entry,
    info: Option<&tally_core::thumbnails::MediaInfo>,
    measured: bool,
) {
    let config = s.services.config();
    let time = |t| format_time(t, config.views.date_format, config.views.time_format);
    let pending = || if measured { "Unknown" } else { MEASURING }.to_owned();

    let header = properties_header(
        k,
        crate::browser::entry_icon(s, entry, HEADER_ICON, false),
        &entry.name,
        entry.known_type_label().unwrap_or_default(),
    );

    let mut general = list().item(
        "Size",
        if entry.is_dir_like() {
            entry
                .folder_size()
                .map(|size| crate::browser::size_label(size, entry.folder().partial))
                .unwrap_or_else(pending)
        } else {
            format_size(entry.size)
        },
    );
    if entry.is_dir_like() {
        general = general.item(
            "Items",
            entry
                .folder_items()
                .map(|items| crate::browser::items_count(items, entry.folder().partial))
                .unwrap_or_else(pending),
        );
    }
    if let Some(info) = info {
        if let (Some(w), Some(h)) = (info.width, info.height) {
            general = general.item("Dimensions", format!("{w} × {h}"));
        }
        if let Some(pages) = info.pages {
            general = general.item("Pages", pages.to_string());
        }
        if let Some(duration) = info.duration {
            general = general.item("Duration", format!("{duration:.1}s"));
        }
        if let Some(codec) = &info.codec {
            general = general.item("Codec", codec.clone());
        }
    }
    let pane = s.pane();
    let (place, folder) = crate::preview::location_fact(pane, entry);
    general = general.item_el(place, path_value(k, std::path::Path::new(&folder)));
    if let Some(target) = &entry.link_target() {
        general = general.item_el("Link target", path_value(k, target));
    }

    let dates = list()
        .item(
            crate::browser::column_label(pane, tally_core::entry::SortKey::Modified),
            time(entry.modified),
        )
        .item("Accessed", time(entry.accessed))
        .item("Created", time(entry.created));

    let access = list()
        .item_mono(
            "Permissions",
            format!("{} ({:o})", entry.permissions(), entry.mode & 0o777),
        )
        .item("Owner", entry.owner())
        .item("Group", entry.group());

    let content = col()
        .w_full()
        .gap(SECTION_GAP)
        .child(header)
        .child(divider(k))
        .child(general.build(k))
        .child(divider(k))
        .child(dates.build(k))
        .child(divider(k))
        .child(access.build(k));
    properties_dialog(k, layer, content);
}

fn selection_properties(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let pane = s.pane();
    let totals = pane.selected_totals();
    let (stack, breakdown) = crate::preview::selection_face(s, pane, HEADER_ICON);
    let mut general = list().item(
        "Size",
        if totals.unmeasured > 0 {
            MEASURING.to_owned()
        } else {
            totals.size_label()
        },
    );
    if pane.search.is_none()
        && let Some(folder) = pane.location.native_path()
    {
        general = general.item_el("Location", path_value(k, folder));
    }
    let content = col()
        .w_full()
        .gap(SECTION_GAP)
        .child(properties_header(
            k,
            stack,
            &format!("{} items selected", totals.count),
            breakdown,
        ))
        .child(divider(k))
        .child(general.build(k));
    properties_dialog(k, layer, content);
}

fn properties_header(k: &Kit, icon: El, name: &str, kind: String) -> El {
    row().w_full().gap(GAP).items_center().child(icon).child(
        col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(GAP_LABEL)
            .child(
                text(name.to_owned())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .w_full()
                    .truncate_middle(),
            )
            .child(
                text(kind)
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .w_full()
                    .truncate(),
            ),
    )
}

fn path_value(k: &Kit, path: &std::path::Path) -> El {
    text(path.display().to_string())
        .font(k.ty.ui)
        .color(k.c.text_base)
        .wrap()
        .wrap_anywhere()
        .w_full()
        .selectable(true)
}

fn properties_dialog(k: &Kit, layer: &mut Vec<El>, content: El) {
    base("properties", "Properties", WIDTH_WIDE)
        .body_scrollable(true)
        .child(content)
        .footer(footer(vec![
            Button::new("Close")
                .variant(ButtonVariant::Neutral)
                .on_press(close)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        ]))
        .build(k, layer);
}

fn conflict_dialog(
    s: &Ui,
    cx: &mut Cx<Ui>,
    layer: &mut Vec<El>,
    conflict: &tally_core::operations::Conflict,
    apply_all: bool,
) {
    let k = crate::view::kit_for(s, cx);
    let name = file_name(&conflict.destination);
    let dest = conflict
        .destination
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let title = if conflict.is_dir {
        "Merge this folder?"
    } else {
        "Replace this file?"
    };
    let content = body()
        .child(
            row()
                .key("conflict-item")
                .focusable(true)
                .no_focus_ring()
                .autofocus()
                .w_full()
                .gap(GAP)
                .items_center()
                .child(if conflict.is_dir {
                    crate::browser::folder_icon(s, &conflict.destination, HEADER_ICON)
                } else {
                    rune::icon(file_icons::file(&name), HEADER_ICON)
                })
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(GAP_LABEL)
                        .child(
                            text(name.clone())
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .truncate_middle(),
                        )
                        .child(
                            text(format!("Already in {dest}"))
                                .font(k.ty.text_small)
                                .color(k.c.text_muted)
                                .truncate_middle(),
                        ),
                ),
        )
        .child(
            Checkbox::new(apply_all)
                .label("Do this for all conflicts")
                .label_with(checkbox_label(k, "Do this for all conflicts"))
                .on_toggle(|s: &mut Ui| {
                    if let Some(DialogState::Conflict { apply_to_all, .. }) = &mut s.dialog {
                        *apply_to_all = !*apply_to_all;
                    }
                })
                .build(k),
        );
    let primary = if conflict.is_dir {
        action_button(k, "Merge", ButtonVariant::Submit, true, |s: &mut Ui| {
            actions::resolve_conflict(s, ConflictChoice::Merge)
        })
    } else {
        action_button(k, "Replace", ButtonVariant::Danger, true, |s: &mut Ui| {
            actions::resolve_conflict(s, ConflictChoice::Replace)
        })
    };
    base("conflict", title, WIDTH_WIDE)
        .child(content)
        .footer(footer(vec![
            action_button(
                k,
                "Cancel",
                ButtonVariant::Ghost,
                true,
                actions::cancel_conflict,
            ),
            action_button(k, "Skip", ButtonVariant::Neutral, true, |s: &mut Ui| {
                actions::resolve_conflict(s, ConflictChoice::Skip)
            }),
            action_button(
                k,
                "Keep Both",
                ButtonVariant::Neutral,
                true,
                |s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::KeepBoth),
            ),
            primary,
        ]))
        .click_outside(false)
        .on_close(actions::cancel_conflict)
        .build(k, layer);
}

fn batch_rename(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::BatchRename {
        find,
        replace,
        regex,
        keep_ext,
        problem,
    }) = &s.dialog
    else {
        return;
    };
    let (find_problem, replace_problem) = match problem {
        Some(RenameProblem::Find(why)) => (Some(why.as_str()), None),
        Some(RenameProblem::Replace(why)) => (None, Some(why.as_str())),
        None => (None, None),
    };
    let content = body()
        .child(checked(
            k,
            "Find",
            find_problem,
            TextInput::new(find)
                .width(None)
                .label("Find")
                .autofocus()
                .invalid(find_problem.is_some())
                .on_change(|s: &mut Ui, _| forget_rename_problem(s))
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::BatchRename { find, .. }) => find,
                    _ => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_batch_rename(s))
                .build(k)
                .key(FIELD_KEY),
        ))
        .child(checked(
            k,
            "Replace with",
            replace_problem,
            TextInput::new(replace)
                .width(None)
                .label("Replace with")
                .invalid(replace_problem.is_some())
                .on_change(|s: &mut Ui, _| forget_rename_problem(s))
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::BatchRename { replace, .. }) => replace,
                    _ => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_batch_rename(s))
                .build(k)
                .key("rename-replace"),
        ))
        .child(
            row()
                .gap(SECTION_GAP)
                .child(
                    Checkbox::new(*regex)
                        .label("Regular expression")
                        .label_with(checkbox_label(k, "Regular expression"))
                        .on_toggle(|s: &mut Ui| {
                            if let Some(DialogState::BatchRename { regex, .. }) = &mut s.dialog {
                                *regex = !*regex;
                            }
                            forget_rename_problem(s);
                        })
                        .build(k),
                )
                .child(
                    Checkbox::new(*keep_ext)
                        .label("Keep extensions")
                        .label_with(checkbox_label(k, "Keep extensions"))
                        .on_toggle(|s: &mut Ui| {
                            if let Some(DialogState::BatchRename { keep_ext, .. }) = &mut s.dialog {
                                *keep_ext = !*keep_ext;
                            }
                            forget_rename_problem(s);
                        })
                        .build(k),
                ),
        );
    base("batch-rename", "Rename Items", WIDTH_WIDE)
        .description(format!("{} items selected", s.pane().selection.len()))
        .child(content)
        .footer(confirm_footer(
            k,
            "Rename",
            ButtonVariant::Submit,
            true,
            actions::confirm_batch_rename,
        ))
        .build(k, layer);
}

fn forget_rename_problem(s: &mut Ui) {
    if let Some(DialogState::BatchRename { problem, .. }) = &mut s.dialog {
        *problem = None;
    }
}

fn compress(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::Compress {
        name,
        format,
        compression,
        password,
        sources,
        error,
    }) = &s.dialog
    else {
        return;
    };
    let formats = ["Zip", "Tar", "Tar.gz", "7z"];
    let format_index = match format {
        ArchiveFormat::Tar => 1,
        ArchiveFormat::TarGz => 2,
        ArchiveFormat::SevenZip => 3,
        _ => 0,
    };
    let presets = ["Fast", "Balanced", "Max", "None"];
    let preset_index = match compression {
        Compression::Fast => 0,
        Compression::Balanced => 1,
        Compression::Maximum => 2,
        Compression::None => 3,
    };
    let mut content = body()
        .child(labeled(
            k,
            "Name",
            TextInput::new(name)
                .width(None)
                .label("Name")
                .autofocus()
                .select_all_on_focus(true)
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Compress { name, .. }) => name,
                    _ => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_compress(s))
                .build(k)
                .key(FIELD_KEY),
        ))
        .child(labeled(
            k,
            "Format",
            SegmentedControl::new(&formats, Some(format_index))
                .label("Format")
                .width(None)
                .on_pick(|s: &mut Ui, index, _| {
                    if let Some(DialogState::Compress {
                        name,
                        format,
                        password,
                        error,
                        ..
                    }) = &mut s.dialog
                    {
                        let previous = format!(".{}", format.label().to_ascii_lowercase());
                        *format = match index {
                            0 => ArchiveFormat::Zip,
                            1 => ArchiveFormat::Tar,
                            2 => ArchiveFormat::TarGz,
                            _ => ArchiveFormat::SevenZip,
                        };
                        if let Some(stem) = name.text.strip_suffix(&previous) {
                            name.replace_text(format!(
                                "{stem}.{}",
                                format.label().to_ascii_lowercase()
                            ));
                        }
                        if *format != ArchiveFormat::SevenZip {
                            password.replace_text("");
                        }
                        *error = None;
                    }
                })
                .build(k),
        ))
        .child(labeled(
            k,
            "Compression",
            SegmentedControl::new(&presets, Some(preset_index))
                .label("Compression")
                .width(None)
                .on_pick(|s: &mut Ui, index, _| {
                    if let Some(DialogState::Compress { compression, .. }) = &mut s.dialog {
                        *compression = match index {
                            0 => Compression::Fast,
                            1 => Compression::Balanced,
                            2 => Compression::Maximum,
                            _ => Compression::None,
                        };
                    }
                })
                .build(k),
        ));
    if *format == ArchiveFormat::SevenZip {
        content = content.child(labeled(
            k,
            "Password",
            TextInput::new(password)
                .width(None)
                .secure()
                .label("Password")
                .placeholder("Optional")
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Compress { password, .. }) => password,
                    _ => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_compress(s))
                .build(k)
                .key("compress-password"),
        ));
    }
    if let Some(error) = error {
        content = content.child(error_callout(k, error));
    }
    base("compress", "Compress", WIDTH_WIDE)
        .description(match sources.as_slice() {
            [only] => file_name(only),
            many => format!("{} items", many.len()),
        })
        .child(content)
        .footer(confirm_footer(
            k,
            "Compress",
            ButtonVariant::Submit,
            true,
            actions::confirm_compress,
        ))
        .build(k, layer);
}

fn extract_to(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::ExtractTo { path, archive, .. }) = &s.dialog else {
        return;
    };
    let input = TextInput::new(path)
        .width(None)
        .label("Folder")
        .autofocus()
        .select_all_on_focus(true)
        .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
            Some(DialogState::ExtractTo { path, .. }) => path,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| actions::confirm_extract_to(s))
        .build(k)
        .key(FIELD_KEY);
    base("extract-to", "Extract", WIDTH_WIDE)
        .description(file_name(archive))
        .child(body().child(labeled(k, "Folder", input)))
        .footer(confirm_footer(
            k,
            "Extract",
            ButtonVariant::Submit,
            true,
            actions::confirm_extract_to,
        ))
        .build(k, layer);
}

fn unlock(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::Unlock { drive, edit, error }) = &s.dialog else {
        return;
    };
    let input = TextInput::new(edit)
        .width(None)
        .secure()
        .label("Drive password")
        .placeholder("Password")
        .autofocus()
        .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
            Some(DialogState::Unlock { edit, .. }) => edit,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| actions::confirm_unlock(s))
        .build(k)
        .key(FIELD_KEY);
    let content = body().child(
        rune_kit::Field::new()
            .error_opt(error.clone())
            .control(input)
            .build(k),
    );
    base("unlock-drive", "Unlock Drive", WIDTH_NARROW)
        .description(drive.name.clone())
        .child(content)
        .footer(confirm_footer(
            k,
            "Unlock",
            ButtonVariant::Submit,
            true,
            actions::confirm_unlock,
        ))
        .build(k, layer);
}

fn filtered_apps(s: &Ui) -> Vec<AppEntry> {
    let query = s.open_with_filter.text.trim().to_lowercase();
    s.open_with_apps
        .iter()
        .filter(|app| {
            query.is_empty()
                || app.name.to_lowercase().contains(&query)
                || app
                    .comment
                    .as_deref()
                    .is_some_and(|c| c.to_lowercase().contains(&query))
        })
        .cloned()
        .collect()
}

pub(crate) fn dismiss_open_with(s: &mut Ui) {
    s.open_with_filter = rune::TextEdit::new("");
    s.open_with_selected = 0;
    s.dialog = None;
}

fn launch_app(s: &mut Ui, app: &AppEntry) {
    let paths = match &s.dialog {
        Some(DialogState::OpenWith { paths }) => paths.clone(),
        _ => return,
    };
    let app = app.clone();
    s.services.offload(
        s.id,
        move || (tally_core::xdg::launch_app(&app, &paths), app, paths),
        |s, _, (launched, app, paths)| {
            let Err(e) = launched else { return };
            let cause = crate::diagnostics::root_cause(&e);
            let mut report = crate::diagnostics::ErrorReport::new("Could not open", cause.clone())
                .operation(format!("Open with {}", app.name))
                .location(&s.pane().location);
            for path in &paths {
                report.push_item(Some(path), cause.clone());
            }
            actions::error_toast(s, report);
        },
    );
    dismiss_open_with(s);
}

fn open_selected(s: &mut Ui) {
    let apps = filtered_apps(s);
    let index = s.open_with_selected.min(apps.len().saturating_sub(1));
    if let Some(app) = apps.get(index) {
        launch_app(s, app);
    }
}

fn app_row_key(app: &AppEntry) -> String {
    format!("app-{}", app.id)
}

fn open_with_key(s: &mut Ui, ev: &KeyEvent, tx: &mut rune::Tx) -> bool {
    let apps = filtered_apps(s);
    let last = apps.len().saturating_sub(1);
    let current = s.open_with_selected.min(last);
    let next = match &ev.key {
        Key::Down => (current + 1).min(last),
        Key::Up => current.saturating_sub(1),
        Key::PageDown => (current + OPEN_WITH_PAGE).min(last),
        Key::PageUp => current.saturating_sub(OPEN_WITH_PAGE),
        _ => return false,
    };
    s.open_with_selected = next;
    if let Some(app) = apps.get(next) {
        tx.scroll_into_view_in(OPEN_WITH_LIST, app_row_key(app));
    }
    true
}

fn app_icon_el(s: &Ui, name: Option<&str>) -> El {
    if let Some(name) = name {
        let image = s
            .services
            .images()
            .themed_icon(&[name], None, APP_ICON, 2.0);
        if !image.is_not_found() {
            return el()
                .size(APP_ICON, APP_ICON)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
        }
    }
    el().size(APP_ICON, APP_ICON)
        .child(rune::icon(&lucide::APP_WINDOW, APP_ICON - 4.0))
}

fn open_with(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::OpenWith { .. }) = &s.dialog else {
        return;
    };
    let apps = filtered_apps(s);
    let selected = s.open_with_selected.min(apps.len().saturating_sub(1));

    let active = apps.get(selected).map(app_row_key);
    let search = TextInput::new(&s.open_with_filter)
        .width(None)
        .label("Search applications")
        .placeholder("Search applications")
        .leading_icon(&lucide::SEARCH)
        .autofocus()
        .auto_complete(rune::AutoComplete::List)
        .active_descendant(active)
        .on_edit(|s: &mut Ui| &mut s.open_with_filter)
        .on_change(|s: &mut Ui, _| s.open_with_selected = 0)
        .on_key(open_with_key)
        .on_submit(|s: &mut Ui, _| open_selected(s))
        .build(k)
        .key(OPEN_WITH_SEARCH);

    let mut rows = col()
        .key(OPEN_WITH_LIST)
        .role("listbox")
        .label("Applications")
        .focus_group()
        .w_full()
        .gap(2.0);
    for (index, app) in apps.iter().enumerate() {
        let is_default = s.open_with_default.as_deref() == Some(app.id.as_str());
        let mut item = ListRow::new(app.name.clone())
            .key(app_row_key(app))
            .leading(app_icon_el(s, app.icon.as_deref()))
            .selected(index == selected)
            .on_press(move |s: &mut Ui, tx: &mut rune::Tx| {
                s.open_with_selected = index;
                tx.focus(OPEN_WITH_SEARCH, false);
            });
        if let Some(comment) = app.comment.as_ref().filter(|c| **c != app.name) {
            item = item.description(comment.clone());
        }
        if is_default {
            item = item
                .trailing_accessory(text("Default").font(k.ty.text_xsmall).color(k.c.text_faint));
        }
        rows = rows.child(item.build(k).on_double_press(open_selected));
    }
    let list = if apps.is_empty() {
        let query = s.open_with_filter.text.trim();
        let title = if s.open_with_apps.is_empty() {
            "No applications for this file type".to_owned()
        } else {
            format!("No applications match \u{201c}{query}\u{201d}")
        };
        col()
            .key("open-with-empty")
            .w_full()
            .h((LIST_MAX_HEIGHT / 2.0).max(s.open_with_height))
            .items_center()
            .justify_center()
            .child(body_text(k, title).live_region(rune::LiveRegion::Polite))
    } else {
        rows.scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h(LIST_MAX_HEIGHT)
        .min_h(s.open_with_height)
        .on_layout(|s: &mut Ui, rect| {
            s.open_with_height = s.open_with_height.max(rect[3].min(LIST_MAX_HEIGHT));
        })
    };

    let primary = action_button(
        k,
        "Open",
        ButtonVariant::Submit,
        !apps.is_empty(),
        open_selected,
    );
    base("open-with", "Open With", WIDTH_WIDE)
        .child(body().child(search).child(list))
        .footer(footer(vec![
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .on_press(dismiss_open_with)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
            primary,
        ]))
        .on_close(dismiss_open_with)
        .build(k, layer);
}

fn plugin_input(
    s: &Ui,
    cx: &mut Cx<Ui>,
    layer: &mut Vec<El>,
    input: &tally_core::plugins::InputDef,
    edit: &rune::TextEdit,
    error: Option<&str>,
) {
    let k = crate::view::kit_for(s, cx);
    let field = TextInput::new(edit)
        .width(None)
        .label(input.label.clone())
        .placeholder(input.placeholder.clone())
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::PluginInput { edit, error, .. }) => {
                *error = None;
                edit
            }
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::plugins::submit_input(s))
        .build(k)
        .key(FIELD_KEY)
        .autofocus();
    let content = body().child(checked(k, &input.label, error, field));
    base("plugin-input", &input.title, WIDTH_NARROW)
        .child(content)
        .footer(confirm_footer(
            k,
            &input.submit,
            ButtonVariant::Submit,
            !edit.text.trim().is_empty(),
            crate::plugins::submit_input,
        ))
        .build(k, layer);
}

fn localsend_pin(k: &Kit, layer: &mut Vec<El>, alias: &str, edit: &rune::TextEdit, wrong: bool) {
    let field = TextInput::new(edit)
        .width(None)
        .label("PIN")
        .autofocus()
        .placeholder("Enter PIN")
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::LocalSendPin { edit, .. }) => edit,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_localsend_pin(s))
        .build(k)
        .key(FIELD_KEY);
    let mut content = body()
        .child(muted_text(
            k,
            format!("{alias} requires a PIN to accept files."),
        ))
        .child(labeled(k, "PIN", field));
    if wrong {
        content = content.child(error_callout(k, "That PIN was not accepted. Try again."));
    }
    base("localsend-pin", "Enter LocalSend PIN", WIDTH_NARROW)
        .child(content)
        .footer(confirm_footer(
            k,
            "Send",
            ButtonVariant::Submit,
            !edit.text.trim().is_empty(),
            crate::nearby::submit_localsend_pin,
        ))
        .build(k, layer);
}

fn incoming_transfer(
    k: &Kit,
    layer: &mut Vec<El>,
    offer: &tally_core::nearby::localsend::IncomingOffer,
    dest: &rune::TextEdit,
) {
    let sender_detail = if offer.sender_model.is_empty() {
        format!("From {} ({})", offer.sender_alias, offer.sender_ip)
    } else {
        format!(
            "From {} · {} ({})",
            offer.sender_alias, offer.sender_model, offer.sender_ip
        )
    };
    let mut files_list = col().w_full().gap(4.0);
    for file in offer.files.iter().take(6) {
        files_list = files_list.child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    text(file.display_name.clone())
                        .font(k.ty.text_small)
                        .color(k.c.text_base)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    text(format_size(file.size))
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted),
                ),
        );
    }
    if offer.files.len() > 6 {
        files_list = files_list.child(muted_text(k, format!("and {} more", offer.files.len() - 6)));
    }
    let dest_field = TextInput::new(dest)
        .width(None)
        .label("Save to")
        .placeholder("Downloads folder")
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::IncomingTransfer { dest, .. }) => dest,
            _ => stray(&mut s.stray),
        })
        .build(k);
    let content = body()
        .child(body_text(k, sender_detail))
        .child(muted_text(k, crate::nearby::offer_summary(offer)))
        .child(
            col()
                .w_full()
                .px(8.0)
                .py(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .child(files_list),
        )
        .child(labeled(k, "Save to", dest_field));
    base("incoming-transfer", "Incoming Files", WIDTH_WIDE)
        .on_close(crate::nearby::decline_incoming_transfer)
        .child(content)
        .footer(footer(vec![
            Button::new("Decline")
                .variant(ButtonVariant::Neutral)
                .on_press(crate::nearby::decline_incoming_transfer)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
                .press_on_return(),
            action_button(
                k,
                "Accept",
                ButtonVariant::Submit,
                true,
                crate::nearby::accept_incoming_transfer,
            )
            .no_press_on_return(),
        ]))
        .build(k, layer);
}

fn connect_server(k: &Kit, layer: &mut Vec<El>, form: &crate::nearby::ConnectForm) {
    use tally_core::nearby::connect::ServerProtocol;

    let labels: Vec<&str> = ServerProtocol::ALL.iter().map(|p| p.label()).collect();
    let active_idx = ServerProtocol::ALL
        .iter()
        .position(|&p| p == form.protocol)
        .unwrap_or(0);
    let protocol_picker = SegmentedControl::new(&labels, Some(active_idx))
        .label("Protocol")
        .width(None)
        .on_pick(|s: &mut Ui, index, _| {
            if let Some(DialogState::ConnectServer(form)) = &mut s.dialog
                && let Some(&proto) = ServerProtocol::ALL.get(index)
            {
                form.protocol = proto;
                form.use_tls = matches!(proto, ServerProtocol::WebDav);
                if proto != ServerProtocol::Sftp {
                    form.use_sshfs = false;
                }
                form.error = None;
            }
        })
        .build(k);

    let host_field = TextInput::new(&form.host)
        .width(None)
        .label("Address")
        .autofocus()
        .placeholder("server.local or sftp://user@host/path")
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::ConnectServer(form)) => &mut form.host,
            _ => stray(&mut s.stray),
        })
        .on_change(|s: &mut Ui, _| {
            if let Some(DialogState::ConnectServer(form)) = &mut s.dialog {
                form.error = None;
            }
        })
        .on_blur(|s: &mut Ui, _| {
            if let Some(DialogState::ConnectServer(form)) = &mut s.dialog {
                form.apply_address_input();
            }
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_connect_server(s))
        .build(k)
        .key(FIELD_KEY);

    let port_placeholder = form.protocol.default_port().to_string();
    let port_field = TextInput::new(&form.port)
        .width(None)
        .label("Port")
        .placeholder(port_placeholder)
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::ConnectServer(form)) => &mut form.port,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_connect_server(s))
        .build(k);

    let path_field = TextInput::new(&form.path)
        .width(None)
        .label(form.protocol.path_label())
        .placeholder(form.protocol.path_placeholder())
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::ConnectServer(form)) => &mut form.path,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_connect_server(s))
        .build(k);

    let user_field = TextInput::new(&form.username)
        .width(None)
        .label("Username")
        .placeholder("Optional")
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::ConnectServer(form)) => &mut form.username,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_connect_server(s))
        .build(k);

    let name_field = TextInput::new(&form.name)
        .width(None)
        .label("Name")
        .placeholder("Optional")
        .on_edit(|s: &mut Ui| match &mut s.dialog {
            Some(DialogState::ConnectServer(form)) => &mut form.name,
            _ => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| crate::nearby::submit_connect_server(s))
        .build(k);

    let mut content = body()
        .child(labeled(k, "Protocol", protocol_picker))
        .child(labeled(k, "Address", host_field))
        .child(
            row()
                .w_full()
                .gap(GAP)
                .child(labeled(k, form.protocol.path_label(), path_field).grow(1.0))
                .child(labeled(k, "Port", port_field).w(108.0)),
        )
        .child(
            row()
                .w_full()
                .gap(GAP)
                .child(labeled(k, "Username", user_field).grow(1.0))
                .child(labeled(k, "Name", name_field).grow(1.0)),
        );

    if form.protocol.supports_tls_toggle() {
        let tls_label = if form.protocol == ServerProtocol::WebDav {
            "Use HTTPS (davs)"
        } else {
            "Use TLS (ftps)"
        };
        content = content.child(
            Checkbox::new(form.use_tls)
                .label(tls_label)
                .label_with(checkbox_label(k, tls_label))
                .on_toggle(|s: &mut Ui| {
                    if let Some(DialogState::ConnectServer(form)) = &mut s.dialog {
                        form.use_tls = !form.use_tls;
                    }
                })
                .build(k),
        );
    }

    if form.protocol == ServerProtocol::Sftp && form.sshfs_available {
        content = content.child(
            Checkbox::new(form.use_sshfs)
                .label("Mount as local folder (sshfs)")
                .label_with(checkbox_label(k, "Mount as local folder (sshfs)"))
                .on_toggle(|s: &mut Ui| {
                    if let Some(DialogState::ConnectServer(form)) = &mut s.dialog {
                        form.use_sshfs = !form.use_sshfs;
                    }
                })
                .build(k),
        );
    }

    content = content.child(
        Checkbox::new(form.save_bookmark)
            .label("Save in Sidebar")
            .label_with(checkbox_label(k, "Save in Sidebar"))
            .on_toggle(|s: &mut Ui| {
                if let Some(DialogState::ConnectServer(form)) = &mut s.dialog {
                    form.save_bookmark = !form.save_bookmark;
                }
            })
            .build(k),
    );

    if let Some(err) = &form.error {
        content = content.child(error_callout(k, err));
    }

    base("connect-server", "Connect to Server", WIDTH_WIDE)
        .child(content)
        .footer(confirm_footer(
            k,
            "Connect",
            ButtonVariant::Submit,
            !form.host.text.trim().is_empty(),
            crate::nearby::submit_connect_server,
        ))
        .build(k, layer);
}

fn send_files(s: &Ui) -> Option<&crate::nearby::SendFilesDialog> {
    match &s.dialog {
        Some(DialogState::SendFilesTo(dialog)) => Some(dialog),
        _ => None,
    }
}

fn send_file_row(
    k: &'static Kit,
    dialog: &crate::nearby::SendFilesDialog,
    entry: &crate::nearby::SendFileChoice,
) -> El {
    let allows_folders = dialog.target.allows_folders();
    let checked = dialog.selected.contains(&entry.path);
    let path = entry.path.clone();
    let open_path = entry.path.clone();
    let is_dir = entry.is_dir;
    let glyph = if is_dir {
        &lucide::FOLDER
    } else {
        &lucide::FILE_TEXT
    };
    let mut row_el = row()
        .w_full()
        .h(SEND_ROW_HEIGHT)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(k.radius.md)
        .fill(if checked {
            crate::shade::active_row(k)
        } else {
            rune::Color::TRANSPARENT
        });
    if !is_dir || allows_folders {
        let toggle_path = path.clone();
        row_el = row_el.child(
            Checkbox::new(checked)
                .label(entry.name.clone())
                .hide_label()
                .on_toggle(move |s: &mut Ui| {
                    crate::nearby::toggle_send_file_selection(s, toggle_path.clone());
                })
                .build(k),
        );
    } else {
        row_el = row_el.child(el().w(16.0));
    }
    row_el = row_el
        .child(rune::icon(glyph, 16.0).color(k.c.icon_muted))
        .child(
            text(entry.name.clone())
                .font(k.ty.ui_compact)
                .color(k.c.text_base)
                .grow(1.0)
                .truncate(),
        );
    if is_dir {
        row_el = row_el.child(
            Button::new("Open")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| {
                    crate::nearby::browse_send_files_folder(s, open_path.clone());
                })
                .build(k),
        );
    } else {
        row_el = row_el.child(
            text(format_size(entry.size))
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    }
    let click_path = path.clone();
    let row_el = row_el.on_press(move |s: &mut Ui| {
        if is_dir {
            crate::nearby::browse_send_files_folder(s, click_path.clone());
        } else {
            crate::nearby::toggle_send_file_selection(s, click_path.clone());
        }
    });
    k.interactive(row_el)
}

fn send_files_to(k: &'static Kit, layer: &mut Vec<El>, dialog: &crate::nearby::SendFilesDialog) {
    use rune_kit::{IconButton, IconButtonVariant, ScrollBar};

    let target_name = dialog.target.label().to_string();
    let allows_folders = dialog.target.allows_folders();
    let count = dialog.selected.len();
    let parent = dialog.folder.parent().map(Path::to_path_buf);

    let nav_bar = row()
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            IconButton::new(&lucide::ARROW_UP)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .help("Parent Folder")
                .disabled(parent.is_none())
                .on_press(move |s: &mut Ui| {
                    if let Some(p) = parent.clone() {
                        crate::nearby::browse_send_files_folder(s, p);
                    }
                })
                .build(k),
        )
        .child(
            text(tally_core::location::display_local(&dialog.folder))
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .grow(1.0)
                .truncate_middle(),
        );

    let mut list = col()
        .w_full()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .max_h(280.0);

    if dialog.loading {
        list = list.child(
            row()
                .w_full()
                .py(20.0)
                .gap(8.0)
                .justify_center()
                .items_center()
                .child(rune_kit::Spinner::new().size(14.0).build(k))
                .child(muted_text(k, "Loading folder…")),
        );
    } else if let Some(err) = &dialog.error {
        list = list.child(error_callout(k, err));
    } else if dialog.entries.is_empty() {
        list = list.child(
            row()
                .w_full()
                .py(20.0)
                .justify_center()
                .child(muted_text(k, "This folder is empty.")),
        );
    } else {
        list = list.child(
            col()
                .key("send-files-rows")
                .w_full()
                .gap(SEND_ROW_GAP)
                .growth(GrowthSpec::default())
                .virtual_rows_key_with(
                    dialog.entries.len(),
                    SEND_ROW_HEIGHT,
                    |s: &Ui, i, emit| {
                        if let Some(entry) = send_files(s).and_then(|d| d.entries.get(i)) {
                            emit(&format!("send-pick-{}", entry.path.display()));
                        }
                    },
                    move |s: &Ui, i| {
                        send_files(s)
                            .and_then(|d| Some(send_file_row(k, d, d.entries.get(i)?)))
                            .unwrap_or_else(el)
                    },
                )
                .virtual_rows_version(dialog.generation),
        );
    }

    let send_label = if count == 0 {
        "Send".to_string()
    } else if count == 1 {
        "Send 1 Item".to_string()
    } else {
        format!("Send {count} Items")
    };

    let mut content = body().child(nav_bar).child(
        col()
            .w_full()
            .px(4.0)
            .py(4.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                list.key("send-files-list")
                    .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k)),
            ),
    );
    if !allows_folders {
        content = content.child(muted_text(k, "Taildrop sends files only."));
    }

    let title = format!("Send Files to {target_name}");
    base("send-files-to", &title, WIDTH_WIDE)
        .child(content)
        .footer(confirm_footer(
            k,
            &send_label,
            ButtonVariant::Submit,
            count > 0,
            crate::nearby::submit_send_files_dialog,
        ))
        .build(k, layer);
}
