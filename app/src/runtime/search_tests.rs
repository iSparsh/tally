use std::path::Path;

use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime};
use tally_core::Location;
use tally_core::config::TypingMode;
use tally_core::search::{SearchControl, SearchEvent};

use crate::services::Event;
use crate::state::Ui;

const STEP: f64 = 0.05;

const SIZE: (f32, f32) = (1280.0, 800.0);
const CHILD: &str = "TALLY_SEARCH_TEST_ROOT";
const FOLDER: [&str; 3] = ["alpha.txt", "beta.txt", "sub"];

fn isolated(test: impl FnOnce(&Path)) {
    if let Some(root) = std::env::var_os(CHILD) {
        let root = Path::new(&root);
        let home = root.join("home");
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(home.join("sub")).unwrap();
        for file in [
            "alpha.txt",
            "beta.txt",
            "sub/gamma.txt",
            "sub/alpha_nested.txt",
        ] {
            std::fs::write(home.join(file), b"fixture").unwrap();
        }
        test(&home);
        std::fs::write(root.join("passed"), []).unwrap();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD, root.path())
        .env(crate::own_home::OWN_HOME, root.path())
        .env("HOME", root.path().join("home"))
        .env("DBUS_SESSION_BUS_ADDRESS", "");
    for key in [
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "TALLY_RUNTIME_DIR",
        "TALLY_TRASH_DIR",
    ] {
        let dir = root.path().join(key);
        std::fs::create_dir(&dir).unwrap();
        child.env(key, dir);
    }
    let output = child.output().unwrap();
    assert!(
        output.status.success() && root.path().join("passed").exists(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Browser {
    rt: Runtime<Ui>,
}

impl Browser {
    fn open(folder: &Path, dark: bool) -> Self {
        let mut ui = Ui::new(Some(Location::local(folder.to_owned())), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = ui.window_size;
        let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(dark, 1.0));
        rt.on_key = Some(crate::keys::on_key);
        rt.poll = Some(super::poll);
        let mut browser = Self { rt };
        browser.wait(|s| !s.pane().loading);
        browser
    }

    fn frame(&mut self) {
        self.rt.frame(STEP);
    }

    fn wait(&mut self, mut ready: impl FnMut(&Ui) -> bool) {
        let mut seen = false;
        crate::patience::wait_shown("the search", || {
            self.frame();
            seen |= ready(&self.rt.state);
            seen && self.rt.state.services.quiet(self.rt.state.id)
        });
    }

    fn key(&mut self, key: Key) {
        let command = matches!(key, Key::Command(_));
        self.rt.key(KeyEvent {
            key,
            mods: Mods {
                ctrl: command,
                cmd: command,
                ..Mods::default()
            },
        });
        self.frame();
    }

    fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(Key::Text(ch.to_string()));
        }
    }

    fn field_part(&self, name: &str) -> ElementInfo {
        self.rt
            .elements()
            .into_iter()
            .find(|e| {
                e.path.contains("search-field")
                    && (e.role == name
                        || e.label.as_deref() == Some(name)
                        || e.help.as_deref() == Some(name))
            })
            .unwrap_or_else(|| panic!("missing {name} in search field"))
    }

    fn click(&mut self, name: &str) {
        self.rt.click(&self.field_part(name).path);
        self.frame();
    }

    fn search(&mut self) -> SearchControl {
        self.rt.update(|s, _| {
            s.search_open = true;
            s.search_scope = TypingMode::Search;
            s.search_edit.replace_text("alpha");
            crate::actions::run_search(s);
        });
        self.wait_search()
    }

    fn wait_search(&mut self) -> SearchControl {
        self.wait(|s| s.pane().search.as_ref().is_some_and(|sv| sv.done));
        let s = &self.rt.state;
        s.services.search_control(s.pane().id).unwrap()
    }

    fn palette(&mut self, query: &str) -> SearchControl {
        self.key(Key::Command('p'));
        self.type_text(query);
        let s = &self.rt.state;
        s.services.palette_search_control(s.id).unwrap()
    }

    fn rows(&self) -> Vec<String> {
        let mut labels: Vec<_> = self
            .rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting && e.role == "option")
            .filter_map(|e| e.label)
            .collect();
        labels.sort();
        labels
    }

    fn assert_restored(&self, control: &SearchControl) {
        let pane = self.rt.state.pane();
        assert!(control.cancelled());
        assert!(pane.search.is_none() && pane.search_backup.is_none());
        let mut names: Vec<_> = pane.entries.iter().map(|e| &*e.name).collect();
        names.sort();
        assert_eq!(names, FOLDER);
    }
}

