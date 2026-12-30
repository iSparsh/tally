use rune::{Key, KeyEvent, Mods, PhysicalInput, PhysicalKeyCode};
use tally_core::config::ViewMode;

use super::tests::{Fixture, picker, until};
use crate::state::{Dialog, Ui};

const TAB_LIMIT: usize = 120;

fn ctrl() -> Mods {
    Mods {
        ctrl: true,
        ..Mods::default()
    }
}

fn shift() -> Mods {
    Mods {
        shift: true,
        ..Mods::default()
    }
}

fn focused_name(f: &Fixture) -> String {
    f.rt.elements()
        .into_iter()
        .find(|e| e.focused)
        .and_then(|e| e.label.or(e.accessible_name))
        .unwrap_or_default()
}

fn tab_to(f: &mut Fixture, name: &str) {
    for _ in 0..TAB_LIMIT {
        f.press(Key::Tab);
        if focused_name(f).starts_with(name) {
            return;
        }
    }
    panic!("Tab never reached {name}");
}

fn names_of(f: &Fixture, role: &str) -> Vec<String> {
    f.rt.accessibility_tree()
        .nodes
        .iter()
        .filter(|(_, node)| format!("{:?}", node.role()) == role)
        .map(|(_, node)| node.label().unwrap_or_default().to_owned())
        .collect()
}

fn active_row(f: &Fixture) -> Option<String> {
    let tree = f.rt.accessibility_tree();
    let node = |id| tree.nodes.iter().find(|(at, _)| *at == id).map(|(_, n)| n);
    let focused = node(tree.focus)?;
    let row = focused.active_descendant()?;
    let mut within = focused.children().to_vec();
    while let Some(id) = within.pop() {
        if id == row {
            return node(id)?.label().map(str::to_owned);
        }
        within.extend_from_slice(node(id)?.children());
    }
    None
}

#[test]
fn nothing_behind_an_open_layer_hears_shortcuts() {
    type Open = fn(&mut Fixture);
    let layers: [(&str, Open); 5] = [
        ("context menu", |f| f.press_with(Key::Function(10), shift())),
        ("dialog", |f| {
            let file = f.path("a.txt");
            f.set(|s| crate::actions::open_properties(s, file));
        }),
        ("settings", |f| {
            f.set(|s| crate::actions::show_settings(s, None));
        }),
        ("palette", |f| f.set(crate::palette::open)),
        ("quick look", |f| f.press(Key::Text(" ".into()))),
    ];
    for (layer, open) in layers {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        open(&mut f);
        assert!(f.rt.state.overlay_open(), "{layer} did not open");
        f.press(Key::Delete);
        f.press_with(Key::Delete, shift());
        for command in ['t', 'w', 'l', 'h'] {
            f.press_with(Key::Command(command), ctrl());
        }
        f.press(Key::Function(3));
        let s = &f.rt.state;
        assert!(s.jobs.is_empty(), "{layer}: a file was removed");
        assert!(f.path("a.txt").exists(), "{layer}");
        assert!(
            !matches!(s.dialog, Some(Dialog::ConfirmDelete { .. })),
            "{layer}"
        );
        assert_eq!((s.tabs.len(), s.tab().panes.len()), (1, 1), "{layer}");
        assert!(s.location_edit.is_none(), "{layer}");
        assert!(!s.pane().show_hidden, "{layer}");
        assert!(s.overlay_open(), "{layer} closed");
    }
}

#[test]
fn escape_clears_a_settings_search_before_closing_settings() {
    let mut f = Fixture::new(&["a.txt"]);
    f.set(|s| crate::actions::show_settings(s, None));
    f.type_text("vim");
    f.press(Key::Escape);
    let search = f.rt.state.settings.as_ref().map(|s| s.search.text.clone());
    assert_eq!(search.as_deref(), Some(""));
    f.type_text("vim");
    tab_to(&mut f, "Vim keys");
    f.press(Key::Escape);
    let search = f.rt.state.settings.as_ref().map(|s| s.search.text.clone());
    assert_eq!(search.as_deref(), Some(""));
    f.press(Key::Escape);
    assert!(f.rt.state.settings.is_none());
}

#[test]
fn a_shortcut_being_recorded_keeps_escape_from_a_settings_search() {
    let mut f = Fixture::new(&["a.txt"]);
    f.set(|s| crate::actions::show_settings(s, Some(crate::settings::SHORTCUTS_TAB)));
    f.type_text("back");
    tab_to(&mut f, "Back");
    let recording = |f: &Fixture| {
        f.rt.state
            .settings
            .as_ref()
            .is_some_and(|s| s.recorders.values().any(|r| r.is_recording()))
    };
    for (code, key) in [
        (PhysicalKeyCode::Enter, Key::Enter),
        (PhysicalKeyCode::Escape, Key::Escape),
    ] {
        for pressed in [true, false] {
            let event = PhysicalInput::Key {
                key: code,
                mods: Mods::default(),
                pressed,
                repeat: false,
                text: None,
                consumed_mods: Mods::default(),
            };
            if pressed {
                let key = KeyEvent {
                    key: key.clone(),
                    mods: Mods::default(),
                };
                f.rt.physical_key_input(event, key, None);
            } else {
                f.rt.physical_input(event);
            }
            f.frame();
        }
        assert_eq!(recording(&f), code == PhysicalKeyCode::Enter);
    }
    let search = f.rt.state.settings.as_ref().map(|s| s.search.text.clone());
    assert_eq!(search.as_deref(), Some("back"));
}

