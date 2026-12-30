use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use parking_lot::Mutex;
use rune::TextEdit;
use tally_core::remote::prompt::{self, Cancel, Reply, Request, Save};

use crate::services::{Event, Services};
use crate::state::{Dialog, Ui, stray};

const TIMEOUT: Duration = Duration::from_secs(100);
const POLL: Duration = Duration::from_millis(500);
const ORIGIN_LIFETIME: Duration = Duration::from_secs(300);
const ORIGIN_LIMIT: usize = 64;

static NEXT: AtomicU64 = AtomicU64::new(1);
static ORIGINS: Mutex<Vec<Origin>> = Mutex::new(Vec::new());
static PENDING: LazyLock<Mutex<HashMap<u64, Pending>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Origin {
    key: String,
    window: u64,
    at: Instant,
    count: usize,
}

struct Pending {
    window: u64,
    request: Request,
    reply: Sender<Reply>,
    shown: bool,
}

pub const SAVE_OPTIONS: [(&str, Save); 3] = [
    ("Never", Save::Never),
    ("This session", Save::ForSession),
    ("Permanently", Save::Permanently),
];

pub struct Form {
    save: Save,
    request: Request,
    user: TextEdit,
    domain: TextEdit,
    password: TextEdit,
    error: Option<String>,
}

impl Form {
    fn new(request: Request) -> Form {
        let (user, domain) = match &request {
            Request::Password(request) => (request.user.clone(), request.domain.clone()),
            Request::Question(_) => (String::new(), String::new()),
        };
        Form {
            save: Save::Never,
            request,
            user: TextEdit::new(user),
            domain: TextEdit::new(domain),
            password: TextEdit::new(""),
            error: None,
        }
    }

    pub fn title(&self) -> &'static str {
        match &self.request {
            Request::Password(request) if request.flags.tcrypt => "Unlock Volume",
            Request::Password(_) => "Connect to Server",
            Request::Question(_) => "Confirm Connection",
        }
    }

    pub fn accept(&self) -> &'static str {
        match &self.request {
            Request::Password(request) if request.flags.tcrypt => "Unlock",
            _ => "Connect",
        }
    }

    pub fn message(&self) -> &str {
        match &self.request {
            Request::Password(request) => &request.message,
            Request::Question(request) => &request.message,
        }
    }

    pub fn location(&self) -> &str {
        match &self.request {
            Request::Password(request) => &request.location,
            Request::Question(request) => &request.location,
        }
    }

    pub fn is_question(&self) -> bool {
        matches!(self.request, Request::Question(_))
    }

    pub fn choices(&self) -> &[String] {
        match &self.request {
            Request::Question(request) => &request.choices,
            Request::Password(_) => &[],
        }
    }

    pub fn needs_user(&self) -> bool {
        matches!(&self.request, Request::Password(request) if request.flags.user)
    }

    pub fn needs_domain(&self) -> bool {
        matches!(&self.request, Request::Password(request) if request.flags.domain)
    }

    pub fn needs_password(&self) -> bool {
        matches!(&self.request, Request::Password(request) if request.flags.password)
    }

    pub fn save_index(&self) -> Option<usize> {
        match &self.request {
            Request::Password(p) if p.flags.saving && p.flags.password && !p.flags.tcrypt => {
                SAVE_OPTIONS.iter().position(|(_, save)| *save == self.save)
            }
            _ => None,
        }
    }

    pub fn select_save(&mut self, index: usize) {
        if self.save_index().is_some()
            && let Some((_, save)) = SAVE_OPTIONS.get(index)
        {
            self.save = *save;
        }
    }

    pub fn offers_anonymous(&self) -> bool {
        matches!(&self.request, Request::Password(request) if request.flags.anonymous)
    }

    pub fn user(&self) -> &TextEdit {
        &self.user
    }

    pub fn domain(&self) -> &TextEdit {
        &self.domain
    }

    pub fn password(&self) -> &TextEdit {
        &self.password
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn reply(&self) -> Result<Reply, &'static str> {
        let Request::Password(request) = &self.request else {
            return Err("This request expects a choice.");
        };
        if request.flags.user && self.user.text.trim().is_empty() {
            return Err("Enter a username.");
        }
        if request.flags.domain && self.domain.text.trim().is_empty() {
            return Err("Enter a domain.");
        }
        if request.flags.password && self.password.text.is_empty() {
            return Err("Enter the password.");
        }
        Ok(Reply::Password {
            user: request.flags.user.then(|| self.user.text.trim().to_owned()),
            domain: request
                .flags
                .domain
                .then(|| self.domain.text.trim().to_owned()),
            password: if request.flags.password {
                self.password.text.clone()
            } else {
                String::new()
            },
            save: self.save,
            anonymous: false,
        })
    }

    fn anonymous(&self) -> Option<Reply> {
        match &self.request {
            Request::Password(request) if request.flags.anonymous => Some(Reply::Password {
                user: None,
                domain: None,
                password: String::new(),
                save: Save::Never,
                anonymous: true,
            }),
            _ => None,
        }
    }

    fn choice(&self, index: usize) -> Option<Reply> {
        match &self.request {
            Request::Question(request) if index < request.choices.len() => {
                Some(Reply::Choice(index as i32))
            }
            _ => None,
        }
    }
}