#[test]
fn empty_search_and_clear_button_restore_folder_and_cancel_search() {
    isolated(|home| {
        for dark in [true, false] {
            let mut b = Browser::open(home, dark);
            b.type_text("gamma");
            let search = b.wait_search();
            assert_eq!(b.rows(), ["gamma.txt"]);
            b.click("textbox");
            for _ in "gamma".chars() {
                b.key(Key::Backspace);
            }
            b.assert_restored(&search);
            assert_eq!(b.rows(), FOLDER);

            b.type_text("gamma");
            let search = b.wait_search();
            assert_eq!(b.rows(), ["gamma.txt"]);
            let scope = b.field_part("Searching subfolders").rect;
            let clear = b.field_part("Clear").rect;
            let field =
                b.rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some("search-field"))
                    .unwrap()
                    .rect;
            assert!(scope[2] > 0.0 && clear[2] > 0.0);
            assert!(scope[0] + scope[2] <= clear[0] + 0.5);
            assert!(clear[0] + clear[2] <= field[0] + field[2] + 0.5);
            b.click("Clear");
            b.assert_restored(&search);
            assert!(b.rt.state.search_open && b.rt.state.search_edit.text.is_empty());
            assert_eq!(b.rows(), FOLDER);
            b.key(Key::Escape);
            assert!(!b.rt.state.search_open);
        }
    });
}

#[test]
fn renaming_a_result_keeps_the_search_and_gives_the_folder_back() {
    isolated(|home| {
        let mut b = Browser::open(home, true);
        b.type_text("gamma");
        b.wait_search();
        let gamma = b.rt.state.pane().entries.iter().next().unwrap().path();
        b.rt.update(|s, _| {
            let rename = crate::services::Operation::Rename {
                path: gamma,
                name: "gamma two.txt".into(),
            };
            let id = s.services.submit_operation(s.id, rename);
            crate::actions::track_job(s, id, "Rename");
        });
        b.wait(|s| s.jobs.iter().all(|job| !job.running));
        b.wait_search();
        assert!(b.rt.state.search_open);
        assert_eq!(b.rows(), ["gamma two.txt"]);
        b.click("Clear");
        b.wait(|s| !s.pane().loading);
        assert_eq!(b.rows(), FOLDER);
    });
}

#[test]
fn the_selection_stays_put_when_a_result_is_renamed_or_removed() {
    use crate::services::Operation;
    isolated(|home| {
        for name in ["pin_a.txt", "pin_b.txt", "pin_c.txt", "pin_d.txt"] {
            std::fs::write(home.join(name), name).unwrap();
        }
        let mut b = Browser::open(home, true);
        b.type_text("pin");
        b.wait_search();
        let run = |b: &mut Browser, operation: Operation| {
            b.rt.update(|s, _| {
                let id = s.services.submit_operation(s.id, operation);
                crate::actions::track_job(s, id, "Change");
            });
            b.wait(|s| s.jobs.iter().all(|job| !job.running));
            b.wait_search();
            let pane = b.rt.state.pane();
            let selected: Vec<_> = pane.selection.iter().collect();
            assert_eq!(pane.cursor.as_ref(), selected.first());
            selected
        };
        b.rt.update(|s, _| s.pane_mut().select_only(home.join("pin_c.txt")));
        let rename = Operation::Rename {
            path: home.join("pin_c.txt"),
            name: "pin_zz.txt".into(),
        };
        assert_eq!(run(&mut b, rename), [home.join("pin_zz.txt")]);
        b.rt.update(|s, _| s.pane_mut().select_only(home.join("pin_b.txt")));
        let rows = b.rows();
        let place = rows.iter().position(|row| row == "pin_b.txt").unwrap();
        let next = rows.get(place + 1).or(rows.get(place.wrapping_sub(1)));
        let next = home.join(next.unwrap());
        let trash = Operation::Trash {
            paths: vec![home.join("pin_b.txt")],
        };
        assert_eq!(run(&mut b, trash), [next]);
    });
}

