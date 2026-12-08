use std::path::PathBuf;

use rune::{Cx, El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Checkbox, Dialog, Kit, SegmentedControl, TextInput};
use rune_theme_opencode::icons;

use tally_core::archive::ArchiveFormat;
use tally_core::entry::{format_size, format_time};
use tally_core::operations::ConflictChoice;

use crate::actions;
use crate::state::{Dialog as DialogState, PendingArchive, Ui};

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let Some(dialog) = &s.dialog else {
        if let Some((_, conflict, _reply, apply)) = s.conflicts.first() {
            conflict_dialog(s, cx, layer, conflict, *apply);
        }
        return;
    };
    let k = crate::view::kit_for(s, cx);
    match dialog {
        DialogState::NewFolder { edit, parent } => {
            let edit_el = TextInput::new(edit)
                .label("Folder name")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::NewFolder { edit, .. }) => edit,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_new_folder(s))
                .build(&k);
            Dialog::new("new-folder", "New Folder")
                .open(true)
                .description(format!("in {}", parent.display_path()))
                .width(420.0)
                .fit()
                .child(edit_el)
                .footer(footer(
                    &k,
                    "Create",
                    ButtonVariant::Submit,
                    |s: &mut Ui| actions::confirm_new_folder(s),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::NewFile { edit, parent } => {
            let edit_el = TextInput::new(edit)
                .label("File name")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::NewFile { edit, .. }) => edit,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_new_file(s))
                .build(&k);
            Dialog::new("new-file", "New File")
                .open(true)
                .description(format!("in {}", parent.display_path()))
                .width(420.0)
                .fit()
                .child(edit_el)
                .footer(footer(
                    &k,
                    "Create",
                    ButtonVariant::Submit,
                    |s: &mut Ui| actions::confirm_new_file(s),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::Rename { edit, original, .. } => {
            let edit_el = TextInput::new(edit)
                .label(format!("Rename {original}"))
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Rename { edit, .. }) => edit,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_rename(s))
                .build(&k);
            Dialog::new("rename", "Rename")
                .open(true)
                .width(440.0)
                .fit()
                .child(edit_el)
                .footer(footer(
                    &k,
                    "Rename",
                    ButtonVariant::Submit,
                    |s: &mut Ui| actions::confirm_rename(s),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::BatchRename { .. } => batch_rename(s, cx, layer),
        DialogState::ConfirmDelete { paths, permanent } => {
            let title = if *permanent {
                "Delete Permanently"
            } else {
                "Move to Trash"
            };
            let names = paths
                .iter()
                .take(6)
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string())
                })
                .collect::<Vec<_>>()
                .join(", ");
            let more = if paths.len() > 6 {
                format!(" and {} more", paths.len() - 6)
            } else {
                String::new()
            };
            let description = if *permanent {
                format!("{names}{more} will be removed permanently. This cannot be undone.")
            } else {
                format!("{names}{more} will be moved to Trash. You can undo this.")
            };
            let permanent = *permanent;
            Dialog::new("confirm-delete", title)
                .description(description)
                .width(460.0)
                .fit()
                .footer(confirm_footer(
                    &k,
                    if permanent { "Delete" } else { "Trash" },
                    permanent,
                    move |s: &mut Ui| actions::confirm_delete(s, permanent),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::EmptyTrash { count, size } => {
            let description = if *count == 0 {
                "Trash is already empty.".to_string()
            } else {
                format!(
                    "{count} items ({}) will be removed permanently. This cannot be undone.",
                    format_size(*size)
                )
            };
            Dialog::new("empty-trash", "Empty Trash")
                .open(true)
                .description(description)
                .width(440.0)
                .fit()
                .footer(confirm_footer(
                    &k,
                    "Empty Trash",
                    *count > 0,
                    |s: &mut Ui| actions::confirm_empty_trash(s),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::Properties { entry, info } => properties(s, &k, layer, entry, info.as_ref()),
        DialogState::Conflict {
            conflict,
            apply_to_all,
        } => conflict_dialog(s, cx, layer, conflict, *apply_to_all),
        DialogState::Password { action, edit } => {
            let title = match action {
                PendingArchive::Extract { .. } => "Archive Password",
                PendingArchive::Browse { .. } => "Archive Password",
            };
            let edit_el = TextInput::new(edit)
                .secure()
                .label("Password")
                .placeholder("Password")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Password { edit, .. }) => edit,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_archive_password(s))
                .build(&k);
            Dialog::new("archive-password", title)
                .open(true)
                .description("This archive is encrypted.")
                .width(420.0)
                .fit()
                .child(edit_el)
                .footer(footer(
                    &k,
                    "Unlock",
                    ButtonVariant::Submit,
                    |s: &mut Ui| actions::confirm_archive_password(s),
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::Compress { .. } => compress(s, cx, layer),
        DialogState::ExtractTo { .. } => extract_to(s, cx, layer),
        DialogState::Unlock { .. } => unlock(s, cx, layer),
        DialogState::Eject { drive } => {
            Dialog::new("eject-drive", "Eject Drive")
                .open(true)
                .description(format!(
                    "Remove {} safely. Any open files on it must be closed first.",
                    drive.name
                ))
                .width(440.0)
                .fit()
                .footer(footer(
                    &k,
                    "Eject",
                    ButtonVariant::Submit,
                    {
                        let drive = drive.clone();
                        move |s: &mut Ui| {
                            actions::eject_drive(s, drive.clone());
                            s.dialog = None;
                        }
                    },
                    |s: &mut Ui| s.dialog = None,
                ))
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
        DialogState::OpenWith { .. } => open_with(s, cx, layer),
        DialogState::Scripts { paths } => scripts(s, cx, layer, paths),
        DialogState::Drop { paths, dest } => {
            Dialog::new("drop", "Move or Copy")
                .open(true)
                .description(format!("{} items into {}", paths.len(), dest.display()))
                .width(430.0)
                .fit()
                .footer(
                    row()
                        .w_full()
                        .justify_end()
                        .gap(8.0)
                        .child(
                            Button::new("Cancel")
                                .variant(ButtonVariant::Ghost)
                                .on_press(|s: &mut Ui| s.dialog = None)
                                .build(&k),
                        )
                        .child(
                            Button::new("Copy")
                                .variant(ButtonVariant::Neutral)
                                .on_press(|s: &mut Ui| actions::confirm_drop(s, true))
                                .build(&k),
                        )
                        .child(
                            Button::new("Move")
                                .variant(ButtonVariant::Submit)
                                .on_press(|s: &mut Ui| actions::confirm_drop(s, false))
                                .build(&k),
                        ),
                )
                .on_close(|s: &mut Ui| s.dialog = None)
                .build(&k, layer);
        }
    }
}

fn footer(
    k: &Kit,
    action: &str,
    variant: ButtonVariant,
    on_action: impl Fn(&mut Ui) + 'static,
    on_cancel: impl Fn(&mut Ui) + Clone + 'static,
) -> El {
    let cancel = Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .on_press(on_cancel.clone())
        .build(k);
    let submit = Button::new(action)
        .variant(variant)
        .on_press(on_action)
        .build(k);
    row()
        .w_full()
        .justify_end()
        .gap(8.0)
        .child(cancel)
        .child(submit)
}

fn confirm_footer(
    k: &Kit,
    action: &str,
    danger: bool,
    on_action: impl Fn(&mut Ui) + 'static,
    on_cancel: impl Fn(&mut Ui) + Clone + 'static,
) -> El {
    let cancel = Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .on_press(on_cancel)
        .build(k);
    let submit = Button::new(action)
        .variant(if danger {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Submit
        })
        .on_press(on_action)
        .build(k);
    row()
        .w_full()
        .justify_end()
        .gap(8.0)
        .child(cancel)
        .child(submit)
}

fn properties(
    s: &Ui,
    k: &Kit,
    layer: &mut Vec<El>,
    entry: &tally_core::Entry,
    info: Option<&tally_core::thumbnails::MediaInfo>,
) {
    let config = s.services.config();
    let mut body = col().w_full().gap(8.0);
    body = body
        .child(
            text(entry.name.clone())
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(fact(k, "Kind", entry.type_label()))
        .child(fact(
            k,
            "Size",
            if entry.is_dir_like() {
                entry
                    .folder_size
                    .map(format_size)
                    .unwrap_or_else(|| "Calculating…".into())
            } else {
                format_size(entry.size)
            },
        ))
        .child(fact(
            k,
            "Modified",
            format_time(
                entry.modified,
                config.views.date_format,
                config.views.time_format,
            ),
        ))
        .child(fact(
            k,
            "Accessed",
            format_time(
                entry.accessed,
                config.views.date_format,
                config.views.time_format,
            ),
        ))
        .child(fact(
            k,
            "Created",
            format_time(
                entry.created,
                config.views.date_format,
                config.views.time_format,
            ),
        ))
        .child(fact(
            k,
            "Permissions",
            format!("{} ({:o})", entry.permissions(), entry.mode & 0o777),
        ))
        .child(fact(
            k,
            "Owner",
            format!("{}:{}", entry.owner(), entry.group()),
        ))
        .child(fact(k, "Location", entry.path.display().to_string()));
    if let Some(target) = &entry.link_target {
        body = body.child(fact(k, "Link target", target.display().to_string()));
    }
    if let Some(info) = info {
        if let (Some(w), Some(h)) = (info.width, info.height) {
            body = body.child(fact(k, "Dimensions", format!("{w} × {h} px")));
        }
        if let Some(pages) = info.pages {
            body = body.child(fact(k, "Pages", pages.to_string()));
        }
        if let Some(duration) = info.duration {
            body = body.child(fact(k, "Duration", format!("{:.1}s", duration)));
        }
        if let Some(codec) = &info.codec {
            body = body.child(fact(k, "Codec", codec.clone()));
        }
    }
    if entry.is_dir_like() {
        body = body.child(fact(
            k,
            "Items",
            entry
                .folder_items
                .map(|n| n.to_string())
                .unwrap_or_else(|| "Calculating…".into()),
        ));
    }
    Dialog::new("properties", "Properties")
        .open(true)
        .width(520.0)
        .fit()
        .child(body)
        .footer(
            row().w_full().justify_end().child(
                Button::new("Close")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut Ui| s.dialog = None)
                    .build(k),
            ),
        )
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(k, layer);
}

fn fact(k: &Kit, label: &str, value: String) -> El {
    row()
        .w_full()
        .gap(10.0)
        .child(
            text(label.to_owned())
                .w(96.0)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
        .child(
            text(value)
                .font(k.ty.text_xsmall)
                .color(k.c.text_base)
                .grow(1.0)
                .max_lines(3),
        )
}

fn conflict_dialog(
    s: &Ui,
    cx: &mut Cx<Ui>,
    layer: &mut Vec<El>,
    conflict: &tally_core::operations::Conflict,
    apply_all: bool,
) {
    let k = crate::view::kit_for(s, cx);
    let source = conflict
        .source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dest = conflict
        .destination
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let body = col().w_full().gap(12.0).child(
        text(format!("“{source}” already exists in {dest}."))
            .font(k.ty.ui)
            .color(k.c.text_base)
            .max_lines(3),
    );
    let buttons = row()
        .w_full()
        .justify_end()
        .gap(8.0)
        .child(
            Button::new("Skip")
                .variant(ButtonVariant::Ghost)
                .on_press(move |s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::Skip))
                .build(&k),
        )
        .child(
            Button::new("Keep Both")
                .variant(ButtonVariant::Neutral)
                .on_press(move |s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::KeepBoth))
                .build(&k),
        )
        .child(if conflict.is_dir {
            Button::new("Merge")
                .variant(ButtonVariant::Submit)
                .on_press(move |s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::Merge))
                .build(&k)
        } else {
            Button::new("Replace")
                .variant(ButtonVariant::Danger)
                .on_press(move |s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::Replace))
                .build(&k)
        });
    Dialog::new("conflict", "Replace this item?")
        .open(true)
        .width(480.0)
        .fit()
        .child(body)
        .child(
            Checkbox::new(apply_all)
                .label("Apply to all remaining conflicts")
                .on_toggle(|s: &mut Ui| {
                    if let Some(DialogState::Conflict { apply_to_all, .. }) = &mut s.dialog {
                        *apply_to_all = !*apply_to_all;
                    }
                })
                .build(&k),
        )
        .footer(buttons)
        .click_outside(false)
        .on_close(|s: &mut Ui| actions::resolve_conflict(s, ConflictChoice::Skip))
        .build(&k, layer);
}

fn batch_rename(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::BatchRename {
        find,
        replace,
        regex,
        keep_ext,
    }) = &s.dialog
    else {
        return;
    };
    let body = col()
        .w_full()
        .gap(10.0)
        .child(
            TextInput::new(find)
                .label("Find")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::BatchRename { find, .. }) => find,
                    _ => unreachable!(),
                })
                .build(&k),
        )
        .child(
            TextInput::new(replace)
                .label("Replace")
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::BatchRename { replace, .. }) => replace,
                    _ => unreachable!(),
                })
                .build(&k),
        )
        .child(
            row()
                .gap(12.0)
                .child(
                    Checkbox::new(*regex)
                        .label("Regular expression")
                        .on_toggle(|s: &mut Ui| {
                            if let Some(DialogState::BatchRename { regex, .. }) = &mut s.dialog {
                                *regex = !*regex;
                            }
                        })
                        .build(&k),
                )
                .child(
                    Checkbox::new(*keep_ext)
                        .label("Keep extensions")
                        .on_toggle(|s: &mut Ui| {
                            if let Some(DialogState::BatchRename { keep_ext, .. }) = &mut s.dialog {
                                *keep_ext = !*keep_ext;
                            }
                        })
                        .build(&k),
                ),
        )
        .child(
            text(format!("{} items selected", s.pane().selection.len()))
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    Dialog::new("batch-rename", "Batch Rename")
        .open(true)
        .width(500.0)
        .fit()
        .child(body)
        .footer(footer(
            &k,
            "Rename",
            ButtonVariant::Submit,
            |s: &mut Ui| actions::confirm_batch_rename(s),
            |s: &mut Ui| s.dialog = None,
        ))
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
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
        ArchiveFormat::Zip => 0,
        ArchiveFormat::Tar => 1,
        ArchiveFormat::TarGz => 2,
        ArchiveFormat::SevenZip => 3,
        _ => 0,
    };
    let presets = ["Fast", "Balanced", "Max", "None"];
    let preset_index = match compression {
        tally_core::archive::Compression::Fast => 0,
        tally_core::archive::Compression::Balanced => 1,
        tally_core::archive::Compression::Maximum => 2,
        tally_core::archive::Compression::None => 3,
    };
    let body = col()
        .w_full()
        .gap(10.0)
        .child(
            TextInput::new(name)
                .label("Archive name")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Compress { name, .. }) => name,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_compress(s))
                .build(&k),
        )
        .child(text("Format").font(k.ty.text_xsmall).color(k.c.text_muted))
        .child(
            SegmentedControl::new(&formats, Some(format_index))
                .on_pick(|s: &mut Ui, index, _| {
                    if let Some(DialogState::Compress { format, .. }) = &mut s.dialog {
                        *format = match index {
                            0 => ArchiveFormat::Zip,
                            1 => ArchiveFormat::Tar,
                            2 => ArchiveFormat::TarGz,
                            _ => ArchiveFormat::SevenZip,
                        };
                    }
                })
                .build(&k),
        )
        .child(
            text("Compression")
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
        .child(
            SegmentedControl::new(&presets, Some(preset_index))
                .on_pick(|s: &mut Ui, index, _| {
                    if let Some(DialogState::Compress { compression, .. }) = &mut s.dialog {
                        *compression = match index {
                            0 => tally_core::archive::Compression::Fast,
                            1 => tally_core::archive::Compression::Balanced,
                            2 => tally_core::archive::Compression::Maximum,
                            _ => tally_core::archive::Compression::None,
                        };
                    }
                })
                .build(&k),
        )
        .child(
            TextInput::new(password)
                .secure()
                .placeholder("Password (optional)")
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Compress { password, .. }) => password,
                    _ => unreachable!(),
                })
                .build(&k),
        )
        .child(
            text(format!("{} items selected", sources.len()))
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    let body = if let Some(error) = error {
        body.child(
            rune_kit::Callout::new()
                .variant(rune_kit::CalloutVariant::Danger)
                .description(error.clone())
                .build(&k),
        )
    } else {
        body
    };
    Dialog::new("compress", "Compress")
        .open(true)
        .width(500.0)
        .fit()
        .child(body)
        .footer(footer(
            &k,
            "Compress",
            ButtonVariant::Submit,
            |s: &mut Ui| actions::confirm_compress(s),
            |s: &mut Ui| s.dialog = None,
        ))
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
}

