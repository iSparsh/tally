use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gio::DBusSignalFlags;
use gio::glib::MainContext;
use gio::prelude::*;
use tally_core::bus::{self, Object, Options};

use super::*;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const APP_NAME: &str = "Tally";
const DEFAULT_EXPIRY: i32 = -1;
const OPEN: &str = "default";

struct Notice {
    title: String,
    detail: String,
    window: Option<u64>,
}

pub struct Post<'a> {
    pub title: &'a str,
    pub detail: &'a str,
    pub replaces: u32,
    pub offers_open: bool,
}

#[derive(Default)]
struct Answer {
    token: RefCell<Option<String>>,
    opened: Cell<Option<bool>>,
}

pub struct Opened {
    pub token: Option<String>,
}

impl Services {
    pub fn notify(&self, title: String, detail: String) {
        self.announce(Notice {
            title,
            detail,
            window: None,
        });
    }

    pub fn call_back(&self, window: u64, title: String, detail: String) {
        self.announce(Notice {
            title,
            detail,
            window: Some(window),
        });
    }

    pub fn take_back_notice(&self) {
        let id = self.notice.swap(0, Ordering::AcqRel);
        if id != 0 {
            self.background(move || close(id));
        }
    }

    pub fn close_notice(&self) {
        close(self.notice.swap(0, Ordering::AcqRel));
    }

    fn announce(&self, notice: Notice) {
        let services = self.shared();
        let sent = std::thread::Builder::new()
            .name("tally-notice".into())
            .spawn(move || {
                if let Err(error) = send(&services, &notice) {
                    tracing::debug!("desktop notification: {error}");
                }
            });
        if let Ok(sending) = sent
            && self.op_controls.lock().is_empty()
        {
            let _ = sending.join();
        }
    }
}

pub fn close(id: u32) {
    if id == 0 {
        return;
    }
    let closed = bus::session().map_err(Into::into).and_then(|bus| {
        Object::new(&bus, NAME, PATH, NAME).call::<()>("CloseNotification", &(id,))
    });
    if let Err(error) = closed {
        tracing::debug!("closing a notification: {error}");
    }
}

fn send(services: &Services, notice: &Notice) -> anyhow::Result<()> {
    let post = Post {
        title: &notice.title,
        detail: &notice.detail,
        replaces: 0,
        offers_open: notice.window.is_some(),
    };
    let opened = deliver(&post, |sent| {
        if notice.window.is_some() {
            services.notice.store(sent, Ordering::Release);
        }
    })?;
    if let Some(opened) = opened {
        if let Some(token) = opened.token {
            services.activate(&token);
        }
        services.push_command(AppCommand::Focus {
            window: notice.window,
        });
    }
    Ok(())
}

pub fn deliver(post: &Post, delivered: impl FnOnce(u32)) -> anyhow::Result<Option<Opened>> {
    let bus = bus::session()?;
    if !post.offers_open {
        delivered(notify(&bus, post, &[])?);
        return Ok(None);
    }
    let context = MainContext::new();
    context.with_thread_default(|| {
        let id = Rc::new(Cell::new(0));
        let answer = Rc::new(Answer::default());
        let _signals = bus.subscribe_to_signal(
            Some(NAME),
            Some(NAME),
            None,
            Some(PATH),
            None,
            DBusSignalFlags::NONE,
            {
                let (id, answer) = (id.clone(), answer.clone());
                move |signal| answer.hear(id.get(), signal.signal_name, signal.parameters)
            },
        );
        let closed = bus.connect_closed({
            let context = context.clone();
            move |_, _, _| context.wakeup()
        });
        let sent = notify(&bus, post, &[OPEN, "Open"]);
        if let Ok(sent) = sent {
            id.set(sent);
            delivered(sent);
            while answer.opened.get().is_none() && !bus.is_closed() {
                context.iteration(true);
            }
        }
        bus.disconnect(closed);
        sent.map(|_| {
            (answer.opened.get() == Some(true)).then(|| Opened {
                token: answer.token.take(),
            })
        })
    })?
}

fn notify(bus: &gio::DBusConnection, post: &Post, actions: &[&str]) -> anyhow::Result<u32> {
    let hints = Options::from([("desktop-entry", crate::APP_ID.to_variant())]);
    let (sent,) = Object::new(bus, NAME, PATH, NAME).call(
        "Notify",
        &(
            APP_NAME,
            post.replaces,
            crate::APP_ID,
            post.title,
            post.detail,
            actions,
            hints,
            DEFAULT_EXPIRY,
        ),
    )?;
    Ok(sent)
}

impl Answer {
    fn hear(&self, sent: u32, member: &str, body: &gio::glib::Variant) {
        if body.n_children() == 0 || body.child_value(0).get() != Some(sent) {
            return;
        }
        match member {
            "ActivationToken" => *self.token.borrow_mut() = body.child_value(1).get(),
            "ActionInvoked" => self.opened.set(Some(true)),
            "NotificationClosed" if self.opened.get().is_none() => self.opened.set(Some(false)),
            _ => (),
        }
    }
}
