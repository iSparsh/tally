use std::sync::atomic::{AtomicU64, Ordering};

use rune::{AppSpec, TransientParent, WindowSpec};

use crate::services::Services;
use crate::state::Ui;

pub fn spec() -> AppSpec<Ui> {
    let appearance = tally_core::config::Config::load().config.appearance;
    AppSpec {
        title: "Tally",
        size: (appearance.window_width, appearance.window_height),
        min_size: Some((560.0, 380.0)),
        init: || Ui::new(None, None),
        view: crate::view::view,
        scenes: &[],
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(crate::runtime::setup),
        poll: Some(crate::runtime::poll),
        on_key: Some(crate::keys::on_key),
    }
}

pub fn window_spec(key: impl Into<String>, state: Ui) -> WindowSpec<Ui> {
    let id = state.id;
    let services = state.services.clone();
    let app = rune::App::new(spec())
        .on_close(close_window)
        .keep_running()
        .on_window(move |handle| services.attach_window(id, handle.clone()));
    WindowSpec::from_app(key, app).state(state)
}

pub fn chooser_spec(key: impl Into<String>, state: Ui) -> WindowSpec<Ui> {
    let parent = state
        .chooser
        .as_ref()
        .and_then(|chooser| chooser.request.parent_window.as_deref())
        .and_then(transient_parent);
    let modal = state
        .chooser
        .as_ref()
        .is_some_and(|chooser| chooser.request.modal);
    let app = rune::App::new(spec())
        .on_close(close_window)
        .on_quit(quit_chooser)
        .keep_running();
    let mut spec = WindowSpec::from_app(key, app).state(state);
    if let Some(parent) = parent {
        spec = spec.transient_for(parent);
        if modal {
            spec = spec.modal(true);
        }
        spec = spec.on_ready(|handle| {
            if let Some(outcome) = handle.transient_outcome() {
                tracing::debug!("chooser window parent: {outcome:?}");
            }
        });
    }
    spec
}

fn transient_parent(identifier: &str) -> Option<TransientParent> {
    TransientParent::parse_foreign(identifier)
}

pub fn attach(services: &Services, slot: &AtomicU64, handle: &rune::WindowHandle) {
    let id = slot.load(Ordering::Acquire);
    if id != 0 {
        services.attach_window(id, handle.clone());
    }
}

pub fn close_window(s: &mut Ui, tx: &mut rune::Tx) {
    if s.chooser.is_some() {
        crate::actions::cancel_chooser(s);
    }
    let chooser = s.chooser_request.take();
    if chooser.is_none() {
        crate::actions::save_layout(s);
    }
    s.services.registry.remove(s.id);
    s.services.detach(s.id);
    if let Some(request) = chooser {
        s.services.release_chooser(request);
    }
    if s.services.registry.list().is_empty() && !s.services.chooser_open() {
        tx.quit();
    }
}

fn quit_chooser(s: &mut Ui, _tx: &mut rune::Tx) {
    if s.chooser.is_some() {
        crate::actions::cancel_chooser(s);
    }
    if let Some(request) = s.chooser_request.take() {
        s.services.release_chooser(request);
    }
}

pub fn open_tab_window(s: &Ui, tab: &crate::state::Tab) {
    let key = format!("tally-window-{}", s.services.registry.next_id());
    let mut state = Ui::new(Some(tab.panes[0].location.clone()), None);
    if let Some(second) = tab.panes.get(1) {
        state.toggle_split();
        state.navigate(second.location.clone());
        state.tab_mut().active = tab.active;
        state.tab_mut().split_ratio = tab.split_ratio;
    }
    let _ = rune::open_window(window_spec(key, state));
}

pub fn open_new_window(s: &Ui, location: tally_core::location::Location) {
    let key = format!("tally-window-{}", s.services.registry.next_id());
    let state = Ui::new(Some(location), None);
    let _ = rune::open_window(window_spec(key, state));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooser_parent_accepts_portal_window_handles() {
        assert!(matches!(
            transient_parent("wayland:tally-owner"),
            Some(TransientParent::WaylandXdgForeign(handle)) if handle == "tally-owner"
        ));
        assert!(matches!(
            transient_parent("x11:3a00007"),
            Some(TransientParent::X11Window(0x3a00007))
        ));
        assert!(transient_parent("").is_none());
        assert!(transient_parent("wayland:").is_none());
        assert!(transient_parent("x11:0").is_none());
        assert!(transient_parent("tally:owner").is_none());
    }
}