fn extract_to(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::ExtractTo { path, .. }) = &s.dialog else {
        return;
    };
    let body = col().w_full().gap(10.0).child(
        TextInput::new(path)
            .label("Extract to folder")
            .autofocus()
            .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                Some(DialogState::ExtractTo { path, .. }) => path,
                _ => unreachable!(),
            })
            .on_submit(|s: &mut Ui, _| actions::confirm_extract_to(s))
            .build(&k),
    );
    Dialog::new("extract-to", "Extract To")
        .open(true)
        .width(480.0)
        .fit()
        .child(body)
        .footer(footer(
            &k,
            "Extract",
            ButtonVariant::Submit,
            |s: &mut Ui| actions::confirm_extract_to(s),
            |s: &mut Ui| s.dialog = None,
        ))
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
}

fn unlock(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::Unlock { drive, edit, error }) = &s.dialog else {
        return;
    };
    let mut body = col()
        .w_full()
        .gap(10.0)
        .child(
            text(format!("Unlock {}", drive.name))
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(
            TextInput::new(edit)
                .secure()
                .label("Passphrase")
                .autofocus()
                .on_edit(|s: &mut Ui| match s.dialog.as_mut() {
                    Some(DialogState::Unlock { edit, .. }) => edit,
                    _ => unreachable!(),
                })
                .on_submit(|s: &mut Ui, _| actions::confirm_unlock(s))
                .build(&k),
        );
    if let Some(error) = error {
        body = body.child(
            rune_kit::Callout::new()
                .variant(rune_kit::CalloutVariant::Danger)
                .description(error.clone())
                .build(&k),
        );
    }
    Dialog::new("unlock-drive", "Unlock Drive")
        .open(true)
        .width(440.0)
        .fit()
        .child(body)
        .footer(footer(
            &k,
            "Unlock",
            ButtonVariant::Submit,
            |s: &mut Ui| actions::confirm_unlock(s),
            |s: &mut Ui| s.dialog = None,
        ))
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
}

