use tally_core::session::Session;

use super::*;

impl Services {
    pub fn windows_changed(&self) {
        let windows: Vec<_> = self
            .registry
            .list()
            .into_iter()
            .map(|window| window.definition)
            .collect();
        if !windows.is_empty() {
            *self.session.lock() = windows;
            let _ = self.saver.queue.send(saver::Save::Session);
        }
    }

    pub(super) fn write_session(&self) {
        let _writing = self.session_file.lock();
        let windows = self.session.lock().clone();
        if windows.is_empty() {
            return;
        }
        if let Err(error) = Session::running(windows).save_to(&Session::path()) {
            tracing::warn!("saving open tabs: {error:#}");
        }
    }

    pub fn finish_session(&self) {
        let _writing = self.session_file.lock();
        let windows = std::mem::take(&mut *self.session.lock());
        let path = Session::path();
        if !self.config().general.restore_last_window {
            let _ = std::fs::remove_file(path);
        } else if !windows.is_empty()
            && let Err(error) = Session::finished(windows).save_to(&path)
        {
            tracing::warn!("saving open tabs: {error:#}");
        }
    }

    pub fn last_session(&self) -> Vec<WindowDef> {
        Session::take_from(&Session::path())
            .filter(|session| session.crashed() || self.config.read().general.restore_last_window)
            .map(|session| session.windows)
            .unwrap_or_default()
    }
}
