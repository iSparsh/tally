use std::sync::Arc;

use rune::{Align, Color, Cx, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_kit::{Kit, Spinner};
use rune_theme_opencode::file_icons;

use tally_core::config::{Config, ViewMode};
use tally_core::entry::{Entry, SortKey, format_size, format_time};
use tally_core::location::Location;

use crate::actions;
use crate::state::{Pane, Row, Ui};

pub fn browser(s: &Ui, cx: &mut Cx<Ui>, pane_id: u64, focused: bool) -> El {
    let config = s.services.config();
    let k = crate::view::kit_for(s, cx);
    let Some(pane) = s.find_pane(pane_id) else {
        return el();
    };
    if pane.view == ViewMode::Miller {
        return miller(s, cx, pane, &config, focused);
    }
    let columns = if pane.view == ViewMode::List {
        let width = cx
            .layout_size(&format!("{}-scroll", pane.scroll_key_for()))
            .map_or(760.0, |size| size[0]);
        fitted_columns(&config, width)
    } else {
        Vec::new()
    };
    let header = if pane.view == ViewMode::List {
        list_header(s, &k, &config, &columns)
    } else {
        el()
    };
    let body = if pane.view == ViewMode::Grid {
        grid(s, cx, pane, &k, &config, focused)
    } else {
        list(s, pane, &k, &config, &columns, focused)
    };
    let archive = archive_banner(s, pane, &k).map_or_else(el, |e| e);
    col()
        .key(format!("browser-{pane_id}"))
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base)
        .on_drop_files(move |s: &mut Ui, files, _| actions::drop_files(s, pane_id, None, files))
        .child(archive)
        .child(header)
        .child(body)
}

fn fitted_columns(config: &Config, width: f32) -> Vec<SortKey> {
    let mut available = (width - 16.0 - 160.0).max(0.0);
    let mut columns = Vec::new();
    for key in config.columns.visible_columns() {
        if key == SortKey::Name {
            continue;
        }
        let column = config.columns.width(key).max(48.0) + 8.0;
        if column > available {
            break;
        }
        available -= column;
        columns.push(key);
    }
    columns
}

fn list_header(s: &Ui, k: &Kit, config: &Config, columns: &[SortKey]) -> El {
    let pane = s.pane();
    let mut header = row()
        .key("list-header")
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_muted)
        .fill(k.c.bg_base);
    let name = header_cell(
        "Name",
        SortKey::Name,
        pane.sort.key,
        pane.sort.descending,
        k,
        true,
    );
    header = header.child(name);
    for key in columns.iter().copied() {
        let width = config.columns.width(key).max(48.0);
        let cell = el()
            .w(width)
            .h_full()
            .child(el().w_full().h_full().child(header_cell(
                key.label(),
                key,
                pane.sort.key,
                pane.sort.descending,
                k,
                false,
            )))
            .child(
                el().absolute(width - 3.0, 0.0)
                    .w(6.0)
                    .h_full()
                    .cursor(rune::Cursor::ResizeEw)
                    .on_drag(move |s: &mut Ui, drag, _| match drag.phase {
                        rune::Phase::Down => drag.data = width,
                        rune::Phase::Move => {
                            let next = (drag.data + drag.dx).clamp(64.0, 2048.0);
                            s.services
                                .update_config_silent(move |c| c.columns.set_width(key, next));
                        }
                        rune::Phase::Up => s.services.save_config(),
                    }),
            );
        header = header.child(cell);
    }
    if pane.search.is_some() || pane.location.is_recent() {
        header = header.child(
            el().grow(1.0).min_w(140.0).child(
                text("Location")
                    .font(k.ty.text_xsmall_medium)
                    .color(k.c.text_muted),
            ),
        );
    }
    header
}

fn header_cell(
    label: &str,
    key: SortKey,
    current: SortKey,
    descending: bool,
    k: &Kit,
    grow: bool,
) -> El {
    let active = key == current;
    let mut cell = row()
        .h_full()
        .items_center()
        .gap(4.0)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut Ui| actions::sort_by(s, key))
        .child(
            text(label.to_owned())
                .font(k.ty.text_xsmall_medium)
                .color(if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }),
        );
    if active {
        cell = cell.child(
            text(if descending { "↓" } else { "↑" })
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    }
    if grow {
        cell.grow(1.0).min_w(120.0)
    } else {
        cell.w_full()
    }
}

