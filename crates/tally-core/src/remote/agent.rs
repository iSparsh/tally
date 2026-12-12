use std::collections::HashMap;
use std::time::Duration;

use gio::glib;
use glib::variant::ToVariant;

use super::prompt::{self, Reply, Save};

const NAME: &str = "org.gtk.MountOperationHandler";
const PATH: &str = "/org/gtk/MountOperationHandler";
const INTERFACE: &str = "org.gtk.MountOperationHandler";
const ICON: &str = "drive-harddisk";
const REPLY_TYPE: &str = "(ua{sv})";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) enum Outcome {
    Reply(Reply),
    Aborted,
    Unhandled,
    Unavailable,
}

pub(super) fn ask(id: &str, request: &prompt::Request, timeout: Duration) -> Outcome {
    let context = glib::MainContext::new();
    context.block_on(async {
        match glib::future_with_timeout(timeout, ask_inner(id, request, timeout)).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Aborted,
        }
    })
}

async fn ask_inner(id: &str, request: &prompt::Request, timeout: Duration) -> Outcome {
    let Ok(connection) = gio::bus_get_future(gio::BusType::Session).await else {
        return Outcome::Unavailable;
    };
    match call(&connection, id, request, timeout).await {
        Ok(reply) => parse(&reply, request),
        Err(error) if unavailable(&error) => Outcome::Unavailable,
        Err(error)
            if error.matches(gio::DBusError::Timeout) || error.matches(gio::DBusError::NoReply) =>
        {
            close_dialog(&connection).await;
            Outcome::Aborted
        }
        Err(_) => Outcome::Unhandled,
    }
}

pub(super) fn close() {
    let context = glib::MainContext::new();
    context.block_on(async {
        let _ = glib::future_with_timeout(CLOSE_TIMEOUT, async {
            if let Ok(connection) = gio::bus_get_future(gio::BusType::Session).await {
                close_dialog(&connection).await;
            }
        })
        .await;
    });
}

async fn call(
    connection: &gio::DBusConnection,
    id: &str,
    request: &prompt::Request,
    timeout: Duration,
) -> Result<glib::Variant, glib::Error> {
    let (method, parameters) = parameters(id, request);
    let reply_type = glib::VariantTy::new(REPLY_TYPE).ok();
    let timeout = timeout
        .saturating_sub(CLOSE_TIMEOUT)
        .as_millis()
        .min(i32::MAX as u128);
    connection
        .call_future(
            Some(NAME),
            PATH,
            INTERFACE,
            method,
            Some(&parameters),
            reply_type,
            gio::DBusCallFlags::NONE,
            timeout as i32,
        )
        .await
}

async fn close_dialog(connection: &gio::DBusConnection) {
    let _ = glib::future_with_timeout(
        CLOSE_TIMEOUT,
        connection.call_future(
            Some(NAME),
            PATH,
            INTERFACE,
            "Close",
            None,
            None,
            gio::DBusCallFlags::NONE,
            CLOSE_TIMEOUT.as_millis() as i32,
        ),
    )
    .await;
}

fn parameters(id: &str, request: &prompt::Request) -> (&'static str, glib::Variant) {
    match request {
        prompt::Request::Password(request) => {
            let mut flags = 0u32;
            let mut set = |flag: gio::AskPasswordFlags, on: bool| {
                if on {
                    flags |= flag.bits();
                }
            };
            set(gio::AskPasswordFlags::NEED_PASSWORD, request.flags.password);
            set(gio::AskPasswordFlags::NEED_USERNAME, request.flags.user);
            set(gio::AskPasswordFlags::NEED_DOMAIN, request.flags.domain);
            set(
                gio::AskPasswordFlags::SAVING_SUPPORTED,
                request.flags.saving,
            );
            set(
                gio::AskPasswordFlags::ANONYMOUS_SUPPORTED,
                request.flags.anonymous,
            );
            set(gio::AskPasswordFlags::TCRYPT, request.flags.tcrypt);
            (
                "AskPassword",
                glib::Variant::tuple_from_iter([
                    id.to_variant(),
                    request.message.to_variant(),
                    ICON.to_variant(),
                    request.user.to_variant(),
                    request.domain.to_variant(),
                    flags.to_variant(),
                ]),
            )
        }
        prompt::Request::Question(request) => (
            "AskQuestion",
            glib::Variant::tuple_from_iter([
                id.to_variant(),
                request.message.to_variant(),
                ICON.to_variant(),
                glib::Variant::array_from_iter::<String>(
                    request.choices.iter().map(|choice| choice.to_variant()),
                ),
            ]),
        ),
    }
}

