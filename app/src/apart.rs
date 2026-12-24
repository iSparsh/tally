use std::os::fd::OwnedFd;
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
use crate::services::notify::{Post, deliver};

const ACTIVATION: &str = "XDG_ACTIVATION_TOKEN";

#[derive(Default)]
pub struct Desktop {
    shown: Arc<AtomicU32>,
    awake: Mutex<Option<OwnedFd>>,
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
        let mut command = Command::new(crate::SELF_EXE);
        command.envs(token.map(|token| (ACTIVATION, token)));
        let _ = tally_core::process::spawn_detached(&mut command);
    }
}

impl Desk for Desktop {
    fn alone(&self, plan: &Plan) {
        *self.awake.lock() = awake::hold().ok();
        let shown = self.shown.clone();
        let (title, detail) = alone_notice(kind_label(plan.kind));
        std::thread::spawn(move || offer(&shown, &title, &detail, true));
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
}