#[test]
fn settings_sections_and_pages_open_from_the_keyboard() {
    let mut f = Fixture::new(&["a.txt"]);
    let at = |f: &Fixture| {
        let settings = f.rt.state.settings.as_ref().expect("settings stay open");
        (settings.tab, settings.page.is_some())
    };
    f.set(|s| crate::actions::show_settings(s, None));
    tab_to(&mut f, "General");
    f.press(Key::Down);
    f.press(Key::Enter);
    assert_eq!(at(&f), (1, false));
    let selected: Vec<String> =
        f.rt.accessibility_tree()
            .nodes
            .iter()
            .filter(|(_, node)| format!("{:?}", node.role()) == "Tab")
            .filter(|(_, node)| node.is_selected() == Some(true))
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
    assert_eq!(selected, ["Appearance"]);
    f.press(Key::Up);
    f.press(Key::Text(" ".into()));
    assert_eq!(at(&f), (0, false));

    tab_to(&mut f, "Open Excluded folders");
    f.press(Key::Enter);
    assert_eq!(at(&f), (0, true));
    tab_to(&mut f, "Settings");
    f.press(Key::Enter);
    assert!(!at(&f).1);

    f.set(|s| crate::settings::go(s, crate::settings::PLUGINS_TAB, None));
    tab_to(&mut f, "Open LocalSend");
    f.press(Key::Enter);
    assert_eq!(at(&f), (crate::settings::PLUGINS_TAB, true));
}

#[test]
fn dialog_fields_and_choices_are_named_by_their_captions() {
    let mut f = Fixture::new(&["a.txt"]);
    f.set(|s| crate::actions::run_command(s, "connect-server"));
    assert_eq!(names_of(&f, "RadioGroup").last().unwrap(), "Protocol");
    let fields = names_of(&f, "TextInput");
    assert_eq!(fields, ["Address", "Folder", "Port", "Username", "Name"]);

    f.press(Key::Escape);
    f.set(crate::actions::compress_dialog);
    f.set(|s| {
        if let Some(Dialog::Compress { format, .. }) = &mut s.dialog {
            *format = tally_core::archive::ArchiveFormat::SevenZip;
        }
    });
    let groups = names_of(&f, "RadioGroup");
    assert!(
        groups.ends_with(&["Format".into(), "Compression".into()]),
        "{groups:?}"
    );
    assert_eq!(names_of(&f, "TextInput"), ["Name"]);
    assert_eq!(names_of(&f, "PasswordInput"), ["Password"]);
    tab_to(&mut f, "7z");
    f.press(Key::Tab);
    f.press(Key::Tab);
    assert!(
        f.rt.elements()
            .into_iter()
            .any(|e| e.focused && f.rt.element_is_secure(&e.path))
    );
}

#[test]
fn the_focused_pane_names_the_row_under_the_cursor() {
    crate::isolated_test::run(
        "keys::modal_tests::the_focused_pane_names_the_row_under_the_cursor",
        || {
            for view in [ViewMode::List, ViewMode::Grid, ViewMode::Miller] {
                let mut f = Fixture::new(&["b.txt", "c.txt"]);
                std::fs::create_dir(f.path("a")).unwrap();
                std::fs::write(f.path("a").join("inner.txt"), "x").unwrap();
                f.set(|s| {
                    crate::actions::set_view(s, view);
                    crate::actions::refresh(s);
                });
                until(&mut f, |s| s.pane().entries.len() == 3);
                f.press(Key::Home);
                assert_eq!(active_row(&f).as_deref(), Some("a"), "{view:?}");
                f.press(Key::End);
                assert_eq!(active_row(&f).as_deref(), Some("c.txt"), "{view:?}");

                f.press(Key::Function(3));
                until(&mut f, |s| !s.pane().loading);
                f.press(Key::Home);
                f.press(Key::Function(6));
                until(&mut f, |s| !s.pane().loading);
                f.press(Key::End);
                assert_eq!(active_row(&f).as_deref(), Some("c.txt"), "{view:?} split");

                if view == ViewMode::Miller {
                    f.press(Key::Home);
                    f.press(Key::Right);
                    until(&mut f, |s| !s.pane().loading);
                    assert_eq!(active_row(&f).as_deref(), Some("inner.txt"));
                    f.press(Key::Left);
                    assert_eq!(active_row(&f).as_deref(), Some("a"));
                }
            }
        },
    );
}

#[test]
fn group_names_are_headings_in_the_file_list() {
    crate::isolated_test::run(
        "keys::modal_tests::group_names_are_headings_in_the_file_list",
        || {
            for view in [ViewMode::List, ViewMode::Grid] {
                let mut f = Fixture::new(&["a.txt", "b.zip"]);
                f.set(|s: &mut Ui| {
                    crate::actions::set_view(s, view);
                    crate::actions::set_group(s, tally_core::entry::GroupKey::Type);
                });
                let headings = names_of(&f, "Heading");
                for name in ["Plain text document", "Zip archive"] {
                    assert!(headings.iter().any(|h| h == name), "{view:?} {headings:?}");
                }
            }
        },
    );
}

