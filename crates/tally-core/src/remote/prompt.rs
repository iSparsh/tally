use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Save {
    Never,
    ForSession,
    Permanently,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub password: bool,
    pub user: bool,
    pub domain: bool,
    pub saving: bool,
    pub anonymous: bool,
    pub tcrypt: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Password {
    pub location: String,
    pub message: String,
    pub user: String,
    pub domain: String,
    pub flags: Flags,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub location: String,
    pub message: String,
    pub choices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Password(Password),
    Question(Question),
}

#[derive(Clone, PartialEq, Eq)]
pub enum Reply {
    Password {
        user: Option<String>,
        domain: Option<String>,
        password: String,
        save: Save,
        anonymous: bool,
    },
    Choice(i32),
    Cancel,
    Unhandled,
}

#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::Release);
    }
}

pub type Handler = dyn Fn(Request, &Cancel) -> Reply + Send + Sync + 'static;

static HANDLER: Mutex<Option<Arc<Handler>>> = Mutex::new(None);

pub fn set_handler(handler: Option<Arc<Handler>>) -> Option<Arc<Handler>> {
    let mut slot = HANDLER.lock().unwrap_or_else(|error| error.into_inner());
    std::mem::replace(&mut *slot, handler)
}

pub(crate) fn handler() -> Option<Arc<Handler>> {
    HANDLER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn password(location: &str) -> Request {
        Request::Password(Password {
            location: location.into(),
            message: "Authentication Required".into(),
            user: "alice".into(),
            domain: String::new(),
            flags: Flags {
                password: true,
                saving: true,
                ..Flags::default()
            },
        })
    }

    #[test]
    fn handlers_see_requests_and_can_cancel_through_the_token() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let handler: Arc<Handler> = Arc::new(move |request, cancel| {
            record.lock().unwrap().push(request);
            assert!(!cancel.cancelled());
            Reply::Cancel
        });
        let reply = handler(password("smb://host/share"), &Cancel::default());
        assert!(matches!(reply, Reply::Cancel));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_installed_handler_is_replaced_and_restored() {
        let first: Arc<Handler> = Arc::new(|_, _| Reply::Unhandled);
        let second: Arc<Handler> = Arc::new(|_, _| Reply::Choice(1));
        let previous = set_handler(Some(first.clone()));
        assert!(previous.is_none());
        let previous = set_handler(Some(second.clone()));
        assert!(Arc::ptr_eq(previous.as_ref().unwrap(), &first));
        assert!(matches!(
            handler().unwrap()(password("sftp://host"), &Cancel::default()),
            Reply::Choice(1)
        ));
        set_handler(previous);
        set_handler(None);
    }

    #[test]
    fn cancel_is_shared_across_clones() {
        let cancel = Cancel::default();
        let clone = cancel.clone();
        assert!(!clone.cancelled());
        cancel.set();
        assert!(clone.cancelled());
    }
}