pub fn install() {
    prompt::set_handler(Some(Arc::new(handler)));
}

fn handler(request: Request, cancel: &Cancel) -> Reply {
    let Some(window) = route(&request) else {
        return Reply::Cancel;
    };
    ask_in(
        request,
        cancel,
        TIMEOUT,
        window,
        |window, id| Services::global().push(window, Event::RemoteAuth(id)),
        |window, id| Services::global().push(window, Event::RemoteAuthEnded(id)),
    )
}

fn ask_in(
    request: Request,
    cancel: &Cancel,
    timeout: Duration,
    window: u64,
    show: impl FnOnce(u64, u64),
    hide: impl FnOnce(u64, u64),
) -> Reply {
    let (reply, receive) = bounded(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    PENDING.lock().insert(
        id,
        Pending {
            window,
            request,
            reply,
            shown: false,
        },
    );
    show(window, id);
    let answer = wait(&receive, cancel, timeout);
    if PENDING.lock().remove(&id).is_some() {
        hide(window, id);
    }
    answer
}

fn wait(receive: &Receiver<Reply>, cancel: &Cancel, timeout: Duration) -> Reply {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.cancelled() {
            return Reply::Cancel;
        }
        let now = Instant::now();
        if now >= deadline {
            return Reply::Cancel;
        }
        match receive.recv_timeout(POLL.min(deadline - now)) {
            Ok(reply) => return reply,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Reply::Cancel,
        }
    }
}

fn route(request: &Request) -> Option<u64> {
    let services = Services::global();
    let windows: Vec<u64> = services.registry.ids();
    let key = authority_key(match request {
        Request::Password(request) => &request.location,
        Request::Question(request) => &request.location,
    });
    pick_window(candidates(&key), windows)
}

fn pick_window(candidates: Vec<u64>, windows: Vec<u64>) -> Option<u64> {
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    if candidates.is_empty() && windows.len() == 1 {
        return windows.first().copied();
    }
    None
}

fn candidates(key: &str) -> Vec<u64> {
    let now = Instant::now();
    let mut origins = ORIGINS.lock();
    origins.retain(|origin| now.duration_since(origin.at) < ORIGIN_LIFETIME);
    let mut out = Vec::new();
    for origin in origins.iter().filter(|origin| origin.key == key) {
        if !out.contains(&origin.window) {
            out.push(origin.window);
        }
    }
    out
}

pub fn note_origin(uri: &str, window: u64) {
    let key = authority_key(uri);
    if key.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut origins = ORIGINS.lock();
    origins.retain(|origin| now.duration_since(origin.at) < ORIGIN_LIFETIME);
    if let Some(origin) = origins
        .iter_mut()
        .find(|origin| origin.key == key && origin.window == window)
    {
        origin.at = now;
        origin.count += 1;
        return;
    }
    if origins.len() >= ORIGIN_LIMIT {
        origins.remove(0);
    }
    origins.push(Origin {
        key,
        window,
        at: now,
        count: 1,
    });
}

pub fn clear_origin(uri: &str, window: u64) {
    let key = authority_key(uri);
    let mut origins = ORIGINS.lock();
    for origin in origins.iter_mut() {
        if origin.key == key && origin.window == window {
            origin.count = origin.count.saturating_sub(1);
        }
    }
    origins.retain(|origin| origin.count > 0);
}