#[test]
fn positions_count_files_and_not_group_headings() {
    crate::isolated_test::run(
        "keys::modal_tests::positions_count_files_and_not_group_headings",
        || {
            for view in [ViewMode::List, ViewMode::Grid] {
                let mut f = Fixture::new(&["a.txt", "b.zip", "c.txt"]);
                f.set(|s: &mut Ui| {
                    crate::actions::set_view(s, view);
                    crate::actions::set_group(s, tally_core::entry::GroupKey::Type);
                });
                let tree = f.rt.accessibility_tree();
                let nodes = |role: &'static str| {
                    tree.nodes
                        .iter()
                        .map(|(_, node)| node)
                        .filter(move |node| format!("{:?}", node.role()) == role)
                };
                let list = nodes("ListBox")
                    .find(|node| node.label().is_some_and(|label| label != "Places"))
                    .expect("file list");
                let places: Vec<_> = ["a.txt", "c.txt", "b.zip"]
                    .into_iter()
                    .map(|name| {
                        let (id, file) = tree
                            .nodes
                            .iter()
                            .find(|(_, node)| node.label() == Some(name))
                            .expect("file");
                        let size = std::iter::successors(Some(*id), |child| {
                            tree.nodes
                                .iter()
                                .find(|(_, node)| node.children().contains(child))
                                .map(|(parent, _)| *parent)
                        })
                        .find_map(|at| {
                            tree.nodes
                                .iter()
                                .find(|(node, _)| *node == at)
                                .and_then(|(_, node)| node.size_of_set())
                        });
                        (file.position_in_set(), size)
                    })
                    .collect();
                assert_eq!(
                    places,
                    [0, 1, 2].map(|place| (Some(place), Some(3))),
                    "{view:?}"
                );
                assert!(
                    matches!(list.size_of_set(), None | Some(3)),
                    "{view:?} {:?}",
                    list.size_of_set()
                );
            }
        },
    );
}

#[test]
fn a_split_tab_is_named_and_says_which_pane_is_active() {
    let mut f = Fixture::new(&["a.txt"]);
    let title = f.rt.state.pane().location.title();
    f.press(Key::Function(3));
    until(&mut f, |s| !s.pane().loading);
    assert_eq!(names_of(&f, "Tab"), [format!("{title} and {title}")]);
    let active = |f: &Fixture| {
        let panes: Vec<bool> =
            f.rt.accessibility_tree()
                .nodes
                .iter()
                .filter(|(_, node)| format!("{:?}", node.role()) == "Group")
                .filter(|(_, node)| node.label() == Some(title.as_str()))
                .map(|(_, node)| {
                    node.description()
                        .is_some_and(|words| words.starts_with("Active pane"))
                })
                .collect();
        panes
    };
    let before = active(&f);
    assert_eq!(before.iter().filter(|lit| **lit).count(), 1, "{before:?}");
    f.press(Key::Function(6));
    let after = active(&f);
    assert_eq!(after.iter().filter(|lit| **lit).count(), 1, "{after:?}");
    assert_ne!(before, after);
}

#[test]
fn tab_reaches_the_files_and_moves_on() {
    let mut f = Fixture::new(&["a.txt"]);
    let files = pane_key(&f);
    f.press(Key::Tab);
    assert_ne!(f.focused_key(), Some(files.clone()));
    let mut stops = 1;
    while f.focused_key().as_ref() != Some(&files) {
        assert!(stops < TAB_LIMIT, "Tab never reached the files");
        f.press(Key::Tab);
        stops += 1;
    }
    f.press(Key::Down);
    assert_eq!(active_row(&f).as_deref(), Some("a.txt"));
}

#[test]
fn no_button_wraps_the_path_bar_or_the_file_list() {
    let f = Fixture::new(&["a.txt"]);
    let tree = f.rt.accessibility_tree();
    let node = |id| tree.nodes.iter().find(|(at, _)| *at == id).map(|(_, n)| n);
    for (_, button) in tree
        .nodes
        .iter()
        .filter(|(_, node)| format!("{:?}", node.role()) == "Button")
    {
        let mut within = button.children().to_vec();
        while let Some(child) = within.pop().and_then(node) {
            let role = format!("{:?}", child.role());
            assert!(
                role != "Button" && role != "ListBox",
                "{:?} wraps a {role} named {:?}",
                button.label(),
                child.label()
            );
            within.extend_from_slice(child.children());
        }
    }
}

#[test]
fn the_palette_over_a_picker_takes_the_keyboard_and_leaves_first() {
    crate::isolated_test::run(
        "keys::modal_tests::the_palette_over_a_picker_takes_the_keyboard_and_leaves_first",
        || {
            let mut f = Fixture::new(&["a.txt"]);
            let answer = picker(
                &mut f,
                serde_json::json!({ "filters": [["Text", []], ["All", []]] }),
            );
            tab_to(&mut f, "File type");
            f.press(Key::Enter);
            assert!(f.rt.state.chooser.as_ref().unwrap().open_select.is_some());
            f.press_with(Key::Command('p'), ctrl());
            assert_eq!(f.rt.state.chooser.as_ref().unwrap().open_select, None);
            f.type_text("q");
            let typed = f.rt.state.palette.as_ref().map(|p| p.edit.text.clone());
            assert_eq!(typed.as_deref(), Some("q"));
            f.press(Key::Escape);
            assert!(f.rt.state.palette.is_none());
            assert!(answer.try_recv().is_err());
            f.press(Key::Escape);
            until(&mut f, |s| s.chooser.is_none());
            assert!(answer.recv().unwrap().cancelled);
        },
    );
}

