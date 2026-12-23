use rune::{El, row, text};
use rune_kit::{Keybind, Kit, headless};

const RECORDER_HEIGHT: f32 = 28.0;
const RECORDER_PADDING_X: f32 = 8.0;
const RECORDING_BORDER_WIDTH: f32 = 1.5;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeySize {
    Small,
}

pub fn tray_radius(k: &Kit) -> f32 {
    k.radius.md
}

fn recorder_shell(k: &Kit, key: impl rune::IntoMemoKey, recording: bool) -> El {
    let radius = tray_radius(k);
    let base = row()
        .key(key)
        .h(k.text_size(RECORDER_HEIGHT))
        .px(RECORDER_PADDING_X)
        .center_y()
        .radius(radius)
        .fill(k.c.bg_base);
    if recording {
        base.border(RECORDING_BORDER_WIDTH, k.c.border_focus)
    } else {
        k.elevate(base, k.elevation.input())
    }
}

pub fn listening(k: &Kit, key: impl rune::IntoMemoKey, label: &str, held: &[String]) -> El {
    let content = if held.is_empty() {
        text(label.to_owned())
            .key("prompt")
            .font(k.ty.ui_compact)
            .color(k.c.text_base)
    } else {
        Keybind::new(held).build(k).key("held").a11y_hidden()
    };
    recorder_shell(k, key, true).child(content)
}

pub fn tray(k: &Kit, key: impl rune::IntoMemoKey, _size: KeySize, parts: &[String]) -> El {
    recorder_shell(k, key, false).child(Keybind::new(parts).build(k).a11y_hidden())
}

pub fn cap(k: &Kit, label: &str, _size: KeySize, _down: bool) -> El {
    Keybind::new(&[label]).build(k).key(label)
}

pub fn placeholder(k: &Kit, label: &str) -> El {
    recorder_shell(k, "off", false).child(
        text(label.to_owned())
            .font(k.ty.ui_compact)
            .color(k.c.text_faint),
    )
}

pub fn rejection_alert(k: &Kit, message: impl Into<String>) -> El {
    headless::ShortcutRecorder::<()>::error_alert(
        text(message.into())
            .font(k.ty.small_medium)
            .color(k.c.danger.fg)
            .wrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime, col};

    struct State {
        dark: bool,
        held: Vec<String>,
        parts: Vec<String>,
        conflict: Option<String>,
    }

    fn view(s: &State, _cx: &mut Cx<State>) -> El {
        let k = crate::view::base_kit(s.dark);
        let mut root = col()
            .padding(16.0)
            .gap(8.0)
            .child(tray(k, "bound", KeySize::Small, &s.parts))
            .child(listening(k, "recording", "Press shortcut", &s.held))
            .child(placeholder(k, "Off"))
            .child(cap(k, "Return", KeySize::Small, false));
        if let Some(msg) = &s.conflict {
            root = root.child(rejection_alert(k, msg.clone()));
        }
        root
    }

    #[test]
    fn keycaps_render_with_rune_keybind_and_announce_rejections_as_alert() {
        for dark in [true, false] {
            let state = State {
                dark,
                held: vec!["Ctrl".into(), "Shift".into()],
                parts: vec!["Alt".into(), "Return".into()],
                conflict: Some("Ctrl C is used by Copy.".into()),
            };
            let mut rt = Runtime::new(state, view, (640.0, 480.0), Env::new(dark, 1.0));
            rt.frame(0.0);

            let elements = rt.elements();
            assert!(
                elements.iter().any(|e| e.text.as_deref() == Some("Return")),
                "expected Return keycap"
            );
            assert!(
                elements.iter().any(|e| e.text.as_deref() == Some("Off")),
                "expected Off placeholder"
            );
            let recording = elements
                .iter()
                .find(|e| e.key.as_deref() == Some("recording"))
                .expect("recording shell");
            assert!(recording.border_color.is_some());
            assert!(recording.loop_phase.is_none());

            let bound = elements
                .iter()
                .find(|e| e.key.as_deref() == Some("bound"))
                .expect("bound tray");
            assert!(bound.border_color.is_none());

            let alert = elements
                .iter()
                .find(|e| e.role == "alert")
                .expect("inline rejection alert");
            assert_eq!(alert.key.as_deref(), Some("error"));
            assert_eq!(alert.text.as_deref(), Some("Ctrl C is used by Copy."));
        }
    }
}
