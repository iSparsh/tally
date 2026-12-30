use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rune::{AppSpec, TransientParent, WindowSpec};

use crate::services::Services;
use crate::state::{Leaving, Ui};

const STOP_LIMIT: Duration = Duration::from_secs(5);
const HOST_LIMIT: Duration = Duration::from_secs(30);

pub fn spec() -> AppSpec<Ui> {
    let config = Services::global().config();
    let appearance = &config.appearance;
    AppSpec {
        title: "Tally".into(),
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
        .on_field_menu(crate::menus::open_field_menu)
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
        .on_field_menu(crate::menus::open_field_menu)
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
        if s.services.window_working(s.id) {
            match s.services.other_window(s.id) {
                Some(other) => hand_over(s, other),
                None => return step_away(s),
            }
        }
    }
    s.closed = true;
    s.services.registry.remove(s.id);
    s.services.windows_changed();
    s.services.detach(s.id);
    if let Some(request) = chooser {
        s.services.release_chooser(request);
    }
    if s.services.registry.ids().is_empty() && !s.services.chooser_open() {
        tx.quit();
    }
    s.services.wake();
}

fn hand_over(s: &mut Ui, other: u64) {
    let jobs = s.jobs.extract_if(.., |job| job.running).collect();
    let questions = std::mem::take(&mut s.conflicts);
    s.services.hand_over(s.id, other, jobs, questions);
}

fn step_away(s: &mut Ui) {
    s.away = true;
    s.leaving = None;
    s.services.away.store(true, Ordering::Release);
    if !s.services.all_apart()
        && let Some((title, detail)) = crate::operations_ui::background_notice(s)
    {
        s.services.call_back(s.id, title, detail);
    }
}

pub fn come_back(s: &mut Ui) {
    s.away = false;
    s.services.away.store(false, Ordering::Release);
    s.services.show_window(s.id);
    s.services.take_back_notice();
}

pub fn watch_host(services: &Services) {
    let services = services.shared();
    std::thread::Builder::new()
        .name("tally-host".into())
        .spawn(move || {
            loop {
                std::thread::sleep(HOST_LIMIT);
                services.wake();
            }
        })
        .ok();
}

pub fn poll_host(s: &mut Ui, since: Instant, tx: &mut rune::Tx) {
    s.services.take_dirty(s.id);
    s.services.drain(s.id);
    for command in s.services.take_commands_for(s.id) {
        crate::runtime::handle_command(s, command, tx);
    }
    if s.services.serving() {
        s.hosting = Some(Instant::now());
    } else if since.elapsed() >= HOST_LIMIT {
        tx.quit();
    }
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx) {
    match s.leaving {
        Some(Leaving::Stopping { since }) => {
            let Some(left) = STOP_LIMIT.checked_sub(since.elapsed()) else {
                return tx.quit();
            };
            if !s.services.working() {
                return tx.quit();
            }
            tx.wake_after(left);
        }
        Some(Leaving::Background) if s.services.other_window(s.id).is_none() => {
            s.leaving = None;
            return tx.close_window();
        }
        _ => (),
    }
    if !s.away {
        return;
    }
    if let Some(other) = s.services.other_window(s.id) {
        hand_over(s, other);
    } else if !s.services.all_apart() {
        return;
    }
    s.services.close_notice();
    s.away = false;
    s.services.away.store(false, Ordering::Release);
    s.closed = true;
    s.services.registry.remove(s.id);
    s.services.detach(s.id);
    if s.services.registry.ids().is_empty() && !s.services.chooser_open() {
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
    let _ = rune::open_window(window_spec(key, Ui::detached_tab(tab)));
}

pub fn open_pane_window(s: &Ui, pane: &crate::state::Pane) {
    let key = format!("tally-window-{}", s.services.registry.next_id());
    let _ = rune::open_window(window_spec(key, Ui::detached_pane(pane)));
}

pub fn open_new_window(s: &Ui, location: tally_core::location::Location) {
    let key = format!("tally-window-{}", s.services.registry.next_id());
    let state = Ui::new(Some(location), None);
    let _ = rune::open_window(window_spec(key, state));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::AppCommand;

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

    #[test]
    fn a_closed_window_is_not_kept_for_the_next_start() {
        crate::isolated_test::run(
            "windows::tests::a_closed_window_is_not_kept_for_the_next_start",
            || {
                let kept = Ui::new(None, None);
                let closing = Ui::new(None, None);
                let (kept_id, closing_id) = (kept.id, closing.id);
                let services = kept.services.clone();
                let mut rt = rune::Runtime::new(
                    closing,
                    crate::view::view,
                    (1280.0, 800.0),
                    rune::Env::new(true, 1.0),
                );
                rt.poll = Some(crate::runtime::poll);
                assert_eq!(services.registry.ids().len(), 2);
                rt.update(close_window);
                rt.state.add_tab(tally_core::location::Location::Trash);
                rt.frame(0.1);
                assert!(!services.registry.ids().contains(&closing_id));
                assert_eq!(services.registry.ids(), [kept_id]);
            },
        );
    }

    #[test]
    fn a_hidden_host_answers_until_a_browser_window_opens() {
        crate::isolated_test::run(
            "windows::tests::a_hidden_host_answers_until_a_browser_window_opens",
            || {
                let ask = || AppCommand::Action {
                    window: None,
                    action: "navigate".into(),
                    args: serde_json::json!("/usr"),
                    reply: None,
                };
                let host = Ui::new_host();
                let services = host.services.clone();
                assert!(!services.answers_commands());
                services.attach(host.id, std::sync::Arc::new(|| ()));
                assert!(services.registry.ids().is_empty());
                assert!(services.answers_commands());
                services.push_command(ask());
                assert_eq!(services.take_commands_for(host.id).len(), 1);

                let browser = Ui::new(None, None);
                services.attach(browser.id, std::sync::Arc::new(|| ()));
                services.push_command(ask());
                assert!(services.take_commands_for(host.id).is_empty());
                assert_eq!(services.take_commands_for(browser.id).len(), 1);
            },
        );
    }

    #[test]
    fn a_host_stays_while_a_dialog_or_browser_window_is_open() {
        crate::isolated_test::run(
            "windows::tests::a_host_stays_while_a_dialog_or_browser_window_is_open",
            || {
                let services = Ui::new_host().services.clone();
                assert!(!services.serving());
                assert!(services.claim_chooser(7, 70));
                assert!(services.serving());
                services.release_chooser(7);
                assert!(!services.serving());
                let browser = Ui::new(None, None);
                assert!(services.serving());
                services.registry.remove(browser.id);
                assert!(!services.serving());
            },
        );
    }
}