#[test]
fn the_permissions_popover_holds_the_keyboard_until_it_closes() {
    let mut f = Fixture::new(&["a.txt"]);
    tab_to(&mut f, "Permissions: ");
    f.press(Key::Enter);
    assert_eq!(focused_name(&f), "Owner: read");
    for _ in 0..9 {
        f.press(Key::Tab);
    }
    assert_eq!(focused_name(&f), "Owner: read");
    f.press_with(Key::Tab, shift());
    assert_eq!(focused_name(&f), "Others: execute");
    f.press(Key::Escape);
    assert!(f.rt.state.access_edit.is_none());
    assert_eq!(
        f.focused_key(),
        Some(crate::state::pane_focus_key(f.rt.state.pane().id))
    );
}

#[test]
fn the_accent_picker_takes_the_keyboard_and_escape_leaves_settings_open() {
    let mut f = Fixture::new(&["a.txt"]);
    f.set(|s| crate::actions::show_settings(s, Some(1)));
    for _ in 0..TAB_LIMIT {
        f.press(Key::Tab);
        if f.focused_key()
            .is_some_and(|key| key.contains("accent-picker-trigger"))
        {
            break;
        }
    }
    f.press(Key::Enter);
    let inside = |f: &Fixture| {
        f.rt.elements()
            .into_iter()
            .any(|e| e.focused && e.path.contains("accent-picker-panel"))
    };
    assert!(inside(&f), "{:?}", f.focused());
    f.press(Key::Tab);
    assert!(inside(&f), "{:?}", f.focused());
    f.press(Key::Escape);
    let settings = f.rt.state.settings.as_ref().expect("settings stay open");
    assert!(settings.accent.is_none());
}

fn pane_key(f: &Fixture) -> String {
    crate::state::pane_focus_key(f.rt.state.pane().id)
}

fn open_apps(count: usize) -> Vec<tally_core::xdg::AppEntry> {
    (0..count)
        .map(|i| tally_core::xdg::AppEntry {
            id: format!("app{i:02}.desktop"),
            name: format!("App {i:02}"),
            icon: None,
            comment: None,
        })
        .collect()
}

fn dummy_job(
    id: u64,
    label: &str,
    current: std::path::PathBuf,
    paused: bool,
    queued: bool,
) -> crate::services::JobView {
    crate::services::JobView {
        queued,
        id,
        label: label.into(),
        progress: tally_core::operations::Progress {
            operation: label.into(),
            current,
            done_items: 0,
            total_items: 1,
            done_bytes: 0,
            total_bytes: 100,
            paused,
            passed: Vec::new(),
        },
        running: true,
        paused,
        kind: crate::services::JobKind::Transfer,
        started: (!queued).then(|| std::time::Instant::now() - std::time::Duration::from_secs(5)),
        ended: None,
        heard: Some(std::time::Instant::now()),
        pace: None,
        first: None,
        items: 1,
        trail: std::collections::VecDeque::new(),
        opened: None,
        destination: Some(std::path::PathBuf::from("/tmp/dest")),
        report: None,
        origin: None,
        diagnostic: None,
        seen: false,
        note: None,
    }
}

fn test_conflict(f: &Fixture) -> tally_core::operations::Conflict {
    tally_core::operations::Conflict {
        source: f.path("a.txt"),
        destination: f.path("b.txt"),
        is_dir: false,
        top_level: true,
    }
}

fn mounted_drive(f: &Fixture) -> tally_core::mounts::Drive {
    let mut drive = tally_core::mounts::Drive::default();
    drive.name = "Backup".into();
    drive.device = f.path("device");
    drive.mountpoint = Some(f.path("mount"));
    drive.removable = true;
    drive
}

