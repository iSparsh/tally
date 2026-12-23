use std::collections::HashMap;

use rune::{Env, Runtime};
use tally_core::location::Location;

use crate::services::Event;
use crate::state::Ui;

const SIZE: (f32, f32) = (1280.0, 800.0);
const FRAME: f64 = 1.0 / 60.0;
const DIRS: [&str; 2] = ["a", "b"];

#[test]
fn history_navigation_hides_previous_rows_while_loading() {
    crate::isolated_test::run(
        "runtime::listing_tear::history_navigation_hides_previous_rows_while_loading",
        || {
            let root = tempfile::tempdir().unwrap();
            for name in DIRS {
                let path = root.path().join(name);
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join(format!("{name}.txt")), "x").unwrap();
            }
            let a = Location::local(root.path().join("a"));
            let b = Location::local(root.path().join("b"));
            let mut ui = Ui::new(Some(a.clone()), None);
            ui.window_size = [SIZE.0, SIZE.1];
            ui.last_frame_size = ui.window_size;
            let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
            let visible = |rt: &Runtime<Ui>, name: &str| {
                rt.elements()
                    .into_iter()
                    .any(|e| e.role == "option" && e.label.as_deref() == Some(name))
            };
            let mut leaked = Vec::new();
            rt.update(|s, _| s.navigate(b.clone()));
            for (i, (old, new, name)) in [(&b, &a, "b.txt"), (&a, &b, "a.txt")]
                .into_iter()
                .enumerate()
            {
                let listing = tally_core::listing::list(old, Default::default());
                rt.update(|s, tx| {
                    let event = Event::Listed {
                        pane: s.pane().id,
                        generation: s.pane().generation,
                        listing,
                        reply: Default::default(),
                    };
                    super::handle_event(s, event, tx, &mut HashMap::new());
                });
                rt.frame(i as f64);
                assert!(visible(&rt, name), "missing initial row {name}");
                rt.update(|s, _| if i == 0 { s.go_back() } else { s.go_forward() });
                rt.frame(i as f64 + FRAME);
                assert_eq!(&rt.state.pane().location, new);
                assert!(rt.state.pane().loading);
                assert!(rt.state.pane().entries.is_empty());
                assert!(rt.state.pane().shown.rows.is_empty());
                assert!(
                    !rt.elements().iter().any(|e| e.role == "option"
                        && e.label.as_deref() == Some(name)
                        && !e.inert)
                );
                rt.frame(i as f64 + 0.5);
                rt.frame(i as f64 + 0.5 + FRAME);
                if visible(&rt, name) {
                    leaked.push(name);
                }
            }
            assert!(
                leaked.is_empty(),
                "visible rows from previous folders: {leaked:?}"
            );
        },
    );
}