fn parse(reply: &glib::Variant, request: &prompt::Request) -> Outcome {
    let Some((response, details)) = reply.get::<(u32, HashMap<String, glib::Variant>)>() else {
        return Outcome::Unhandled;
    };
    match response {
        0 => match request {
            prompt::Request::Password(_) => {
                let Some(password) = details
                    .get("password")
                    .and_then(|value| value.get::<String>())
                else {
                    return Outcome::Unhandled;
                };
                let save = match details
                    .get("password_save")
                    .and_then(|value| value.get::<u32>())
                {
                    Some(1) => Save::ForSession,
                    Some(2) => Save::Permanently,
                    _ => Save::Never,
                };
                Outcome::Reply(Reply::Password {
                    user: None,
                    domain: None,
                    password,
                    save,
                    anonymous: false,
                })
            }
            prompt::Request::Question(_) => {
                let Some(choice) = details.get("choice").and_then(|value| value.get::<i32>())
                else {
                    return Outcome::Unhandled;
                };
                Outcome::Reply(Reply::Choice(choice))
            }
        },
        1 => Outcome::Aborted,
        _ => Outcome::Unhandled,
    }
}

fn unavailable(error: &glib::Error) -> bool {
    error.matches(gio::DBusError::ServiceUnknown)
        || error.matches(gio::DBusError::NameHasNoOwner)
        || error.matches(gio::DBusError::UnknownMethod)
        || error.matches(gio::DBusError::NotSupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glib::variant::ToVariant;

    fn password_request() -> prompt::Request {
        prompt::Request::Password(prompt::Password {
            location: "smb://host/share".into(),
            message: "Authentication Required".into(),
            user: "alice".into(),
            domain: String::new(),
            flags: prompt::Flags {
                password: true,
                ..prompt::Flags::default()
            },
        })
    }

    fn question_request() -> prompt::Request {
        prompt::Request::Question(prompt::Question {
            location: "sftp://host".into(),
            message: "Continue?".into(),
            choices: vec!["Yes".into(), "No".into()],
        })
    }

    fn reply(response: u32, details: &[(&str, glib::Variant)]) -> glib::Variant {
        let details: HashMap<String, glib::Variant> = details
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect();
        glib::Variant::tuple_from_iter([response.to_variant(), details.to_variant()])
    }

    #[test]
    fn a_handled_password_reply_is_parsed() {
        let reply = reply(
            0,
            &[
                ("password", "s3cret".to_variant()),
                ("password_save", 2u32.to_variant()),
            ],
        );
        let Outcome::Reply(Reply::Password {
            password,
            save,
            user,
            domain,
            anonymous,
        }) = parse(&reply, &password_request())
        else {
            panic!("expected a password");
        };
        assert_eq!(password, "s3cret");
        assert_eq!(save, Save::Permanently);
        assert!(user.is_none());
        assert!(domain.is_none());
        assert!(!anonymous);
    }

    #[test]
    fn a_handled_question_reply_is_parsed() {
        let reply = reply(0, &[("choice", 1i32.to_variant())]);
        assert!(matches!(
            parse(&reply, &question_request()),
            Outcome::Reply(Reply::Choice(1))
        ));
    }

    #[test]
    fn aborted_and_unhandled_responses_stop_or_fall_back() {
        assert!(matches!(
            parse(&reply(1, &[]), &password_request()),
            Outcome::Aborted
        ));
        assert!(matches!(
            parse(&reply(2, &[]), &password_request()),
            Outcome::Unhandled
        ));
        assert!(matches!(
            parse(&reply(0, &[]), &password_request()),
            Outcome::Unhandled
        ));
    }

    #[test]
    fn password_requests_carry_the_flags_and_opaque_id() {
        let request = prompt::Request::Password(prompt::Password {
            location: "smb://host/share".into(),
            message: "Authentication Required".into(),
            user: "alice".into(),
            domain: "WORKGROUP".into(),
            flags: prompt::Flags {
                password: true,
                user: true,
                domain: true,
                saving: true,
                anonymous: true,
                tcrypt: false,
            },
        });
        let (method, parameters) = parameters("tally-1-2", &request);
        assert_eq!(method, "AskPassword");
        let (id, message, icon, user, domain, flags): (
            String,
            String,
            String,
            String,
            String,
            u32,
        ) = parameters.get().unwrap();
        assert_eq!(id, "tally-1-2");
        assert_eq!(message, "Authentication Required");
        assert_eq!(icon, ICON);
        assert_eq!(user, "alice");
        assert_eq!(domain, "WORKGROUP");
        assert_eq!(
            flags,
            gio::AskPasswordFlags::NEED_PASSWORD.bits()
                | gio::AskPasswordFlags::NEED_USERNAME.bits()
                | gio::AskPasswordFlags::NEED_DOMAIN.bits()
                | gio::AskPasswordFlags::SAVING_SUPPORTED.bits()
                | gio::AskPasswordFlags::ANONYMOUS_SUPPORTED.bits()
        );
    }

    #[test]
    fn question_requests_carry_choices_in_order() {
        let (method, parameters) = parameters("tally-1-3", &question_request());
        assert_eq!(method, "AskQuestion");
        let (id, _message, _icon, choices): (String, String, String, Vec<String>) =
            parameters.get().unwrap();
        assert_eq!(id, "tally-1-3");
        assert_eq!(choices, vec!["Yes".to_owned(), "No".to_owned()]);
    }
}