#[test]
fn focused_cancel_enter_and_space_dismiss_dialogs_without_acting() {
    crate::isolated_test::run(
        "keys::modal_tests::focused_cancel_enter_and_space_dismiss_dialogs_without_acting",
        || {
            for confirm_key in [Key::Enter, Key::Text(" ".into())] {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let file_a = f.path("a.txt");
                let entry = f.rt.state.pane().entry(&file_a).cloned().unwrap();
                let target = tally_core::operations::DeleteTarget::selected(&entry);
                let drive = mounted_drive(&f);
                for dialog in [
                    Dialog::ConfirmDelete {
                        targets: vec![target.clone()],
                        in_trash: false,
                        no_trash: false,
                    },
                    Dialog::EmptyTrash {
                        targets: vec![target],
                        size: 1,
                    },
                    Dialog::RestoreItem(Box::new(entry)),
                    Dialog::ReplaceSave(vec![file_a.clone()]),
                    Dialog::ClearRecent,
                    Dialog::Quit,
                    Dialog::Eject {
                        drive: drive.clone(),
                    },
                    Dialog::EjectTrash {
                        drive: drive.clone(),
                        count: 2,
                        size: 42,
                    },
                    Dialog::EjectWarning {
                        drive: drive.clone(),
                        error: "check failed".into(),
                    },
                    Dialog::Unlock {
                        drive: drive.clone(),
                        edit: rune::TextEdit::new("secret"),
                        error: None,
                    },
                ] {
                    f.set(|s| s.dialog = Some(dialog));
                    f.focus_button("Cancel");
                    f.press(confirm_key.clone());
                    assert!(f.rt.state.dialog.is_none());
                    assert!(file_a.exists());
                    assert!(f.rt.state.jobs.is_empty());
                    assert!(f.rt.state.leaving.is_none());
                    assert!(!f.rt.state.drive_busy.contains(&drive.device));
                }
                let (reply, answers) = crossbeam_channel::unbounded();
                let conflict = test_conflict(&f);
                f.set(|s| {
                    s.conflicts.push((42, conflict.clone(), reply, false));
                    s.dialog = Some(Dialog::Conflict {
                        conflict,
                        apply_to_all: false,
                    });
                });
                f.focus_button("Cancel");
                f.press(confirm_key.clone());
                assert!(f.rt.state.dialog.is_none(), "Conflict {confirm_key:?}");
                assert!(answers.try_recv().is_err(), "Conflict answered on Cancel");
                assert!(
                    f.rt.state.cancelling_jobs.contains(&42),
                    "Conflict job cancelled"
                );

                let into = f.path("sub");
                std::fs::create_dir_all(&into).unwrap();
                std::fs::write(into.join("a.txt"), "there").unwrap();
                let moving = file_a.clone();
                f.rt.update(move |s, _| {
                    crate::actions::paste_paths(s, vec![moving], into, false);
                });
                until(&mut f, |s| !s.conflicts.is_empty());
                assert!(f.rt.state.services.working());
                f.set(|s| s.dialog = Some(Dialog::Quit));
                f.focus_button("Cancel");
                f.press(confirm_key.clone());
                assert!(
                    !matches!(f.rt.state.dialog, Some(Dialog::Quit)),
                    "Quit working {confirm_key:?}"
                );
                assert!(f.rt.state.leaving.is_none(), "Quit working {confirm_key:?}");
                let (_, _, reply, _) = f.rt.state.conflicts.remove(0);
                let _ = reply.send(tally_core::operations::ConflictChoice::Skip);
                until(&mut f, |s| s.jobs.iter().all(|job| !job.running));
            }
        },
    );
}

#[test]
fn drive_eject_dialogs_warn_and_respect_cancel() {
    crate::isolated_test::run(
        "keys::modal_tests::drive_eject_dialogs_warn_and_respect_cancel",
        || {
            let mut f = Fixture::new(&["a.txt"]);
            let drive = mounted_drive(&f);
            let mount = drive.mountpoint.clone().unwrap();
            f.set(|s| {
                s.jobs
                    .push(dummy_job(7, "Copy", mount.join("file.bin"), false, false));
                s.dialog = Some(Dialog::Eject {
                    drive: drive.clone(),
                });
            });
            let texts: Vec<String> = f.rt.elements().into_iter().filter_map(|e| e.text).collect();
            assert!(
                texts.iter().any(|t| t.contains("Operations in progress")),
                "Eject should warn about active job: {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "Queue Eject"),
                "Eject should offer Queue Eject: {texts:?}"
            );
            assert_eq!(focused_name(&f), "Cancel");
            f.press(Key::Enter);
            assert!(f.rt.state.dialog.is_none());
            assert!(!f.rt.state.drive_busy.contains(&drive.device));

            f.set(|s| {
                s.dialog = Some(Dialog::EjectWarning {
                    drive: drive.clone(),
                    error: "trash check failed".into(),
                });
            });
            let texts: Vec<String> = f.rt.elements().into_iter().filter_map(|e| e.text).collect();
            assert!(
                texts.iter().any(|t| t.contains("Operations in progress")),
                "EjectWarning should warn about active job: {texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "Queue Eject"),
                "EjectWarning should offer Queue Eject: {texts:?}"
            );
            f.focus_button("More Info");
            f.press(Key::Enter);
            assert!(matches!(
                f.rt.state.dialog,
                Some(Dialog::ErrorDetails { .. })
            ));
            f.press(Key::Escape);
            assert!(f.rt.state.dialog.is_none());
        },
    );
}

