use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use tally_core::background::Desk;
use tally_core::journal::Plan;
use tally_core::operations::{Conflict, OpReport};

use crate::actions::kind_label;
use crate::operations_ui::{alone_notice, finished_notice, question_notice};
use crate::services::awake;
use crate::services::notify::{Post, close, deliver};

const REPLACED: &[u8] = b" (deleted)";
const ACTIVATION: &str = "XDG_ACTIVATION_TOKEN";

#[derive(Default)]
pub struct Desktop {
    shown: Arc<AtomicU32>,
    awake: Arc<Mutex<Option<OwnedFd>>>,
}

fn installed() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(
            |path| match path.as_os_str().as_bytes().strip_suffix(REPLACED) {
                Some(name) => OsStr::from_bytes(name).into(),
                None => path,
            },
        )
        .filter(|path| path.is_file())
        .unwrap_or_else(|| crate::SELF_EXE.into())
}

fn offer(shown: &AtomicU32, title: &str, detail: &str, offers_open: bool) {
    let post = Post {
        title,
        detail,
        replaces: shown.load(Ordering::Acquire),
        offers_open,
    };
    let mut token = None;
    let opened = deliver(&post, &mut token, |sent| {
        shown.store(sent, Ordering::Release)
    });
    if matches!(opened, Ok(true)) {
        let mut command = Command::new(installed());
        command.envs(token.map(|token| (ACTIVATION, token)));
        let _ = tally_core::process::spawn_detached(&mut command);
    }
}

impl Desk for Desktop {
    fn alone(&self, plan: &Plan) {
        let awake = self.awake.clone();
        let shown = self.shown.clone();
        let (title, detail) = alone_notice(kind_label(plan.kind));
        std::thread::spawn(move || {
            *awake.lock() = awake::hold().ok();
            offer(&shown, &title, &detail, true)
        });
    }

    fn asked(&self, conflict: &Conflict) {
        self.awake.lock().take();
        let (title, detail) = question_notice(conflict);
        offer(&self.shown, &title, &detail, true);
    }

    fn finished(&self, report: &OpReport) {
        let (title, detail) = finished_notice(&report.operation, report);
        offer(&self.shown, &title, &detail, false);
    }

    fn handed_over(&self) {
        close(self.shown.load(Ordering::Acquire));
    }
}