fn open_with(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) {
    let k = crate::view::kit_for(s, cx);
    let Some(DialogState::OpenWith { paths }) = &s.dialog else {
        return;
    };
    let apps = s.open_with_apps.clone();
    let mut list = col().w_full().gap(2.0);
    let mut found = false;
    for app in apps {
        found = true;
        let paths = paths.clone();
        let app_name = app.name.clone();
        let app_comment = app
            .comment
            .clone()
            .filter(|c| c != &app.name)
            .unwrap_or_default();
        let app_icon = app.icon.clone();
        list = list.child(
            row()
                .w_full()
                .h(36.0)
                .px(10.0)
                .gap(8.0)
                .items_center()
                .radius(k.radius.sm)
                .hover(k.c.hover)
                .on_press(move |s: &mut Ui| {
                    if let Err(e) = tally_core::xdg::launch_app(&app, &paths, None) {
                        actions::toast(s, "Could not open", Some(e.to_string()));
                    }
                    s.dialog = None;
                })
                .child(app_icon_el(s, app_icon.as_deref()))
                .child(text(app_name).font(k.ty.ui_compact).color(k.c.text_base))
                .child(
                    text(app_comment)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate()
                        .grow(1.0),
                ),
        );
    }
    if !found {
        list = list.child(
            text("No applications found")
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }
    Dialog::new("open-with", "Open With")
        .open(true)
        .width(520.0)
        .height(420.0)
        .body_scrollable(true)
        .child(list)
        .footer(
            row().w_full().justify_end().child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Ui| s.dialog = None)
                    .build(&k),
            ),
        )
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
}