#[test]
fn nested_popups_dismiss_top_layer_first() {
    crate::isolated_test::run(
        "keys::modal_tests::nested_popups_dismiss_top_layer_first",
        || {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            let file = f.path("a.txt");

            f.set(|s| {
                s.window_size = [500.0, 700.0];
                s.sidebar_open = true;
                s.preview_open = true;
            });
            assert!(f.rt.state.sidebar_open && f.rt.state.preview_open);
            f.press(Key::Escape);
            assert!(
                !f.rt.state.preview_open,
                "Escape closed sidebar before preview drawer"
            );
            assert!(f.rt.state.sidebar_open, "Escape closed both narrow drawers");
            f.press(Key::Escape);
            assert!(!f.rt.state.sidebar_open);

            f.set(|s| {
                s.window_size = [500.0, 700.0];
                s.preview_open = true;
                let entry = s.pane().entry(&file).unwrap();
                s.access_edit = Some(crate::state::AccessEdit {
                    field: crate::state::AccessField::Permissions,
                    target: tally_core::operations::DeleteTarget::selected(entry),
                    seen: entry.mode,
                    mode: 0o644,
                });
            });
            f.press(Key::Escape);
            assert!(f.rt.state.access_edit.is_none());
            assert!(f.rt.state.preview_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.preview_open);

            f.set(|s| {
                s.window_size = [1280.0, 800.0];
                s.operations_open = true;
                crate::actions::open_properties(s, file.clone());
            });
            f.press(Key::Escape);
            assert!(f.rt.state.dialog.is_none());
            assert!(f.rt.state.operations_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.operations_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.set(|s| {
                crate::actions::show_settings(s, None);
                crate::palette::open(s);
            });
            f.press(Key::Escape);
            assert!(f.rt.state.palette.is_none());
            assert!(f.rt.state.settings.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.settings.is_none());

            f.set(|s| {
                crate::actions::open_properties(s, file.clone());
                s.context_menu = Some(crate::menus::ContextMenuState {
                    point: rune::PointerPress { x: 100.0, y: 100.0 },
                    target: Some(file.clone()),
                    drive: None,
                    place: None,
                    tab: None,
                    tailnet: None,
                });
            });
            f.press(Key::Escape);
            assert!(
                f.rt.state.context_menu.is_none(),
                "Escape should close context menu above dialog"
            );
            assert!(
                f.rt.state.dialog.is_some(),
                "Escape closed dialog underneath context menu"
            );
            f.press(Key::Escape);
            assert!(f.rt.state.dialog.is_none());

            f.set(|s| {
                crate::palette::open(s);
                s.context_menu = Some(crate::menus::ContextMenuState {
                    point: rune::PointerPress { x: 100.0, y: 100.0 },
                    target: Some(file.clone()),
                    drive: None,
                    place: None,
                    tab: None,
                    tailnet: None,
                });
            });
            f.press(Key::Escape);
            assert!(f.rt.state.context_menu.is_none());
            assert!(f.rt.state.palette.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.palette.is_none());

            f.set(|s| {
                crate::actions::open_glance(s);
                s.context_menu = Some(crate::menus::ContextMenuState {
                    point: rune::PointerPress { x: 100.0, y: 100.0 },
                    target: Some(file.clone()),
                    drive: None,
                    place: None,
                    tab: None,
                    tailnet: None,
                });
            });
            f.rt.frame(0.05);
            f.press(Key::Escape);
            assert!(
                f.rt.state.context_menu.is_none(),
                "context_menu over glance stayed open on Escape; glance={}",
                f.rt.state.glance.is_some()
            );
            assert!(f.rt.state.glance.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.glance.is_none());

            f.rt.hooks.on_field_menu = Some(crate::menus::open_field_menu);
            let right_click = |f: &mut Fixture, label: &str| {
                let rect =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.role == "textbox" && e.label.as_deref() == Some(label))
                        .unwrap_or_else(|| panic!("no textbox {label}"))
                        .rect;
                let (x, y) = (rect[0] + 12.0, rect[1] + rect[3] / 2.0);
                f.rt.secondary_down(x, y);
                f.rt.secondary_up(x, y);
                f.frame();
            };

            f.press_with(Key::Command('l'), ctrl());
            right_click(&mut f, "Location");
            assert!(f.rt.state.field_menu.is_some());
            f.press(Key::Delete);
            f.press_with(Key::Command('t'), ctrl());
            assert!(file.exists());
            assert_eq!(f.rt.state.tabs.len(), 1);
            f.press(Key::Escape);
            assert!(f.rt.state.field_menu.is_none());
            assert!(f.rt.state.location_edit.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.location_edit.is_none());

            f.press_with(Key::Command('f'), ctrl());
            right_click(&mut f, "Search files");
            assert!(f.rt.state.field_menu.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.field_menu.is_none());
            assert!(f.rt.state.search_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open);

            f.set(|s| crate::actions::run_command(s, "connect-server"));
            right_click(&mut f, "Address");
            assert!(f.rt.state.field_menu.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.field_menu.is_none());
            assert!(matches!(f.rt.state.dialog, Some(Dialog::ConnectServer(_))));
            f.press(Key::Escape);
            assert!(f.rt.state.dialog.is_none());

            f.set(|s| {
                s.open_with_apps = open_apps(3);
                s.open_with_filter = rune::TextEdit::new("app");
                s.open_with_selected = 2;
                s.dialog = Some(Dialog::OpenWith {
                    paths: vec![file.clone()],
                });
            });
            f.blur();
            f.press(Key::Escape);
            assert!(f.rt.state.dialog.is_none());
            assert!(
                f.rt.state.open_with_filter.text.is_empty(),
                "Escape via on_key should clear open_with_filter"
            );
            assert_eq!(
                f.rt.state.open_with_selected, 0,
                "Escape via on_key should reset open_with_selected"
            );
        },
    );
}