fn list(_s: &Ui, pane: &Pane, k: &Kit, config: &Config, columns: &[SortKey], focused: bool) -> El {
    if pane.loading && pane.rows.is_empty() {
        return col()
            .w_full()
            .h_full()
            .center()
            .child(Spinner::new().size(18.0).build(k));
    }
    let count = pane.rows.len();
    let row_height = if config.views.density == tally_core::config::Density::Compact {
        29.0
    } else {
        36.0
    };
    let key_prefix = pane.id;
    let icon_size = config.list_icon_size();
    let kit = k.clone();
    let cfg = config.clone();
    let cols = columns.to_vec();
    let rows = col()
        .key(format!("{}-rows", pane.scroll_key_for()))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            row_height,
            move |s: &Ui, i| {
                let pane = s.find_pane(key_prefix);
                match pane.and_then(|p| p.rows.get(i)) {
                    Some(Row::Group(label)) => format!("g{i}-{label}").into(),
                    Some(Row::Entry(index)) => format!(
                        "e{}",
                        pane.and_then(|p| p.entries.get(*index))
                            .map(|e| e.path.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    )
                    .into(),
                    None => format!("x{i}").into(),
                }
            },
            move |s: &Ui, i| {
                let pane = s.find_pane(key_prefix).expect("pane");
                match pane.rows.get(i) {
                    Some(Row::Group(label)) => group_header(label, &kit),
                    Some(Row::Entry(index)) => list_row(
                        s,
                        pane,
                        &pane.entries[*index],
                        &kit,
                        &cfg,
                        &cols,
                        icon_size,
                        focused,
                    ),
                    None => el(),
                }
            },
        );
    if pane.rows.is_empty() && !pane.loading {
        return empty_state(pane, k);
    }
    col()
        .key(format!("{}-scroll", pane.scroll_key_for()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_press(|s: &mut Ui| s.pane_mut().clear_selection())
        .on_wheel(move |s: &mut Ui, ev, _| {
            if ev.mods.cmd || ev.mods.ctrl {
                actions::zoom(s, if ev.dy < 0.0 { 8.0 } else { -8.0 });
                true
            } else {
                false
            }
        })
        .on_drop_files(move |s: &mut Ui, files, _| actions::drop_files(s, key_prefix, None, files))
        .child(rows)
}

fn group_header(label: &str, k: &Kit) -> El {
    col()
        .w_full()
        .h(30.0)
        .justify_end()
        .px(10.0)
        .gap(2.0)
        .child(
            text(label.to_owned())
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        )
        .child(el().h(1.0).w_full().fill(k.c.border_muted))
}

fn list_row(
    s: &Ui,
    pane: &Pane,
    entry: &Entry,
    k: &Kit,
    config: &Config,
    columns: &[SortKey],
    icon_size: f32,
    _focused: bool,
) -> El {
    let path = entry.path.clone();
    let selected = pane.selection.contains(&path);
    let pane_id = pane.id;
    let kit = k.clone();
    let mut r = row()
        .key(format!("{}-row", path.to_string_lossy()))
        .w_full()
        .h(
            if config.views.density == tally_core::config::Density::Compact {
                29.0
            } else {
                36.0
            },
        )
        .px(8.0)
        .gap(8.0)
        .items_center()
        .cursor(rune::Cursor::Default)
        .help(path.display().to_string())
        .fill(if selected {
            k.c.pressed
        } else {
            Color::TRANSPARENT
        })
        .opacity(if crate::clipboard::is_cut(&path) {
            0.55
        } else {
            1.0
        })
        .radius(k.radius.md)
        .on_press_tx({
            let path = path.clone();
            move |s: &mut Ui, tx: &mut Tx| actions::click_entry(s, pane_id, path.clone(), tx.mods())
        })
        .on_double_press_tx({
            let path = path.clone();
            move |s: &mut Ui, tx: &mut Tx| actions::open_entry(s, path.clone(), tx.mods())
        })
        .on_secondary_press({
            let path = path.clone();
            move |s: &mut Ui, point, _| actions::context_for(s, pane_id, Some(path.clone()), point)
        })
        .on_drag({
            let path = path.clone();
            move |s: &mut Ui, drag, _| {
                if drag.phase == rune::Phase::Down {
                    actions::begin_drag(s, pane_id, path.clone());
                }
            }
        })
        .on_drop_files({
            let path = path.clone();
            move |s: &mut Ui, files, _| actions::drop_files(s, pane_id, Some(path.clone()), files)
        })
        .drag_out({
            let path = path.clone();
            move |s: &Ui| {
                let pane = s.find_pane(pane_id)?;
                let mut item = rune::DragItem::new();
                if pane.selection.contains(&path) && pane.selection.len() > 1 {
                    for p in &pane.selection {
                        item = item.file(p);
                    }
                } else {
                    item = item.file(&path);
                }
                Some(item.opaque(kit.c.bg_base))
            }
        });
    if entry.is_dir_like()
        && pane.folder_sizes.get(&path).is_none()
        && config.views.calculate_folder_sizes
    {
        s.services
            .request_folder_size(s.id, path.clone(), config.views.folder_size_limit);
    }
    let name_cell = row()
        .grow(1.0)
        .min_w(120.0)
        .gap(8.0)
        .items_center()
        .child(entry_icon(s, entry, icon_size, false))
        .child(name_text(entry, k, config));
    r = r.child(name_cell);
    for key in columns.iter().copied() {
        let width = config.columns.width(key).max(48.0);
        r = r.child(
            el().w(width).child(
                text(detail_value(entry, key))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .truncate()
                    .align(if matches!(key, SortKey::Size | SortKey::Items) {
                        Align::End
                    } else {
                        Align::Start
                    }),
            ),
        );
    }
    if pane.search.is_some() || pane.location.is_recent() {
        let parent = entry
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        r = r.child(
            el().grow(1.0).min_w(140.0).child(
                text(parent)
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .truncate_middle(),
            ),
        );
    }
    if pane.rename.as_ref().is_some_and(|r| r.target == path) {
        r = r.child(
            rune_kit::TextInput::new(&pane.rename.as_ref().unwrap().edit)
                .on_edit(|s: &mut Ui| &mut s.pane_mut().rename.as_mut().unwrap().edit)
                .on_submit(|s: &mut Ui, _| actions::commit_rename(s))
                .on_key(|s: &mut Ui, ev, _| {
                    if matches!(&ev.key, rune::Key::Escape) {
                        actions::cancel_rename(s);
                        true
                    } else {
                        false
                    }
                })
                .build(k),
        );
    }
    r
}

fn name_text(entry: &Entry, k: &Kit, config: &Config) -> El {
    let mut t = text(entry.name.clone())
        .font(k.ty.ui_compact)
        .color(k.c.text_base);
    t = match config.views.filename_truncation {
        tally_core::config::FilenameTruncation::Middle => t.truncate_middle(),
        tally_core::config::FilenameTruncation::End => t.truncate(),
    };
    t
}

fn grid(s: &Ui, cx: &mut Cx<Ui>, pane: &Pane, k: &Kit, config: &Config, focused: bool) -> El {
    if pane.loading && pane.entries.is_empty() {
        return col()
            .w_full()
            .h_full()
            .center()
            .child(Spinner::new().size(18.0).build(k));
    }
    let width = cx
        .layout_size(&format!("{}-scroll", pane.scroll_key_for()))
        .map_or(900.0, |s| s[0]);
    let base = s.icon_size.unwrap_or(config.views.grid_icon_size);
    let tile_w = (base + 46.0).max(96.0);
    let tile_h = base + 58.0;
    let columns = ((width - 16.0).max(tile_w) / (tile_w + 8.0))
        .floor()
        .max(1.0) as usize;
    if pane.group != tally_core::entry::GroupKey::None {
        return grid_grouped(
            s, pane, k, config, pane.id, tile_w, tile_h, columns, focused,
        );
    }
    let count = pane.order.len();
    let row_count = count.div_ceil(columns);
    let pane_id = pane.id;
    let key_prefix = pane.id;
    let kit = k.clone();
    let cfg = config.clone();
    let rows = col()
        .key(format!("{}-grid-rows", pane.scroll_key_for()))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            row_count,
            tile_h + 8.0,
            move |s: &Ui, row_index| {
                let pane = s.find_pane(key_prefix);
                let first = pane
                    .and_then(|p| {
                        p.order
                            .get(row_index * columns)
                            .and_then(|i| p.entries.get(*i))
                    })
                    .map(|e| e.path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("gr{row_index}-{first}").into()
            },
            move |s: &Ui, row_index| {
                let pane = s.find_pane(key_prefix).expect("pane");
                let mut r = row()
                    .w_full()
                    .h(tile_h + 8.0)
                    .px(8.0)
                    .gap(8.0)
                    .items_start();
                for col_index in 0..columns {
                    let index = row_index * columns + col_index;
                    if let Some(entry) = pane.order.get(index).and_then(|i| pane.entries.get(*i)) {
                        r = r.child(grid_tile(
                            s, pane, entry, &kit, &cfg, tile_w, tile_h, focused,
                        ));
                    }
                }
                r
            },
        );
    if count == 0 && !pane.loading {
        return empty_state(pane, k);
    }
    col()
        .key(format!("{}-scroll", pane.scroll_key_for()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_wheel(move |s: &mut Ui, ev, _| {
            if ev.mods.cmd || ev.mods.ctrl {
                actions::zoom(s, if ev.dy < 0.0 { 8.0 } else { -8.0 });
                true
            } else {
                false
            }
        })
        .on_drop_files(move |s: &mut Ui, files, _| actions::drop_files(s, pane_id, None, files))
        .child(rows)
}

fn grid_tile(
    s: &Ui,
    pane: &Pane,
    entry: &Entry,
    k: &Kit,
    config: &Config,
    width: f32,
    height: f32,
    _focused: bool,
) -> El {
    let path = entry.path.clone();
    let selected = pane.selection.contains(&path);
    let pane_id = pane.id;
    let kit = k.clone();
    let icon_size = s.icon_size.unwrap_or(config.views.grid_icon_size);
    let thumb = pane.thumbnails.get(&path).and_then(|i| i.as_ref());
    if thumb.is_none() && !entry.is_dir_like() {
        s.services.request_thumbnail(
            s.id,
            path.clone(),
            false,
            config.thumbnails.policy,
            config.thumbnails.max_file_mib,
            tally_core::mounts::is_local(&entry.path),
        );
    }
    if entry.is_dir_like()
        && pane.folder_sizes.get(&path).is_none()
        && config.views.calculate_folder_sizes
    {
        s.services
            .request_folder_size(s.id, path.clone(), config.views.folder_size_limit);
    }
    let image = thumb.map(|image| {
        el().size(icon_size, icon_size)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fill)
    });
    let mut tile = col()
        .key(format!("tile-{}", path.to_string_lossy()))
        .size(width, height)
        .padding(6.0)
        .gap(6.0)
        .center()
        .radius(k.radius.md)
        .help(path.display().to_string())
        .fill(if selected {
            k.c.pressed
        } else {
            Color::TRANSPARENT
        })
        .opacity(if crate::clipboard::is_cut(&path) {
            0.55
        } else {
            1.0
        })
        .cursor(rune::Cursor::Default)
        .on_press_tx({
            let path = path.clone();
            move |s: &mut Ui, tx: &mut Tx| actions::click_entry(s, pane_id, path.clone(), tx.mods())
        })
        .on_double_press_tx({
            let path = path.clone();
            move |s: &mut Ui, tx: &mut Tx| actions::open_entry(s, path.clone(), tx.mods())
        })
        .on_secondary_press({
            let path = path.clone();
            move |s: &mut Ui, point, _| actions::context_for(s, pane_id, Some(path.clone()), point)
        })
        .on_drop_files({
            let path = path.clone();
            move |s: &mut Ui, files, _| actions::drop_files(s, pane_id, Some(path.clone()), files)
        })
        .drag_out({
            let path = path.clone();
            move |s: &Ui| {
                let pane = s.find_pane(pane_id)?;
                let mut item = rune::DragItem::new();
                if pane.selection.contains(&path) && pane.selection.len() > 1 {
                    for p in &pane.selection {
                        item = item.file(p);
                    }
                } else {
                    item = item.file(&path);
                }
                Some(item.opaque(kit.c.bg_base))
            }
        });
    let visual = if let Some(image) = image {
        image
    } else {
        el().size(icon_size, icon_size).center().child(entry_icon(
            s,
            entry,
            (icon_size * 0.62).min(64.0),
            true,
        ))
    };
    tile = tile.child(visual);
    let mut label = text(entry.name.clone())
        .font(k.ty.text_small)
        .color(k.c.text_base)
        .center()
        .max_lines(2);
    label = match config.views.filename_truncation {
        tally_core::config::FilenameTruncation::Middle => label.truncate_middle(),
        tally_core::config::FilenameTruncation::End => label,
    };
    tile = tile.child(label);
    if pane.search.is_some() {
        let parent = entry
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        tile = tile.child(
            text(parent)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .center()
                .truncate_middle(),
        );
    }
    let mut captions = Vec::new();
    if config.views.show_size_caption && !entry.is_dir_like() {
        captions.push(format_size(entry.size));
    }
    if config.views.show_type_caption {
        captions.push(entry.type_label());
    }
    if config.views.show_modified_caption {
        captions.push(format_time(
            entry.modified,
            config.views.date_format,
            config.views.time_format,
        ));
    }
    if !captions.is_empty() {
        tile = tile.child(
            text(captions.join(" · "))
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .center()
                .truncate(),
        );
    }
    tile
}

fn entry_icon(s: &Ui, entry: &Entry, size: f32, _large: bool) -> El {
    if s.services.config().appearance.icon_theme == tally_core::config::IconTheme::System {
        let names: Vec<&str> = if entry.is_dir_like() {
            vec!["folder", "inode-directory"]
        } else if entry.is_symlink() {
            vec!["emblem-symbolic-link", "text-x-generic"]
        } else {
            match entry.mime.as_deref().unwrap_or("") {
                mime if mime.starts_with("image/") => vec!["image-x-generic", "text-x-generic"],
                mime if mime.starts_with("video/") => vec!["video-x-generic", "text-x-generic"],
                mime if mime.starts_with("audio/") => vec!["audio-x-generic", "text-x-generic"],
                "application/pdf" => vec!["application-pdf", "x-office-document", "text-x-generic"],
                "application/zip"
                | "application/x-tar"
                | "application/x-7z-compressed"
                | "application/vnd.rar" => vec!["package-x-generic", "text-x-generic"],
                _ => vec!["text-x-generic"],
            }
        };
        let image = s.services.images().themed_icon(&names, None, size, 2.0);
        if !image.is_not_found() {
            return el()
                .size(size, size)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
        }
    }
    let icon = if entry.is_dir_like() {
        file_icons::folder(&entry.name, false)
    } else if entry.is_symlink() {
        file_icons::file("link")
    } else {
        file_icons::file(&entry.name)
    };
    rune::icon(icon, size)
}

pub fn detail_value(entry: &Entry, key: SortKey) -> String {
    match key {
        SortKey::Name => entry.name.clone(),
        SortKey::Type => entry.type_label(),
        SortKey::Size => {
            if entry.is_dir_like() {
                entry.folder_size.map(format_size).unwrap_or_default()
            } else {
                format_size(entry.size)
            }
        }
        SortKey::Modified => {
            let config = crate::services::Services::global().config();
            format_time(
                entry.modified,
                config.views.date_format,
                config.views.time_format,
            )
        }
        SortKey::Accessed => {
            let config = crate::services::Services::global().config();
            format_time(
                entry.accessed,
                config.views.date_format,
                config.views.time_format,
            )
        }
        SortKey::Created => {
            let config = crate::services::Services::global().config();
            format_time(
                entry.created,
                config.views.date_format,
                config.views.time_format,
            )
        }
        SortKey::Owner => entry.owner(),
        SortKey::Group => entry.group(),
        SortKey::Permissions => entry.permissions(),
        SortKey::Location => entry
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        SortKey::Items => entry
            .folder_items
            .map(|n| n.to_string())
            .unwrap_or_default(),
    }
}

fn empty_state(pane: &Pane, k: &Kit) -> El {
    let message = if let Some(error) = &pane.error {
        error.clone()
    } else if pane.filter.is_some() {
        "Nothing matches this filter".into()
    } else if pane.search.is_some() {
        "Nothing matches this search".into()
    } else {
        "This folder is empty".into()
    };
    col()
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 36.0))
        .child(text(message).font(k.ty.ui).color(k.c.text_muted))
}

fn miller(s: &Ui, cx: &mut Cx<Ui>, pane: &Pane, config: &Config, focused: bool) -> El {
    let k = crate::view::kit_for(s, cx);
    if pane.miller.is_empty() {
        return list(s, pane, &k, config, &[], focused);
    }
    let icon_size = config.miller_icon_size();
    let mut columns = row().w_full().h_full().min_h(0.0);
    for (index, column) in pane.miller.iter().enumerate() {
        let width = column.width.max(180.0);
        let title = column.location.title();
        let count = column.entries.len();
        let pane_id = pane.id;
        let kit = k.clone();
        let rows = col()
            .key(format!("miller-{}-{index}-rows", pane.id))
            .w_full()
            .growth(GrowthSpec::default())
            .virtual_rows(
                count,
                30.0,
                move |_s: &Ui, i| format!("miller-{pane_id}-{index}-{i}").into(),
                move |s: &Ui, i| miller_row(s, pane_id, index, i, &kit, icon_size),
            );
        let list_col = col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(rows);
        let active = index + 1 == pane.miller.len();
        columns = columns.child(
            col()
                .key(format!("miller-{}-{index}", pane.id))
                .w(width)
                .min_w(width)
                .max_w(width)
                .h_full()
                .min_h(0.0)
                .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_muted)
                .child(
                    row()
                        .w_full()
                        .h(28.0)
                        .px(10.0)
                        .items_center()
                        .fill(k.c.bg_deep)
                        .child(
                            text(title)
                                .font(k.ty.text_xsmall_medium)
                                .color(if active {
                                    k.c.text_base
                                } else {
                                    k.c.text_muted
                                })
                                .truncate(),
                        ),
                )
                .child(list_col),
        );
    }
    col()
        .key(format!("miller-{}-scroll", pane.id))
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll_x()
        .child(columns)
}