pub fn release_window(window: u64) {
    let mut removed = Vec::new();
    {
        let mut pending = PENDING.lock();
        let ids: Vec<u64> = pending
            .iter()
            .filter(|(_, request)| request.window == window)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(request) = pending.remove(&id) {
                removed.push(request);
            }
        }
    }
    for request in removed {
        let _ = request.reply.send(Reply::Cancel);
    }
    ORIGINS.lock().retain(|origin| origin.window != window);
}

pub fn reconcile(window: u64, shown: Option<u64>) {
    let stale: Vec<u64> = PENDING
        .lock()
        .iter()
        .filter(|(id, request)| request.window == window && request.shown && Some(**id) != shown)
        .map(|(id, _)| *id)
        .collect();
    for id in stale {
        answer(id, Reply::Cancel);
    }
}

pub fn take(id: u64) -> Option<Box<Form>> {
    let mut pending = PENDING.lock();
    let pending = pending.get_mut(&id)?;
    if pending.shown {
        return None;
    }
    pending.shown = true;
    Some(Box::new(Form::new(pending.request.clone())))
}

fn answer(id: u64, reply: Reply) -> bool {
    let pending = PENDING.lock().remove(&id);
    pending.is_some_and(|pending| pending.reply.send(reply).is_ok())
}

pub fn decline(id: u64) {
    answer(id, Reply::Cancel);
}

pub fn cancel(s: &mut Ui) {
    if let Some(Dialog::RemoteAuth { id, .. }) = s.dialog.take() {
        answer(id, Reply::Cancel);
    }
}

pub fn submit(s: &mut Ui) {
    let Some(Dialog::RemoteAuth { id, mut form }) = s.dialog.take() else {
        return;
    };
    match form.reply() {
        Ok(reply) => {
            answer(id, reply);
        }
        Err(message) => {
            form.error = Some(message.to_owned());
            s.dialog = Some(Dialog::RemoteAuth { id, form });
        }
    }
}

pub fn submit_anonymous(s: &mut Ui) {
    let Some(Dialog::RemoteAuth { id, form }) = s.dialog.take() else {
        return;
    };
    match form.anonymous() {
        Some(reply) => {
            answer(id, reply);
        }
        None => s.dialog = Some(Dialog::RemoteAuth { id, form }),
    }
}

pub fn choose(s: &mut Ui, index: usize) {
    let Some(Dialog::RemoteAuth { id, form }) = s.dialog.take() else {
        return;
    };
    match form.choice(index) {
        Some(reply) => {
            answer(id, reply);
        }
        None => s.dialog = Some(Dialog::RemoteAuth { id, form }),
    }
}

pub fn user_mut(s: &mut Ui) -> &mut TextEdit {
    match s.dialog.as_mut() {
        Some(Dialog::RemoteAuth { form, .. }) => &mut form.user,
        _ => stray(&mut s.stray),
    }
}

pub fn domain_mut(s: &mut Ui) -> &mut TextEdit {
    match s.dialog.as_mut() {
        Some(Dialog::RemoteAuth { form, .. }) => &mut form.domain,
        _ => stray(&mut s.stray),
    }
}

pub fn password_mut(s: &mut Ui) -> &mut TextEdit {
    match s.dialog.as_mut() {
        Some(Dialog::RemoteAuth { form, .. }) => &mut form.password,
        _ => stray(&mut s.stray),
    }
}

