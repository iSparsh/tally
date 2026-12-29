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
