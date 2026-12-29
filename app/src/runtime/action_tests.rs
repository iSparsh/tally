use serde_json::{Value, json};
use tally_core::config::ViewMode;

use crate::keys::tests::Fixture;

fn send(f: &mut Fixture, action: &str, args: Value) -> Result<Value, String> {
    let mut result = None;
    f.rt.update(|s, tx| result = Some(super::run_remote_action(s, action, &args, tx)));
    result.unwrap()
}

#[test]
fn a_remote_action_that_does_not_exist_is_refused_and_not_remembered() {
    let mut f = Fixture::new(&["a.txt"]);
    assert_eq!(send(&mut f, "grid", Value::Null), Ok(Value::Null));
    assert_eq!(f.rt.state.pane().view, ViewMode::Grid);
    for (action, args) in [
        ("view-list", Value::Null),
        ("missing-plugin:run", Value::Null),
        ("press", json!("view-list")),
    ] {
        let error = send(&mut f, action, args).unwrap_err();
        assert!(error.starts_with("unknown action"), "{error}");
    }
    assert_eq!(f.rt.state.pane().view, ViewMode::Grid);
    assert_eq!(f.rt.state.services.state.lock().recent_commands[0], "grid");
    assert_eq!(send(&mut f, "press", json!("list")), Ok(Value::Null));
    assert_eq!(f.rt.state.pane().view, ViewMode::List);
}

#[test]
fn files_shown_at_launch_open_without_an_extra_home_tab() {
    let mut f = Fixture::new(&["a.txt"]);
    let folders = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    f.rt.state.waiting_for_files = true;
    for folder in &folders {
        let command = crate::services::AppCommand::Reveal {
            folder: tally_core::Location::local(folder.path().to_path_buf()),
            selection: Vec::new(),
            properties: false,
        };
        f.rt.update(|s, tx| super::handle_command(s, command, tx));
    }
    let shown: Vec<_> =
        f.rt.state
            .tabs
            .iter()
            .map(|tab| {
                tab.active_pane()
                    .location
                    .native_path()
                    .unwrap()
                    .to_path_buf()
            })
            .collect();
    assert_eq!(shown, folders.each_ref().map(|folder| folder.path()));
    assert_eq!(f.rt.state.active_tab, 1);
}
