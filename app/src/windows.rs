use rune::{AppSpec, WindowSpec};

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
    let app = rune::App::new(spec()).on_close(close_window).keep_running();
    WindowSpec::from_app(key, app).state(state)
}

fn close_window(s: &mut Ui, tx: &mut rune::Tx) {
    crate::actions::save_layout(s);
    s.services.registry.remove(s.id);
    s.services.detach(s.id);
    if s.services.registry.list().is_empty() {
        tx.quit();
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