#[test]
fn the_file_list_has_the_keyboard_after_a_found_folder_opens() {
    isolated(|home| {
        let mut b = Browser::open(home, true);
        b.type_text("sub");
        b.wait_search();
        b.key(Key::Enter);
        b.key(Key::Enter);
        let sub = home.join("sub");
        b.wait(|s| s.pane().location.native_path() == Some(sub.as_path()) && !s.pane().loading);
        b.wait(|s| !s.search_open);
        for _ in 0..10 {
            b.frame();
        }
        let focused = b.rt.elements().into_iter().find(|e| e.focused);
        let pane = crate::state::pane_focus_key(b.rt.state.pane().id);
        assert_eq!(focused.and_then(|e| e.key), Some(pane));
        b.key(Key::Text(" ".into()));
        assert!(b.rt.state.glance.is_some());
    });
}

#[test]
fn switching_to_filter_and_escape_cancel_only_the_active_pane_and_restore_folder() {
    isolated(|home| {
        let mut b = Browser::open(home, true);
        b.rt.update(|s, _| s.toggle_split());
        b.wait(|s| s.tab().panes.iter().all(|p| !p.loading));
        let left = b.rt.state.tab().panes[0].id;
        let right = b.rt.state.tab().panes[1].id;
        b.rt.state.focus_pane_id(left);
        let other = b.search();
        b.rt.state.focus_pane_id(right);
        let search = b.search();
        assert_eq!(b.rt.state.pane().entries.len(), 2);
        b.rt.state.pane_mut().select_all();
        assert_eq!(b.rt.state.pane().selection.len(), 2);
        b.click("Searching subfolders");
        assert!(
            b.rt.state
                .pane()
                .selection
                .iter()
                .eq([home.join("alpha.txt")])
        );
        b.assert_restored(&search);
        assert!(!other.cancelled());
        assert_eq!(b.rt.state.search_scope, TypingMode::Filter);
        assert!(
            b.rt.state
                .pane()
                .visible_entries()
                .map(|e| &*e.name)
                .eq(["alpha.txt"])
        );

        b.click("Include subfolders");
        let search = b.wait_search();
        b.click("textbox");
        b.key(Key::Escape);
        b.assert_restored(&search);
        assert!(!other.cancelled());
        assert!(!b.rt.state.search_open);
        assert!(b.rt.state.pane().filter.is_none());
    });
}

#[test]
fn late_palette_batch_done_and_failed_are_ignored_across_reopen() {
    isolated(|home| {
        let mut b = Browser::open(home, true);
        b.rt.poll = None;
        let first = b.palette("gamma");
        let generation = b.rt.state.palette.as_ref().unwrap().generation;
        let mut late = Vec::new();
        b.wait(|s| {
            late.extend(s.services.drain(s.id).into_iter().filter(
                |e| matches!(e, Event::PaletteSearch {generation: id,..} if *id == generation),
            ));
            late.iter().any(|e| {
                matches!(
                    e,
                    Event::PaletteSearch {
                        event: SearchEvent::Done { .. },
                        ..
                    }
                )
            })
        });
        assert!(late.iter().any(|e| matches!(e, Event::PaletteSearch {event: SearchEvent::Batch(entries),..} if !entries.is_empty())));
        b.key(Key::Escape);
        assert!(first.cancelled());
        assert!(b.rt.state.palette.is_none());
        b.palette("alpha");
        late.push(Event::PaletteSearch {
            generation,
            event: SearchEvent::Failed("stale error".into()),
        });
        b.rt.update(|s, tx| {
            for event in late {
                super::handle_event(s, event, tx, &mut Default::default());
            }
        });
        b.frame();
        let palette = b.rt.state.palette.as_ref().unwrap();
        assert!(palette.files.is_empty() && palette.files_loading && !palette.files_done);
        let keys: Vec<_> =
            b.rt.elements()
                .into_iter()
                .filter_map(|e| e.key)
                .filter(|k| k.starts_with("palette-file-") || k == "palette-searching")
                .collect();
        assert_eq!(keys, ["palette-searching"]);
        b.rt.poll = Some(super::poll);
        b.wait(|s| s.palette.as_ref().unwrap().files_done);
        assert!(
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .any(|e| &*e.name == "alpha.txt")
        );
    });
}