fn scripts(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, paths: &[PathBuf]) {
    let k = crate::view::kit_for(s, cx);
    let scripts = tally_core::xdg::scripts();
    let mut list = col().w_full().gap(2.0);
    if scripts.is_empty() {
        list = list
            .child(text("No scripts yet").font(k.ty.ui_compact).color(k.c.text_base))
            .child(text("Put executable scripts in ~/.local/share/tally/scripts; they receive the selected paths as arguments.").font(k.ty.text_xsmall).color(k.c.text_muted).max_lines(3));
    }
    for script in scripts {
        let paths = paths.to_vec();
        let label = script.name.clone();
        list = list.child(
            row()
                .w_full()
                .h(36.0)
                .px(10.0)
                .gap(8.0)
                .items_center()
                .radius(k.radius.sm)
                .hover(k.c.hover)
                .on_press(move |s: &mut Ui| {
                    actions::run_custom_script(s, script.clone(), paths.clone());
                    s.dialog = None;
                })
                .child(rune::icon(&icons::TERMINAL, 16.0))
                .child(text(label).font(k.ty.ui_compact).color(k.c.text_base)),
        );
    }
    Dialog::new("scripts", "Scripts")
        .open(true)
        .width(520.0)
        .height(380.0)
        .body_scrollable(true)
        .child(list)
        .footer(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(
                    Button::new("Open Scripts Folder")
                        .variant(ButtonVariant::Ghost)
                        .on_press(|s: &mut Ui| actions::open_scripts_folder(s))
                        .build(&k),
                )
                .child(
                    Button::new("Close")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut Ui| s.dialog = None)
                        .build(&k),
                ),
        )
        .on_close(|s: &mut Ui| s.dialog = None)
        .build(&k, layer);
}

fn app_icon_el(s: &Ui, name: Option<&str>) -> El {
    if let Some(name) = name {
        let image = s.services.images().themed_icon(&[name], None, 18.0, 2.0);
        if !image.is_not_found() {
            return el()
                .size(18.0, 18.0)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
        }
    }
    rune::icon(&icons::TERMINAL, 16.0)
}
