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
                .map(|(_, node)| node.description() == Some("Active pane"))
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