#[test]
fn palette_and_pane_search_cancellation_are_isolated_per_window_including_detach() {
    isolated(|home| {
        let mut a = Browser::open(home, true);
        let mut b = Browser::open(home, true);
        let first = a.palette("alpha");
        let other = b.palette("beta");
        assert!(!first.cancelled() && !other.cancelled());
        a.key(Key::Escape);
        assert!(first.cancelled() && !other.cancelled());
        let current = a.palette("alpha");
        let pane_a = a.search();
        let pane_b = b.search();
        a.rt.state.services.detach(a.rt.state.id);
        assert!(current.cancelled() && pane_a.cancelled());
        assert!(!other.cancelled() && !pane_b.cancelled());
        b.rt.state.services.detach(b.rt.state.id);
        assert!(other.cancelled() && pane_b.cancelled());
    });
}

#[test]
fn palette_lists_the_closest_names_first_however_many_files_match_loosely() {
    isolated(|home| {
        for n in 0..90 {
            std::fs::write(home.join(format!("LICENSE.vendor{n}")), b"fixture").unwrap();
        }
        let deep = home.join("sub/deeper");
        std::fs::create_dir_all(deep.join("locked")).unwrap();
        for file in ["locked.zip", "unlocked.txt", "locked-door.txt"] {
            std::fs::write(deep.join(file), b"fixture").unwrap();
        }
        let mut b = Browser::open(home, true);
        b.palette("locked");
        b.wait(|s| s.palette.as_ref().unwrap().files_done);
        let files = &b.rt.state.palette.as_ref().unwrap().files;
        let names: Vec<_> = files.iter().take(4).map(|e| &*e.name).collect();
        assert_eq!(
            names,
            ["locked", "locked.zip", "locked-door.txt", "unlocked.txt"]
        );
    });
}

#[test]
fn search_settings_gitignore_excludes_and_rebuild_work_end_to_end() {
    isolated(|home| {
        for rel in [
            ".git/HEAD",
            "src/render_frame.rs",
            "src/search_engine.rs",
            "docs/quarterly_report.pdf",
            "docs/draft_report.pdf",
            "docs/café_menu.pdf",
            "generated/bundle.js",
            "archive/legacy_notes.txt",
            "node_modules/pkg/dep.js",
            "debug.log",
        ] {
            let full = home.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, b"demo").unwrap();
        }
        std::fs::write(home.join(".gitignore"), "generated/\n*.log\n").unwrap();

        let mut b = Browser::open(home, true);
        let search_palette = |b: &mut Browser, query: &str| {
            let owned = query.to_owned();
            b.rt.update(|s, _| {
                if s.palette.is_none() {
                    crate::palette::open(s);
                }
                if let Some(p) = s.palette.as_mut() {
                    p.edit.replace_text(owned);
                }
                crate::palette::query_changed(s);
            });
            b.wait(|s| s.palette.as_ref().is_some_and(|p| p.files_done));
        };

        search_palette(&mut b, "redner_frame");
        assert_eq!(
            &*b.rt.state.palette.as_ref().unwrap().files[0].name,
            "render_frame.rs"
        );

        search_palette(&mut b, "dep.js");
        assert!(
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .all(|e| &*e.name != "dep.js")
        );

        search_palette(&mut b, "*.pdf !draft");
        let pdfs: Vec<String> =
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .map(|e| e.name.to_string())
                .collect();
        assert!(pdfs.contains(&"quarterly_report.pdf".to_string()));
        assert!(pdfs.contains(&"café_menu.pdf".to_string()));
        assert!(!pdfs.contains(&"draft_report.pdf".to_string()));

        search_palette(&mut b, "bundle");
        assert!(
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .any(|e| &*e.name == "bundle.js")
        );

        b.key(Key::Escape);
        b.rt.update(|s, _| {
            s.services.update_config(|c| {
                c.search.respect_gitignore = true;
                c.search.exclude.push("archive".into());
                c.search.allow_defaults.push("target".into());
            });
        });

        search_palette(&mut b, "bundle");
        assert!(
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .all(|e| &*e.name != "bundle.js")
        );

        search_palette(&mut b, "legacy_notes");
        assert!(
            b.rt.state
                .palette
                .as_ref()
                .unwrap()
                .files
                .iter()
                .all(|e| &*e.name != "legacy_notes.txt")
        );

        search_palette(&mut b, "Rebuild Search");
        b.key(Key::Enter);
        b.wait(|s| s.palette.is_none());
        assert!(
            b.rt.state
                .toasts
                .entries()
                .iter()
                .any(|e| e.options.title.contains("Rebuilding search index"))
        );
    });
}