fn miller_row(
    s: &Ui,
    pane_id: u64,
    column_index: usize,
    index: usize,
    k: &Kit,
    icon_size: f32,
) -> El {
    let Some(pane) = s.find_pane(pane_id) else {
        return el();
    };
    let Some(column) = pane.miller.get(column_index) else {
        return el();
    };
    let Some(entry) = column.entries.get(index) else {
        return el();
    };
    let path = entry.path.clone();
    let selected = if column_index + 1 == pane.miller.len() {
        pane.cursor.as_ref() == Some(&path)
    } else {
        column.selection.as_ref() == Some(&path)
    };
    row()
        .key(format!("miller-row-{pane_id}-{column_index}-{index}"))
        .w_full()
        .h(28.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .radius(k.radius.md)
        .hover(k.c.hover)
        .fill(if selected {
            k.c.pressed
        } else {
            Color::TRANSPARENT
        })
        .on_press({
            let location = column.location.clone();
            let path = path.clone();
            move |s: &mut Ui| actions::miller_click(s, location.clone(), path.clone())
        })
        .on_double_press({
            let path = path.clone();
            move |s: &mut Ui| actions::miller_open(s, path.clone())
        })
        .child(entry_icon(s, entry, icon_size, false))
        .child(
            text(entry.name.clone())
                .font(k.ty.ui_compact)
                .color(k.c.text_base)
                .truncate(),
        )
}

enum GridRow {
    Group(String),
    Tiles(Vec<usize>),
}

fn build_grid_rows(pane: &Pane, columns: usize) -> Vec<GridRow> {
    let mut rows = Vec::new();
    let mut tiles = Vec::new();
    for row in &pane.rows {
        match row {
            Row::Group(label) => {
                if !tiles.is_empty() {
                    rows.push(GridRow::Tiles(std::mem::take(&mut tiles)));
                }
                rows.push(GridRow::Group(label.clone()));
            }
            Row::Entry(index) => {
                tiles.push(*index);
                if tiles.len() >= columns {
                    rows.push(GridRow::Tiles(std::mem::take(&mut tiles)));
                }
            }
        }
    }
    if !tiles.is_empty() {
        rows.push(GridRow::Tiles(tiles));
    }
    rows
}

fn grid_grouped(
    _s: &Ui,
    pane: &Pane,
    k: &Kit,
    config: &Config,
    pane_id: u64,
    tile_w: f32,
    tile_h: f32,
    columns: usize,
    focused: bool,
) -> El {
    let grid_rows = Arc::new(build_grid_rows(pane, columns));
    let key_prefix = pane.id;
    let kit = k.clone();
    let cfg = config.clone();
    let source = grid_rows.clone();
    let source_key = grid_rows.clone();
    let heights = grid_rows.clone();
    let rows = col()
        .key(format!("{}-grid-rows", pane.scroll_key_for()))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            grid_rows.len(),
            tile_h + 8.0,
            move |_s: &Ui, index| match source_key.get(index) {
                Some(GridRow::Group(label)) => format!("gg{index}-{label}").into(),
                Some(GridRow::Tiles(items)) => {
                    format!("gt{index}-{}", items.first().copied().unwrap_or(0)).into()
                }
                None => format!("gx{index}").into(),
            },
            move |s: &Ui, index| {
                let pane = s.find_pane(key_prefix).expect("pane");
                match source.get(index) {
                    Some(GridRow::Group(label)) => {
                        row().w_full().px(8.0).child(group_header(label, &kit))
                    }
                    Some(GridRow::Tiles(items)) => {
                        let mut r = row()
                            .w_full()
                            .h(tile_h + 8.0)
                            .px(8.0)
                            .gap(8.0)
                            .items_start();
                        for item in items {
                            if let Some(entry) = pane.entries.get(*item) {
                                r = r.child(grid_tile(
                                    s, pane, entry, &kit, &cfg, tile_w, tile_h, focused,
                                ));
                            }
                        }
                        r
                    }
                    None => el(),
                }
            },
        )
        .virtual_row_heights(move |_s: &Ui, index| match heights.get(index) {
            Some(GridRow::Group(_)) => 30.0,
            Some(GridRow::Tiles(_)) => tile_h + 8.0,
            None => 0.0,
        });
    col()
        .key(format!("{}-scroll", pane.scroll_key_for()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_press(|s: &mut Ui| s.pane_mut().clear_selection())
        .on_wheel(move |s: &mut Ui, ev, _| {
            if ev.mods.cmd || ev.mods.ctrl {
                actions::zoom(s, if ev.dy < 0.0 { 8.0 } else { -8.0 });
                true
            } else {
                false
            }
        })
        .on_drop_files(move |s: &mut Ui, files, _| actions::drop_files(s, pane_id, None, files))
        .child(rows)
}

fn archive_banner(_s: &Ui, pane: &Pane, k: &Kit) -> Option<El> {
    let Location::Archive(a) = &pane.location else {
        return None;
    };
    let catalog =
        tally_core::archive::catalog_with_password(&a.source, pane.archive_password.as_deref())
            .ok()?;
    let files = catalog.members.iter().filter(|m| !m.is_dir).count();
    let label = format!(
        "{} · {} · {} files · {}",
        catalog
            .source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Archive".into()),
        catalog.format.label(),
        files,
        tally_core::entry::format_size(catalog.compressed_size),
    );
    Some(
        row()
            .key("archive-banner")
            .w_full()
            .h(34.0)
            .px(10.0)
            .gap(8.0)
            .items_center()
            .fill(k.c.layer_01)
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
            .child(rune::icon(&rune_theme_opencode::icons::ARCHIVE, 16.0))
            .child(
                text(label)
                    .font(k.ty.text_small)
                    .color(k.c.text_base)
                    .grow(1.0)
                    .truncate(),
            )
            .child(
                rune_kit::Button::new("Extract All")
                    .variant(rune_kit::ButtonVariant::Ghost)
                    .on_press(|s: &mut Ui| actions::extract_here(s))
                    .build(k),
            ),
    )
}
