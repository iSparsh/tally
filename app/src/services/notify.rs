use std::collections::HashMap;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::Value;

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
            self.background(move || {
                let closed = Connection::session().and_then(|bus| {
                    Proxy::new(&bus, NAME, PATH, NAME)?.call::<_, _, ()>("CloseNotification", &id)
                });
                if let Err(error) = closed {
                    tracing::debug!("closing a notification: {error}");
                }
            });
        }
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

fn send(services: &Services, notice: &Notice) -> zbus::Result<()> {
    let bus = Connection::session()?;
    let server = Proxy::new(&bus, NAME, PATH, NAME)?;
    let answers = match notice.window {
        Some(_) => Some(server.receive_all_signals()?),
        None => None,
    };
    let actions: &[&str] = if answers.is_some() {
        &[OPEN, "Open"]
    } else {
        &[]
    };
    let hints = HashMap::from([("desktop-entry", Value::from(crate::APP_ID))]);
    let sent: u32 = server.call(
        "Notify",
        &(
            APP_NAME,
            0u32,
            crate::APP_ID,
            notice.title.as_str(),
            notice.detail.as_str(),
            actions,
            hints,
            DEFAULT_EXPIRY,
        ),
    )?;
    if notice.window.is_some() {
        services.notice.store(sent, Ordering::Release);
    }
    for signal in answers.into_iter().flatten() {
        let header = signal.header();
        let member = header.member().map(|member| member.as_str().to_owned());
        match member.as_deref() {
            Some("ActivationToken") => {
                if let Ok((id, token)) = signal.body().deserialize::<(u32, String)>()
                    && id == sent
                {
                    services.activate(&token);
                }
            }
            Some("ActionInvoked") => {
                if let Ok((id, _)) = signal.body().deserialize::<(u32, String)>()
                    && id == sent
                {
                    services.push_command(AppCommand::Focus {
                        window: notice.window,
                    });
                    return Ok(());
                }
            }
            Some("NotificationClosed") => {
                if let Ok((id, _)) = signal.body().deserialize::<(u32, u32)>()
                    && id == sent
                {
                    return Ok(());
                }
            }
            _ => (),
        }
    }
    Ok(())
}