fn authority_key(uri: &str) -> String {
    let clean = tally_core::remote::prompt_location(uri);
    let Some((scheme, rest)) = clean.split_once("://") else {
        return clean;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{scheme}://{}", &rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;

    fn password_request(user: &str, flags: prompt::Flags) -> Request {
        Request::Password(prompt::Password {
            location: "smb://alice@host/share".into(),
            message: "Authentication Required".into(),
            user: user.into(),
            domain: String::new(),
            flags,
        })
    }

    fn offered() -> prompt::Flags {
        prompt::Flags {
            password: true,
            user: true,
            domain: true,
            saving: true,
            anonymous: true,
            tcrypt: false,
        }
    }

    #[test]
    fn passwords_are_unsaved_by_default_and_preserve_spaces() {
        let request = password_request("alice", offered());
        let mut form = Form::new(request);
        form.user.replace_text("  alice  ");
        form.domain.replace_text(" WORKGROUP ");
        form.password.replace_text(" s3cret ");
        let Reply::Password {
            user,
            domain,
            password,
            save,
            anonymous,
        } = form.reply().unwrap()
        else {
            panic!("expected a password reply");
        };
        assert_eq!(user.as_deref(), Some("alice"));
        assert_eq!(domain.as_deref(), Some("WORKGROUP"));
        assert_eq!(password, " s3cret ");
        assert_eq!(save, Save::Never);
        assert!(!anonymous);
    }

    #[test]
    fn saving_requires_consent_and_backend_support() {
        for (supported, selected, expected) in [
            (false, 2, Save::Never),
            (true, 1, Save::ForSession),
            (true, 2, Save::Permanently),
        ] {
            let flags = prompt::Flags {
                saving: supported,
                ..offered()
            };
            let mut form = Form::new(password_request("alice", flags));
            form.domain.replace_text("work");
            form.password.replace_text("fixture");
            form.select_save(selected);
            assert!(matches!(form.reply(), Ok(Reply::Password { save, .. }) if save == expected));
            assert!(matches!(
                form.anonymous(),
                Some(Reply::Password {
                    save: Save::Never,
                    ..
                })
            ));
            form.select_save(0);
            assert!(matches!(
                form.reply(),
                Ok(Reply::Password {
                    save: Save::Never,
                    ..
                })
            ));
        }
    }

    #[test]
    fn requested_identity_fields_are_required_but_not_invented() {
        let mut form = Form::new(password_request("", offered()));
        form.password.replace_text("s3cret");
        assert!(matches!(form.reply(), Err("Enter a username.")));
        form.user.replace_text("alice");
        assert!(matches!(form.reply(), Err("Enter a domain.")));
        form.domain.replace_text("WORKGROUP");
        assert!(form.reply().is_ok());
    }

    #[test]
    fn anonymous_is_only_answerable_when_offered() {
        let request = password_request("", offered());
        assert!(matches!(
            Form::new(request).anonymous(),
            Some(Reply::Password {
                anonymous: true,
                save: Save::Never,
                ..
            })
        ));
        let request = password_request("alice", prompt::Flags::default());
        assert!(Form::new(request).anonymous().is_none());
    }

    #[test]
    fn questions_keep_their_choice_indices() {
        let request = Request::Question(prompt::Question {
            location: "sftp://host".into(),
            message: "The host key is unknown.".into(),
            choices: vec!["Log In Anyway".into(), "Cancel".into()],
        });
        let form = Form::new(request);
        assert_eq!(form.title(), "Confirm Connection");
        assert!(matches!(form.choice(0), Some(Reply::Choice(0))));
        assert!(matches!(form.choice(1), Some(Reply::Choice(1))));
        assert!(form.choice(2).is_none());
    }

    #[test]
    fn a_window_answer_completes_a_pending_request() {
        let request = password_request("alice", offered());
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        let (send, receive) = bounded(1);
        let worker = std::thread::spawn(move || {
            ask_in(
                request,
                &worker_cancel,
                PATIENCE,
                7701,
                move |window, id| send.send((window, id)).unwrap(),
                |_, _| {},
            )
        });
        let (window, id) = receive.recv().unwrap();
        assert_eq!(window, 7701);
        let mut form = take(id).unwrap();
        form.domain.replace_text("WORKGROUP");
        form.password.replace_text("s3cret");
        let expected = form.reply().unwrap();
        assert!(answer(id, expected.clone()));
        assert!(worker.join().unwrap() == expected);
        assert!(take(id).is_none());
    }

    #[test]
    fn timeout_and_window_close_end_the_wait() {
        let request = password_request("alice", offered());
        let (send, receive) = bounded(1);
        let worker = std::thread::spawn(move || {
            ask_in(
                request,
                &Cancel::default(),
                PATIENCE,
                7702,
                move |window, id| send.send((window, id)).unwrap(),
                |_, _| {},
            )
        });
        let (_, id) = receive.recv().unwrap();
        assert!(take(id).is_some());
        release_window(7702);
        assert!(matches!(worker.join().unwrap(), Reply::Cancel));

        let request = password_request("alice", offered());
        let reply = ask_in(
            request,
            &Cancel::default(),
            Duration::ZERO,
            7703,
            |_, _| {},
            |_, _| {},
        );
        assert!(matches!(reply, Reply::Cancel));
    }

    #[test]
    fn dropping_the_dialog_cancels_the_prompt_it_was_showing() {
        let request = password_request("alice", offered());
        let (send, receive) = bounded(1);
        let worker = std::thread::spawn(move || {
            ask_in(
                request,
                &Cancel::default(),
                PATIENCE,
                7901,
                move |window, id| send.send((window, id)).unwrap(),
                |_, _| {},
            )
        });
        let (_, id) = receive.recv().unwrap();
        assert!(take(id).is_some());
        reconcile(7901, Some(id));
        reconcile(7901, None);
        assert!(matches!(worker.join().unwrap(), Reply::Cancel));
    }

    #[test]
    fn return_never_trusts_an_unknown_host_and_escape_cancels_the_prompt() {
        for key in [rune::Key::Enter, rune::Key::Escape] {
            let mut f = crate::keys::tests::Fixture::new(&["a.txt"]);
            let window = f.rt.state.id;
            let request = Request::Question(prompt::Question {
                location: "sftp://host".into(),
                message: "The host key is unknown.".into(),
                choices: vec!["Log In Anyway".into(), "Cancel".into()],
            });
            let (send, receive) = bounded(1);
            let worker = std::thread::spawn(move || {
                ask_in(
                    request,
                    &Cancel::default(),
                    PATIENCE,
                    window,
                    move |_, id| send.send(id).unwrap(),
                    |_, _| {},
                )
            });
            let id = receive.recv().unwrap();
            let form = take(id).unwrap();
            f.set(|s| s.dialog = Some(Dialog::RemoteAuth { id, form }));
            let open = |s: &Ui| matches!(s.dialog, Some(Dialog::RemoteAuth { .. }));
            f.assert_return_never_answers(open);
            f.assert_return_never_confirms("Log In Anyway", open);
            f.focus_button("Cancel");
            f.press(key);
            assert!(f.rt.state.dialog.is_none());
            assert!(matches!(worker.join().unwrap(), Reply::Cancel));
        }
    }

    #[test]
    fn password_fields_never_expose_their_value() {
        let mut f = crate::keys::tests::Fixture::new(&["a.txt"]);
        let mut form = Form::new(password_request("alice", offered()));
        form.password.replace_text("hunter2-secret");
        f.set(|s| {
            s.dialog = Some(Dialog::RemoteAuth {
                id: 0,
                form: Box::new(form),
            })
        });
        let elements = f.rt.elements();
        assert!(
            elements
                .iter()
                .any(|e| e.focusable && f.rt.element_is_secure(&e.path)),
            "password field"
        );
        let leaked = f.rt.elements().into_iter().any(|e| {
            [e.text, e.label, e.description, e.help]
                .into_iter()
                .flatten()
                .any(|t| t.contains("hunter2"))
        });
        assert!(!leaked, "an element exposes the password");
        let spoken = format!("{:?}", f.rt.accessibility_tree());
        assert!(spoken.contains("label: \"Password\"") || spoken.contains("Some(\"Password\")"));
        assert!(!spoken.contains("hunter2"));
        f.set(|s| s.dialog = None);
    }

    #[test]
    fn an_ambiguous_origin_declines_instead_of_guessing() {
        assert_eq!(pick_window(vec![4], vec![2, 4]), Some(4));
        assert_eq!(pick_window(vec![], vec![3]), Some(3));
        assert_eq!(pick_window(vec![4, 5], vec![4, 5]), None);
        assert_eq!(pick_window(vec![], vec![2, 4]), None);
        assert_eq!(pick_window(vec![9], vec![2, 4]), Some(9));
        assert_eq!(pick_window(vec![9], vec![]), Some(9));
    }

    #[test]
    fn origins_match_hosts_without_carrying_password_suffixes() {
        assert_eq!(
            authority_key("smb://alice:s3cret@host/share"),
            "smb://alice@host"
        );
        note_origin("smb://alice:s3cret@host/first", 7801);
        note_origin("smb://alice:other@host/second", 7801);
        note_origin("smb://alice@host/third", 7802);
        let key = authority_key("smb://alice@host/elsewhere");
        assert_eq!(candidates(&key), vec![7801, 7802]);
        release_window(7801);
        assert_eq!(candidates(&key), vec![7802]);
        release_window(7802);
        assert!(candidates(&key).is_empty());
        note_origin("dav://host/a", 7803);
        note_origin("dav://host/b", 7803);
        clear_origin("dav://host/c", 7803);
        assert_eq!(candidates("dav://host"), vec![7803]);
        clear_origin("dav://host", 7803);
        assert!(candidates("dav://host").is_empty());
    }
}