#[test]
fn waiting_jobs_operations_popover_and_preview_focus_return_cleanly() {
    crate::isolated_test::run(
        "keys::modal_tests::waiting_jobs_operations_popover_and_preview_focus_return_cleanly",
        || {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            let file = f.path("a.txt");
            let job_path = f.path("a.txt");
            f.set(|s| {
                s.jobs.push(dummy_job(99, "Copy", job_path, true, false));
                s.operations_open = true;
            });
            let before_tabs = f.rt.state.tabs.len();
            f.press(Key::Delete);
            f.press_with(Key::Delete, shift());
            f.press_with(Key::Command('t'), ctrl());
            f.press_with(Key::Command('l'), ctrl());
            f.press(Key::Function(3));
            assert!(file.exists(), "Delete bypassed operations popover");
            assert!(
                f.rt.state.dialog.is_none(),
                "Shift+Delete bypassed operations popover"
            );
            assert_eq!(
                f.rt.state.tabs.len(),
                before_tabs,
                "Ctrl+T bypassed operations popover"
            );
            assert!(
                f.rt.state.location_edit.is_none(),
                "Ctrl+L bypassed operations popover"
            );
            assert_eq!(
                f.rt.state.tab().panes.len(),
                1,
                "F3 bypassed operations popover"
            );
            f.press(Key::Escape);
            assert!(!f.rt.state.operations_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.rt.click("operations-button");
            f.frame();
            assert!(f.rt.state.operations_open);
            let mut reached_details = false;
            for _ in 0..10 {
                f.press(Key::Tab);
                let name = focused_name(&f);
                assert!(
                    matches!(
                        name.as_str(),
                        "Close" | "Show Details" | "Hide Details" | "Resume" | "Cancel"
                    ),
                    "{name:?} {:?}",
                    f.focused_key()
                );
                reached_details |= name.ends_with("Details");
            }
            assert!(reached_details);
            f.press(Key::Escape);
            assert!(!f.rt.state.operations_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.set(|s| {
                s.window_size = [1280.0, 800.0];
                s.preview_open = true;
            });
            tab_to(&mut f, "Permissions: ");
            f.press(Key::Escape);
            assert_eq!(f.focused(), Some((pane_key(&f), true)));

            f.set(|s| {
                s.window_size = [500.0, 700.0];
                s.preview_open = true;
            });
            for _ in 0..TAB_LIMIT {
                f.press(Key::Tab);
                if f.focused_key().as_deref() == Some("preview-drawer-close") {
                    break;
                }
            }
            f.press(Key::Escape);
            assert!(!f.rt.state.preview_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            let (reply, answers) = crossbeam_channel::unbounded();
            let conflict = test_conflict(&f);
            f.set(|s| {
                s.operations_open = true;
                s.conflicts.push((99, conflict, reply, false));
            });
            assert!(matches!(f.rt.state.dialog, Some(Dialog::Conflict { .. })));
            f.press_with(Key::Delete, shift());
            assert!(matches!(f.rt.state.dialog, Some(Dialog::Conflict { .. })));
            f.press(Key::Escape);
            assert!(answers.try_recv().is_err());
            assert!(f.rt.state.dialog.is_none());
            assert!(f.rt.state.operations_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.operations_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.set(|s| {
                s.window_size = [1280.0, 800.0];
                s.preview_open = true;
                let entry = s.pane().entry(&file).unwrap();
                s.access_edit = Some(crate::state::AccessEdit {
                    field: crate::state::AccessField::Permissions,
                    target: tally_core::operations::DeleteTarget::selected(entry),
                    seen: entry.mode,
                    mode: 0o644,
                });
            });
            let (reply, answers) = crossbeam_channel::unbounded();
            let conflict = test_conflict(&f);
            f.set(|s| s.conflicts.push((100, conflict, reply, false)));
            assert!(matches!(f.rt.state.dialog, Some(Dialog::Conflict { .. })));
            f.press(Key::Escape);
            assert!(answers.try_recv().is_err());
            assert!(f.rt.state.dialog.is_none());
            assert!(f.rt.state.access_edit.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.access_edit.is_none());
            assert_eq!(f.focused_key(), Some(pane_key(&f)));
        },
    );
}

#[test]
fn split_tab_switches_active_pane_and_traps_modal_focus() {
    crate::isolated_test::run(
        "keys::modal_tests::split_tab_switches_active_pane_and_traps_modal_focus",
        || {
            let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
            f.press(Key::Function(3));
            until(&mut f, |s| s.tab().panes.len() == 2 && !s.pane().loading);
            let p0 = f.rt.state.tab().panes[0].id;
            let p1 = f.rt.state.tab().panes[1].id;
            let k0 = crate::state::pane_focus_key(p0);
            let k1 = crate::state::pane_focus_key(p1);
            assert_eq!(f.focused_key(), Some(k1.clone()));
            assert_eq!(f.rt.state.tab().active, 1);
            f.press(Key::Function(6));
            assert_eq!(f.focused_key(), Some(k0.clone()));
            assert_eq!(f.rt.state.tab().active, 0);

            let mut reached_second = false;
            for _ in 0..TAB_LIMIT {
                f.press(Key::Tab);
                if f.focused_key().as_deref() == Some(&k1) {
                    reached_second = true;
                    break;
                }
            }
            assert!(reached_second, "Tab never reached second split pane");
            assert_eq!(f.rt.state.tab().active, 1);

            let p0_before = f.rt.state.tab().panes[0].cursor.clone();
            let p1_before = f.rt.state.tab().panes[1].cursor.clone();
            f.press(Key::Down);
            assert_eq!(f.rt.state.tab().panes[0].cursor, p0_before);
            assert_ne!(f.rt.state.tab().panes[1].cursor, p1_before);

            let mut reached_first = false;
            for _ in 0..TAB_LIMIT {
                f.press_with(Key::Tab, shift());
                if f.focused_key().as_deref() == Some(&k0) {
                    reached_first = true;
                    break;
                }
            }
            assert!(
                reached_first,
                "Shift+Tab never returned to first split pane"
            );
            assert_eq!(f.rt.state.tab().active, 0);

            let file = f.path("a.txt");
            f.set(|s| crate::actions::open_properties(s, file));
            for _ in 0..10 {
                f.press(Key::Tab);
                let fk = f.focused_key().unwrap_or_default();
                assert!(
                    fk != k0 && fk != k1,
                    "Tab escaped modal into split pane {fk}"
                );
            }
            f.press(Key::Escape);
            assert_eq!(f.focused_key(), Some(k0.clone()));

            for _ in 0..TAB_LIMIT {
                f.press(Key::Tab);
                if f.focused_key().as_deref() == Some("pane-close-0") {
                    break;
                }
            }
            assert_eq!(f.focused_key().as_deref(), Some("pane-close-0"));
            f.press(Key::Enter);
            assert_eq!(f.rt.state.tab().panes.len(), 1);
            assert_eq!(f.focused(), Some((k1, true)));
        },
    );
}

#[test]
fn location_and_search_dismiss_cleanly_in_every_order() {
    crate::isolated_test::run(
        "keys::modal_tests::location_and_search_dismiss_cleanly_in_every_order",
        || {
            let mut f = Fixture::new(&["alpha.txt", "beta.txt"]);
            let start = f.rt.state.pane().location.clone();

            f.press_with(Key::Command('l'), ctrl());
            assert!(f.rt.state.location_edit.is_some());
            f.type_text("/nonexistent");
            f.press(Key::Escape);
            assert!(f.rt.state.location_edit.is_none());
            assert_eq!(f.rt.state.pane().location, start);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.press_with(Key::Command('l'), ctrl());
            assert!(f.rt.state.location_edit.is_some());
            f.blur();
            f.press(Key::Escape);
            assert!(f.rt.state.location_edit.is_none());
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.press_with(Key::Command('f'), ctrl());
            assert!(f.rt.state.search_open);
            f.type_text("alpha");
            assert_eq!(f.rt.state.search_edit.text, "alpha");
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open);
            assert!(f.rt.state.search_edit.text.is_empty());
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.press_with(Key::Command('f'), ctrl());
            f.type_text("beta");
            f.press_with(Key::Command('l'), ctrl());
            assert!(f.rt.state.search_open && f.rt.state.location_edit.is_some());
            f.press(Key::Escape);
            assert!(f.rt.state.location_edit.is_none());
            assert!(f.rt.state.search_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open || f.focused_key() == Some(pane_key(&f)));
            if f.rt.state.search_open {
                f.press(Key::Escape);
            }
            assert!(!f.rt.state.search_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.press_with(Key::Command('l'), ctrl());
            assert!(f.rt.state.location_edit.is_some());
            f.press_with(Key::Command('f'), ctrl());
            assert!(f.rt.state.search_open);
            assert!(
                f.rt.state.location_edit.is_none(),
                "opening search should close location_edit"
            );
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.press_with(Key::Command('f'), ctrl());
            f.type_text("alpha");
            f.press(Key::Tab);
            assert_ne!(f.focused_key(), Some(pane_key(&f)));
            f.press(Key::Escape);
            assert_eq!(f.focused_key(), Some(pane_key(&f)));
            assert!(f.rt.state.search_open);
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open);
            assert!(f.rt.state.search_edit.text.is_empty());
            assert_eq!(f.focused_key(), Some(pane_key(&f)));

            f.type_text("be");
            assert!(f.rt.state.search_open);
            assert_eq!(f.rt.state.search_edit.text, "be");
            f.press(Key::Escape);
            assert!(!f.rt.state.search_open);
            assert!(f.rt.state.search_edit.text.is_empty());
            assert_eq!(f.focused_key(), Some(pane_key(&f)));
        },
    );
}

#[test]
fn accessible_cursor_and_selection_survive_sorting_and_refresh() {
    crate::isolated_test::run(
        "keys::modal_tests::accessible_cursor_and_selection_survive_sorting_and_refresh",
        || {
            for view in [ViewMode::List, ViewMode::Grid, ViewMode::Miller] {
                let mut f = Fixture::new(&[]);
                for n in 0..180 {
                    std::fs::write(f.path(&format!("note-{n:03}")), "x").unwrap();
                }
                f.set(|s| {
                    crate::actions::set_view(s, view);
                    crate::actions::refresh(s);
                });
                until(&mut f, |s| s.pane().entries.len() == 180);
                f.press(Key::Home);
                f.press_with(Key::End, shift());
                let check = |f: &mut Fixture, step: &str| {
                    f.rt.settle_all();
                    f.frame();
                    let tree = f.rt.accessibility_tree();
                    let (_, group) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).unwrap();
                    assert_eq!(group.description(), Some("180 selected"), "{view:?} {step}");
                    assert_eq!(
                        active_row(f).as_deref(),
                        Some("note-179"),
                        "{view:?} {step}"
                    );
                };
                check(&mut f, "end");
                f.set(|s| crate::actions::sort_by(s, tally_core::entry::SortKey::Name));
                check(&mut f, "sort");
                f.set(crate::actions::refresh);
                until(&mut f, |s| !s.pane().loading);
                check(&mut f, "refresh");
            }
        },
    );
}
