mod agent;
pub mod prompt;

use gio::glib;
use gio::prelude::*;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::entry::{Entry, EntryKind, system_time_from_unix};

const ATTRIBUTES: &str = "standard::name,standard::type,standard::size,standard::fast-content-type,standard::is-hidden,standard::is-backup,standard::symlink-target,time::modified,standard::target-uri,id::file,id::filesystem,etag::value";
const FAST_CONTENT_TYPE: &str = "standard::fast-content-type";
const MOUNT_TIMEOUT: Duration = Duration::from_secs(120);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(100);
const DEADLINE_COMPACT_MIN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Version {
    filesystem: Option<String>,
    id: Option<String>,
    etag: Option<String>,
    #[serde(with = "file_type")]
    kind: gio::FileType,
    size: Option<u64>,
    modified: Option<u64>,
}

mod file_type {
    use gio::FileType;
    use gio::glib::translate::IntoGlib;
    use serde::{Deserialize, Deserializer, Serializer};

    const KINDS: [FileType; 7] = [
        FileType::Unknown,
        FileType::Regular,
        FileType::Directory,
        FileType::SymbolicLink,
        FileType::Special,
        FileType::Shortcut,
        FileType::Mountable,
    ];

    pub fn serialize<S: Serializer>(kind: &FileType, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_i32(kind.into_glib())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<FileType, D::Error> {
        let written = i32::deserialize(from)?;
        let known = KINDS.into_iter().find(|kind| kind.into_glib() == written);
        Ok(known.unwrap_or(FileType::Unknown))
    }
}

impl Version {
    fn from_info(info: &gio::FileInfo) -> Self {
        let number = |name: &str| {
            info.has_attribute(name)
                .then(|| info.attribute_uint64(name))
        };
        Self {
            filesystem: info.attribute_string("id::filesystem").map(Into::into),
            id: info.attribute_string("id::file").map(Into::into),
            etag: info.etag().map(Into::into),
            kind: info.file_type(),
            size: number("standard::size"),
            modified: number("time::modified"),
        }
    }

    pub(crate) fn of(path: &std::path::Path) -> Result<Self> {
        let info = crate::operations::gio_file(path).query_info(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )?;
        Ok(Self::from_info(&info))
    }

    pub(crate) fn verify(&self, path: &std::path::Path) -> Result<()> {
        anyhow::ensure!(
            self == &Self::of(path)?,
            "The remote item changed. Refresh the folder and try again."
        );
        Ok(())
    }
}

static NEXT_AUTH: AtomicU64 = AtomicU64::new(0);
static AGENT_TURN: Mutex<()> = Mutex::new(());

struct DeadlineState {
    started: bool,
    next_id: u64,
    queue: BinaryHeap<Reverse<(Instant, u64)>>,
    active: HashMap<u64, gio::Cancellable>,
}

struct DeadlineScheduler {
    state: Mutex<DeadlineState>,
    wake: Condvar,
}

static DEADLINES: LazyLock<DeadlineScheduler> = LazyLock::new(|| DeadlineScheduler {
    state: Mutex::new(DeadlineState {
        started: false,
        next_id: 0,
        queue: BinaryHeap::new(),
        active: HashMap::new(),
    }),
    wake: Condvar::new(),
});

struct DeadlineGuard {
    id: Option<u64>,
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let mut state = DEADLINES.state.lock().unwrap_or_else(|e| e.into_inner());
        let DeadlineState { queue, active, .. } = &mut *state;
        if active.remove(&id).is_some() {
            if active.is_empty() {
                queue.clear();
            } else if queue.len()
                > active
                    .len()
                    .saturating_mul(2)
                    .saturating_add(DEADLINE_COMPACT_MIN)
            {
                queue.retain(|Reverse((_, queued))| active.contains_key(queued));
            }
        }
    }
}

fn run_deadline_loop() {
    let mut expired = Vec::new();
    loop {
        {
            let mut state = DEADLINES.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let now = Instant::now();
                while let Some(&Reverse((due, id))) = state.queue.peek() {
                    if due > now && state.active.contains_key(&id) {
                        break;
                    }
                    state.queue.pop();
                    if let Some(cancel) = state.active.remove(&id) {
                        expired.push(cancel);
                    }
                }
                if !expired.is_empty() {
                    break;
                }
                match state.queue.peek() {
                    Some(&Reverse((next, _))) => {
                        let wait = next.saturating_duration_since(Instant::now());
                        if !wait.is_zero() {
                            state = DEADLINES
                                .wake
                                .wait_timeout(state, wait)
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                    None => {
                        state = DEADLINES
                            .wake
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        }
        for cancel in expired.drain(..) {
            cancel.cancel();
        }
    }
}

fn arm_deadline(timeout: Duration, cancel: &gio::Cancellable) -> DeadlineGuard {
    if timeout.is_zero() {
        cancel.cancel();
        return DeadlineGuard { id: None };
    }
    let Some(due) = Instant::now().checked_add(timeout) else {
        return DeadlineGuard { id: None };
    };
    let mut state = DEADLINES.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.started {
        let spawned = std::thread::Builder::new()
            .name("tally-remote-deadline".into())
            .spawn(run_deadline_loop);
        if spawned.is_ok() {
            state.started = true;
        } else {
            return DeadlineGuard { id: None };
        }
    }
    let id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1);
    let wake = state
        .queue
        .peek()
        .is_none_or(|&Reverse((head, _))| due < head);
    state.queue.push(Reverse((due, id)));
    state.active.insert(id, cancel.clone());
    drop(state);
    if wake {
        DEADLINES.wake.notify_one();
    }
    DeadlineGuard { id: Some(id) }
}

fn with_deadline<T>(
    timeout: Duration,
    cancel: &gio::Cancellable,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _guard = arm_deadline(timeout, cancel);
    match f() {
        Ok(value) => Ok(value),
        Err(_) if cancel.is_cancelled() => bail!("listing timed out"),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn pending_deadlines() -> (usize, usize) {
    let state = DEADLINES.state.lock().unwrap_or_else(|e| e.into_inner());
    (state.active.len(), state.queue.len())
}

pub fn list(uri: &str) -> Result<Vec<Entry>> {
    list_with_timeout(uri, MOUNT_TIMEOUT)
}

fn list_with_timeout(uri: &str, timeout: Duration) -> Result<Vec<Entry>> {
    let cleaned = prompt_location(uri);
    let uri = cleaned.as_str();
    ensure_server(uri)?;
    let cancel = gio::Cancellable::new();
    with_deadline(timeout, &cancel, || enumerate(uri, &cancel))
}

fn is_hierarchical_scheme(uri: &str) -> bool {
    let Some((scheme, _)) = uri.split_once("://") else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "file"
            | "sftp"
            | "ssh"
            | "smb"
            | "cifs"
            | "webdav"
            | "dav"
            | "davs"
            | "ftp"
            | "ftps"
            | "ftpis"
            | "nfs"
            | "afp"
            | "afc"
    )
}

fn is_plain_uri_segment(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes != b"."
        && bytes != b".."
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn enumerate(uri: &str, cancel: &gio::Cancellable) -> Result<Vec<Entry>> {
    let folder = gio::File::for_uri(uri);
    let open = || {
        folder.enumerate_children(
            ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
    };
    let children = match open() {
        Err(e) if e.matches(gio::IOErrorEnum::NotMounted) => {
            mount_with(uri, cancel)?;
            open()?
        }
        other => other?,
    };
    let container = children.container();
    let container_uri = container.uri();
    let mut shared_folder: Arc<OsString> = if container_uri.ends_with('/') {
        Arc::new(OsString::from(container_uri.as_str()))
    } else {
        let mut base = String::with_capacity(container_uri.len() + 1);
        base.push_str(container_uri.as_str());
        base.push('/');
        Arc::new(OsString::from(base))
    };
    let plain_ok = is_hierarchical_scheme(container_uri.as_str());
    let mut out = Vec::new();
    while let Some(info) = children.next_file(Some(cancel))? {
        let Some(name) = crate::named::name(&info) else {
            continue;
        };
        let raw = name.as_os_str();
        let mut entry = if plain_ok && is_plain_uri_segment(raw.as_bytes()) {
            Entry::from_uri(Arc::clone(&shared_folder), raw, raw)
        } else {
            let child = children.child(&info);
            let child_uri = child.uri();
            let (child_folder, leaf) = crate::entry::split_path(Path::new(child_uri.as_str()));
            if child_folder != shared_folder.as_os_str() {
                shared_folder = Arc::new(child_folder.to_os_string());
            }
            Entry::from_uri(Arc::clone(&shared_folder), leaf, raw)
        };
        entry.set_remote_version(Some(Version::from_info(&info)));
        entry.kind = match info.file_type() {
            gio::FileType::Directory => EntryKind::Dir,
            gio::FileType::SymbolicLink => EntryKind::Symlink,
            gio::FileType::Regular => EntryKind::File,
            _ => EntryKind::Other,
        };
        entry.size = info.attribute_uint64("standard::size");
        entry.set_mime(info.attribute_string(FAST_CONTENT_TYPE).as_deref());
        if info.has_attribute("standard::symlink-target") {
            entry.set_link_target(info.symlink_target());
        }
        entry.modified = info
            .has_attribute("time::modified")
            .then(|| info.attribute_uint64("time::modified"))
            .and_then(|secs| system_time_from_unix(secs as i64));
        entry.hidden = (info.has_attribute("standard::is-hidden") && info.is_hidden())
            || entry.name.starts_with('.');
        entry.backup = info.has_attribute("standard::is-backup") && info.is_backup();
        entry.set_real_path(
            info.attribute_string("standard::target-uri")
                .and_then(|target| crate::location::uri_to_path(&target)),
        );
        out.push(entry);
    }
    Ok(out)
}

pub fn mount(uri: &str) -> Result<()> {
    let cancel = gio::Cancellable::new();
    mount_with(uri, &cancel)
}

fn mount_with(uri: &str, cancel: &gio::Cancellable) -> Result<()> {
    let cleaned = prompt_location(uri);
    let uri = cleaned.as_str();
    ensure_server(uri)?;
    if cancel.is_cancelled() {
        bail!("connection cancelled");
    }
    let context = glib::MainContext::new();
    let (result, auth) = context.block_on(async {
        let file = gio::File::for_uri(uri);
        let op = gio::MountOperation::new();
        let auth = attach(&op, uri);
        let watcher = cancel.connect_cancelled({
            let auth = auth.clone();
            move |_| auth.abort()
        });
        let result = glib::future_with_timeout(
            MOUNT_TIMEOUT,
            file.mount_enclosing_volume_future(gio::MountMountFlags::NONE, Some(&op)),
        )
        .await;
        if let Some(watcher) = watcher {
            cancel.disconnect_cancelled(watcher);
        }
        auth.finish();
        (result, auth)
    });
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.matches(gio::IOErrorEnum::AlreadyMounted) => Ok(()),
        Ok(Err(error)) => {
            if let Some(reason) = auth.refusal() {
                bail!("{reason}");
            }
            Err(error).context("the connection failed")
        }
        Err(_) => {
            if let Some(reason) = auth.refusal() {
                bail!("{reason}");
            }
            bail!("connection timed out")
        }
    }
}

pub fn unmount(uri: &str) -> Result<()> {
    let file = gio::File::for_uri(uri);
    let mount = file.find_enclosing_mount(gio::Cancellable::NONE)?;
    anyhow::ensure!(
        mount.root().equal(&file) && !file.is_native() && mount.can_unmount(),
        "the network mount changed"
    );
    let context = glib::MainContext::new();
    context
        .block_on(gio::glib::future_with_timeout(
            MOUNT_TIMEOUT,
            mount.unmount_with_operation_future(
                gio::MountUnmountFlags::NONE,
                gio::MountOperation::NONE,
            ),
        ))
        .context("disconnect timed out")??;
    Ok(())
}

static GVFS_DIR: OnceLock<PathBuf> = OnceLock::new();

fn gvfs_dir() -> &'static PathBuf {
    GVFS_DIR.get_or_init(|| crate::location::normalize(gio::glib::user_runtime_dir().join("gvfs")))
}

pub(crate) fn is_gvfs_normalized(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let dir_bytes = gvfs_dir().as_os_str().as_bytes();
    let bytes = path.as_os_str().as_bytes();
    bytes
        .strip_prefix(dir_bytes)
        .is_some_and(|rest| rest.is_empty() || rest[0] == b'/' || dir_bytes.ends_with(b"/"))
}

pub fn is_gvfs(path: &std::path::Path) -> bool {
    if crate::location::is_normalized(path) {
        is_gvfs_normalized(path)
    } else {
        path.starts_with(gvfs_dir())
    }
}

struct AuthState {
    id: String,
    location: String,
    cancel: prompt::Cancel,
    pending: AtomicBool,
    agent_pending: AtomicBool,
    refusal: Mutex<Option<&'static str>>,
    handler: Option<Arc<prompt::Handler>>,
    agent: bool,
}

fn attach(op: &gio::MountOperation, uri: &str) -> Arc<AuthState> {
    attach_with(op, uri, true, prompt::handler())
}

fn attach_with(
    op: &gio::MountOperation,
    uri: &str,
    agent: bool,
    handler: Option<Arc<prompt::Handler>>,
) -> Arc<AuthState> {
    let state = Arc::new(AuthState {
        id: format!(
            "tally-{}-{}",
            std::process::id(),
            NEXT_AUTH.fetch_add(1, Ordering::Relaxed)
        ),
        location: prompt_location(uri),
        cancel: prompt::Cancel::default(),
        pending: AtomicBool::new(false),
        agent_pending: AtomicBool::new(false),
        refusal: Mutex::new(None),
        handler,
        agent,
    });
    let password = state.clone();
    op.connect_local("ask-password", false, move |args| {
        let op = args[0].get::<gio::MountOperation>().ok()?;
        op.stop_signal_emission_by_name("ask-password");
        let text = |at: usize| args[at].get::<Option<String>>().ok().flatten();
        let Ok(flags) = args[4].get::<gio::AskPasswordFlags>() else {
            op.reply(gio::MountOperationResult::Aborted);
            return None;
        };
        AuthState::ask(
            &password,
            &op,
            prompt::Request::Password(prompt::Password {
                location: password.location.clone(),
                message: text(1).unwrap_or_default(),
                user: text(2).unwrap_or_default(),
                domain: text(3).unwrap_or_default(),
                flags: flags_from_gio(flags),
            }),
        );
        None
    });
    let question = state.clone();
    op.connect_local("ask-question", false, move |args| {
        let op = args[0].get::<gio::MountOperation>().ok()?;
        op.stop_signal_emission_by_name("ask-question");
        let (Ok(message), Ok(choices)) = (args[1].get::<String>(), args[2].get::<Vec<String>>())
        else {
            op.reply(gio::MountOperationResult::Aborted);
            return None;
        };
        AuthState::ask(
            &question,
            &op,
            prompt::Request::Question(prompt::Question {
                location: question.location.clone(),
                message,
                choices,
            }),
        );
        None
    });
    let aborted = state.clone();
    op.connect_aborted(move |_| aborted.abort());
    op.connect_local("show-processes", false, |args| {
        let op = args[0].get::<gio::MountOperation>().ok()?;
        op.stop_signal_emission_by_name("show-processes");
        op.reply(gio::MountOperationResult::Aborted);
        None
    });
    state
}

impl AuthState {
    fn ask(state: &Arc<AuthState>, op: &gio::MountOperation, request: prompt::Request) {
        if state.cancel.cancelled() {
            op.reply(gio::MountOperationResult::Aborted);
            return;
        }
        if state.handler.is_none() && !state.agent {
            let save = saving(&request);
            let reply = state.resolve(request);
            apply(op, save, &reply);
            return;
        }
        let save = saving(&request);
        state.pending.store(true, Ordering::Release);
        let weak: glib::SendWeakRef<gio::MountOperation> = op.downgrade().into();
        let context = glib::MainContext::ref_thread_default();
        let worker = state.clone();
        let spawned = std::thread::Builder::new()
            .name("tally-mount-auth".into())
            .spawn(move || {
                let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker.resolve(request)
                }))
                .unwrap_or_else(|_| {
                    worker.refuse("The login prompt failed.");
                    prompt::Reply::Unhandled
                });
                context.spawn(async move {
                    worker.pending.store(false, Ordering::Release);
                    if worker.cancel.cancelled() {
                        return;
                    }
                    let weak = weak.into_weak_ref();
                    if let Some(op) = weak.upgrade() {
                        apply(&op, save, &reply);
                    }
                });
            });
        if spawned.is_err() {
            state.pending.store(false, Ordering::Release);
            state.refuse("The login prompt could not start.");
            op.reply(gio::MountOperationResult::Aborted);
        }
    }

    fn resolve(&self, request: prompt::Request) -> prompt::Reply {
        if self.cancel.cancelled() {
            return prompt::Reply::Cancel;
        }
        if self.agent && agent_supports(&request) {
            let _turn = AGENT_TURN.lock().unwrap_or_else(|error| error.into_inner());
            if self.cancel.cancelled() {
                return prompt::Reply::Cancel;
            }
            self.agent_pending.store(true, Ordering::Release);
            let outcome = agent::ask(&self.id, &request, PROMPT_TIMEOUT);
            self.agent_pending.store(false, Ordering::Release);
            match outcome {
                agent::Outcome::Reply(reply) => return valid(&request, reply),
                agent::Outcome::Aborted => return prompt::Reply::Cancel,
                agent::Outcome::Unhandled | agent::Outcome::Unavailable => {}
            }
        }
        if self.cancel.cancelled() {
            return prompt::Reply::Cancel;
        }
        if let Some(handler) = &self.handler {
            let reply = handler(request.clone(), &self.cancel);
            return valid(&request, reply);
        }
        if let prompt::Request::Password(request) = &request
            && request.flags.anonymous
            && request.user.is_empty()
            && (self.location.starts_with("ftp:")
                || self.location.starts_with("ftps:")
                || self.location.starts_with("ftpis:"))
        {
            return prompt::Reply::Password {
                user: None,
                domain: None,
                password: String::new(),
                save: prompt::Save::Never,
                anonymous: true,
            };
        }
        self.refuse(refusal(&request));
        prompt::Reply::Unhandled
    }

    fn abort(&self) {
        self.cancel.set();
        if self.pending.swap(false, Ordering::AcqRel) && self.agent_pending.load(Ordering::Acquire)
        {
            let _ = std::thread::Builder::new()
                .name("tally-mount-auth-close".into())
                .spawn(agent::close);
        }
    }

    fn finish(&self) {
        self.abort();
    }

    fn refuse(&self, reason: &'static str) {
        let mut refusal = self
            .refusal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if refusal.is_none() {
            *refusal = Some(reason);
        }
    }

    fn refusal(&self) -> Option<&'static str> {
        *self
            .refusal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

fn apply(op: &gio::MountOperation, save_allowed: bool, reply: &prompt::Reply) {
    match reply {
        prompt::Reply::Password {
            user,
            domain,
            password,
            save,
            anonymous,
        } => {
            if *anonymous {
                op.set_anonymous(true);
            } else {
                if let Some(user) = user {
                    op.set_username(Some(user));
                }
                if let Some(domain) = domain {
                    op.set_domain(Some(domain));
                }
                op.set_password(Some(password));
                op.set_password_save(if save_allowed {
                    save_from_prompt(*save)
                } else {
                    gio::PasswordSave::Never
                });
            }
            op.reply(gio::MountOperationResult::Handled);
        }
        prompt::Reply::Choice(choice) => {
            op.set_choice(*choice);
            op.reply(gio::MountOperationResult::Handled);
        }
        prompt::Reply::Cancel => op.reply(gio::MountOperationResult::Aborted),
        prompt::Reply::Unhandled => op.reply(gio::MountOperationResult::Unhandled),
    }
}

fn valid(request: &prompt::Request, reply: prompt::Reply) -> prompt::Reply {
    match (request, &reply) {
        (
            prompt::Request::Password(request),
            prompt::Reply::Password {
                user,
                domain,
                anonymous: false,
                ..
            },
        ) => {
            if (request.flags.user && user.is_none()) || (request.flags.domain && domain.is_none())
            {
                return prompt::Reply::Unhandled;
            }
        }
        (
            prompt::Request::Password(request),
            prompt::Reply::Password {
                anonymous: true, ..
            },
        ) if !request.flags.anonymous => return prompt::Reply::Unhandled,
        (prompt::Request::Question(request), prompt::Reply::Choice(choice)) => {
            if *choice < 0 || *choice as usize >= request.choices.len() {
                return prompt::Reply::Unhandled;
            }
        }
        (prompt::Request::Password(_), prompt::Reply::Choice(_))
        | (prompt::Request::Question(_), prompt::Reply::Password { .. }) => {
            return prompt::Reply::Unhandled;
        }
        _ => {}
    }
    reply
}

fn refusal(request: &prompt::Request) -> &'static str {
    match request {
        prompt::Request::Password(request) if request.flags.user && request.flags.domain => {
            "This connection needs a user name and domain, and no login prompt is available."
        }
        prompt::Request::Password(request) if request.flags.user => {
            "This connection needs a user name and password, and no login prompt is available."
        }
        prompt::Request::Password(request) if request.flags.domain => {
            "This connection needs a domain and password, and no login prompt is available."
        }
        prompt::Request::Password(_) => {
            "This connection needs a password, and no login prompt is available."
        }
        prompt::Request::Question(_) => {
            "This connection needs an answer, and no prompt is available."
        }
    }
}

pub fn prompt_location(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return if valid_host(authority) {
            uri.to_owned()
        } else {
            format!("{scheme}://")
        };
    };
    if !valid_host(host) {
        return format!("{scheme}://");
    }
    match userinfo.split(':').next().unwrap_or(userinfo) {
        "" => format!("{scheme}://{host}{tail}"),
        user => format!("{scheme}://{user}@{host}{tail}"),
    }
}

fn valid_host(host: &str) -> bool {
    let port = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((_, "")) => return true,
            Some((_, after)) => match after.strip_prefix(':') {
                Some(port) => port,
                None => return false,
            },
            None => return false,
        },
        None => host.split_once(':').map_or("", |(_, port)| port),
    };
    port.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn has_server(uri: &str) -> bool {
    let Some((_, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    !host.is_empty() && !host.starts_with([':', '?', '#']) && valid_host(host)
}

fn ensure_server(uri: &str) -> Result<()> {
    let virtual_root = uri.split_once("://").is_some_and(|(scheme, rest)| {
        rest.starts_with('/')
            && matches!(
                scheme.to_ascii_lowercase().as_str(),
                "file" | "network" | "smb" | "dns-sd"
            )
    });
    anyhow::ensure!(
        virtual_root || has_server(uri),
        "This address has no server. Write / in a user name or password as %2F."
    );
    Ok(())
}

fn saving(request: &prompt::Request) -> bool {
    match request {
        prompt::Request::Password(request) => request.flags.saving,
        prompt::Request::Question(_) => false,
    }
}

fn agent_supports(request: &prompt::Request) -> bool {
    match request {
        prompt::Request::Password(request) => {
            !request.flags.user && !request.flags.domain && !request.flags.tcrypt
        }
        prompt::Request::Question(_) => true,
    }
}

fn flags_from_gio(flags: gio::AskPasswordFlags) -> prompt::Flags {
    prompt::Flags {
        password: flags.contains(gio::AskPasswordFlags::NEED_PASSWORD),
        user: flags.contains(gio::AskPasswordFlags::NEED_USERNAME),
        domain: flags.contains(gio::AskPasswordFlags::NEED_DOMAIN),
        saving: flags.contains(gio::AskPasswordFlags::SAVING_SUPPORTED),
        anonymous: flags.contains(gio::AskPasswordFlags::ANONYMOUS_SUPPORTED),
        tcrypt: flags.contains(gio::AskPasswordFlags::TCRYPT),
    }
}

fn save_from_prompt(save: prompt::Save) -> gio::PasswordSave {
    match save {
        prompt::Save::Never => gio::PasswordSave::Never,
        prompt::Save::ForSession => gio::PasswordSave::ForSession,
        prompt::Save::Permanently => gio::PasswordSave::Permanently,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::rc::Rc;

    fn handler(
        f: impl Fn(prompt::Request) -> prompt::Reply + Send + Sync + 'static,
    ) -> Arc<prompt::Handler> {
        Arc::new(move |request, _| f(request))
    }

    async fn wait_for(mut done: impl FnMut() -> bool) {
        while !done() {
            glib::timeout_future(Duration::from_millis(5)).await;
        }
    }

    fn password_reply(user: Option<&str>, save: prompt::Save) -> prompt::Reply {
        prompt::Reply::Password {
            user: user.map(str::to_owned),
            domain: None,
            password: "s3cret".into(),
            save,
            anonymous: false,
        }
    }

    #[test]
    fn a_password_callback_answers_the_operation() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let context = glib::MainContext::new();
        context.block_on(async {
            let op = gio::MountOperation::new();
            let replies = Rc::new(RefCell::new(Vec::new()));
            let sink = replies.clone();
            op.connect_reply(move |_, response| sink.borrow_mut().push(response));
            let (answer, pending) = crossbeam_channel::bounded(1);
            let _state = attach_with(
                &op,
                "smb://host/share",
                false,
                Some(handler(move |request| {
                    pending.recv().unwrap();
                    record.lock().unwrap().push(request.clone());
                    assert!(matches!(request, prompt::Request::Password(_)));
                    password_reply(Some("alice"), prompt::Save::ForSession)
                })),
            );
            op.emit_by_name::<()>(
                "ask-password",
                &[
                    &"Authentication Required",
                    &"alice",
                    &"",
                    &(gio::AskPasswordFlags::NEED_PASSWORD
                        | gio::AskPasswordFlags::SAVING_SUPPORTED),
                ],
            );
            assert!(replies.borrow().is_empty());
            answer.send(()).unwrap();
            wait_for(|| op.password().is_some()).await;
            assert_eq!(*replies.borrow(), [gio::MountOperationResult::Handled]);
            assert_eq!(op.username().as_deref(), Some("alice"));
            assert_eq!(op.password().as_deref(), Some("s3cret"));
            assert_eq!(op.password_save(), gio::PasswordSave::ForSession);
            assert!(!op.is_anonymous());
        });
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let prompt::Request::Password(request) = &seen[0] else {
            panic!("expected a password request");
        };
        assert_eq!(request.user, "alice");
        assert!(request.flags.password);
        assert!(request.flags.saving);
    }

    #[test]
    fn a_question_callback_answers_with_the_choice() {
        let context = glib::MainContext::new();
        context.block_on(async {
            let op = gio::MountOperation::new();
            let _state = attach_with(
                &op,
                "sftp://host",
                false,
                Some(handler(|request| match request {
                    prompt::Request::Question(request) => {
                        assert_eq!(
                            request.choices,
                            vec!["Connect".to_owned(), "Cancel".to_owned()]
                        );
                        prompt::Reply::Choice(1)
                    }
                    _ => panic!("expected a question"),
                })),
            );
            let choices: &[&str] = &["Connect", "Cancel"];
            op.emit_by_name::<()>("ask-question", &[&"The server is unknown", &choices]);
            wait_for(|| op.choice() == 1).await;
            assert_eq!(op.choice(), 1);
        });
    }

    #[test]
    fn passwords_are_not_saved_when_the_backend_does_not_offer_it() {
        let context = glib::MainContext::new();
        context.block_on(async {
            let op = gio::MountOperation::new();
            let _state = attach_with(
                &op,
                "sftp://host",
                false,
                Some(handler(|_| {
                    password_reply(Some("alice"), prompt::Save::Permanently)
                })),
            );
            op.emit_by_name::<()>(
                "ask-password",
                &[
                    &"Authentication Required",
                    &"alice",
                    &"",
                    &gio::AskPasswordFlags::NEED_PASSWORD,
                ],
            );
            wait_for(|| op.password().is_some()).await;
            assert_eq!(op.password_save(), gio::PasswordSave::Never);
        });
    }

    #[test]
    fn a_question_with_no_prompt_is_refused_not_answered() {
        let context = glib::MainContext::new();
        let (result, refusal) = context.block_on(async {
            let op = gio::MountOperation::new();
            let result = Rc::new(RefCell::new(None));
            let sink = result.clone();
            op.connect_reply(move |_, response| *sink.borrow_mut() = Some(response));
            let state = attach_with(&op, "sftp://host", false, None);
            let choices: &[&str] = &["Connect", "Cancel"];
            op.emit_by_name::<()>("ask-question", &[&"The server is unknown", &choices]);
            wait_for(|| result.borrow().is_some()).await;
            (*result.borrow(), state.refusal())
        });
        assert_eq!(result, Some(gio::MountOperationResult::Unhandled));
        assert!(refusal.unwrap().contains("no prompt"));
    }

    #[test]
    fn anonymous_ftp_is_used_only_without_a_prompt() {
        let context = glib::MainContext::new();
        context.block_on(async {
            let op = gio::MountOperation::new();
            let _state = attach_with(&op, "ftp://host", false, None);
            op.emit_by_name::<()>(
                "ask-password",
                &[
                    &"Authentication Required",
                    &"",
                    &"",
                    &(gio::AskPasswordFlags::NEED_USERNAME
                        | gio::AskPasswordFlags::ANONYMOUS_SUPPORTED),
                ],
            );
            wait_for(|| op.is_anonymous()).await;
            assert!(op.is_anonymous());
        });
    }

    #[test]
    fn a_required_user_name_must_come_from_the_callback() {
        let request = prompt::Request::Password(prompt::Password {
            location: "smb://host/share".into(),
            message: "Authentication Required".into(),
            user: String::new(),
            domain: String::new(),
            flags: prompt::Flags {
                password: true,
                user: true,
                ..prompt::Flags::default()
            },
        });
        assert!(matches!(
            valid(&request, password_reply(None, prompt::Save::Never)),
            prompt::Reply::Unhandled
        ));
        assert!(matches!(
            valid(&request, password_reply(Some("alice"), prompt::Save::Never)),
            prompt::Reply::Password { .. }
        ));
    }

    #[test]
    fn prompt_locations_never_carry_uri_passwords() {
        assert_eq!(
            prompt_location("smb://alice:s3cret@host/share"),
            "smb://alice@host/share"
        );
        assert_eq!(prompt_location("sftp://host:22/srv"), "sftp://host:22/srv");
        assert_eq!(
            prompt_location("ftp://anonymous@host/x"),
            "ftp://anonymous@host/x"
        );
        assert_eq!(
            prompt_location("sftp://me:pa?ss#word@host/x?y"),
            "sftp://me@host/x?y"
        );
        assert_eq!(prompt_location("sftp://:s3cret@host"), "sftp://host");
        assert_eq!(
            prompt_location("smb://DOM;me:s3cret@host:445/a@b"),
            "smb://DOM;me@host:445/a@b"
        );
        assert_eq!(prompt_location("davs://host/a?b@c"), "davs://host/a?b@c");
        assert_eq!(prompt_location("sftp://u:p/w@host/x"), "sftp://");
        assert_eq!(
            prompt_location("smb://DOM;me:pass/word@host/share"),
            "smb://"
        );
        assert_eq!(prompt_location("sftp://u:a@b:c/d@host"), "sftp://");
        assert_eq!(prompt_location("sftp://u:p%2Fw@host/x"), "sftp://u@host/x");
        assert_eq!(prompt_location("sftp://host:22/a@b"), "sftp://host:22/a@b");
        assert_eq!(prompt_location("sftp://host:/a"), "sftp://host:/a");
        assert_eq!(
            prompt_location("sftp://me:x@[fe80::1]:22/a@b"),
            "sftp://me@[fe80::1]:22/a@b"
        );
        assert_eq!(prompt_location("sftp://[::1]/a"), "sftp://[::1]/a");
        assert_eq!(prompt_location("sftp://[::1]x/a"), "sftp://");
        assert_eq!(
            prompt_location("gphoto2://[usb:001,002]/DCIM"),
            "gphoto2://[usb:001,002]/DCIM"
        );
        assert_eq!(prompt_location("file:///tmp/a@b"), "file:///tmp/a@b");
    }

    #[test]
    fn browsing_virtual_roots_does_not_require_a_server() {
        for uri in ["file:///tmp", "network:///", "smb:///", "dns-sd:///"] {
            ensure_server(uri).unwrap();
        }
    }

    #[test]
    fn an_address_without_a_server_is_refused_before_gio() {
        for uri in [
            "sftp://",
            "sftp:///folder",
            "sftp://u:p/w@host/x",
            "sftp://u@/folder",
        ] {
            let error = list(uri).unwrap_err().to_string();
            assert!(error.contains("no server"), "{error}");
            let error = mount(uri).unwrap_err().to_string();
            assert!(error.contains("no server"), "{error}");
        }
    }

    #[test]
    fn a_choice_outside_the_question_is_rejected() {
        let request = prompt::Request::Question(prompt::Question {
            location: "smb://host/share".into(),
            message: "Continue?".into(),
            choices: vec!["Yes".into(), "No".into()],
        });
        assert!(matches!(
            valid(&request, prompt::Reply::Choice(2)),
            prompt::Reply::Unhandled
        ));
        assert!(matches!(
            valid(&request, prompt::Reply::Choice(-1)),
            prompt::Reply::Unhandled
        ));
        assert!(matches!(
            valid(&request, prompt::Reply::Choice(1)),
            prompt::Reply::Choice(1)
        ));
    }

    static DEADLINE_TEST_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

    #[test]
    fn extensionless_files_list_cleanly_without_content_sniffing() {
        let _gate = DEADLINE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
        let script = b"#!/bin/sh\necho hi\n";
        std::fs::write(dir.path().join("report"), pdf).unwrap();
        std::fs::write(dir.path().join("runner"), script).unwrap();
        let uri = crate::location::file_uri(dir.path());
        let entries = list(&uri).unwrap();
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            assert_eq!(entry.kind, EntryKind::File);
            assert!(entry.error().is_none());
            assert!(entry.remote_version().is_some());
            assert!(!entry.has_rare());
            assert_ne!(entry.known_mime(), Some("application/pdf"));
            assert_ne!(entry.known_mime(), Some("application/x-shellscript"));
        }
        let report = entries.iter().find(|e| &*e.name == "report").unwrap();
        assert_eq!(report.size, pdf.len() as u64);
        assert!(report.shares_folder(&entries[0]));
        assert!(report.shares_folder(&entries[1]));
    }

    #[test]
    fn special_and_plain_names_preserve_identity_and_share_folder() {
        use std::os::unix::ffi::OsStrExt;
        let _gate = DEADLINE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let plain_names = ["plain.txt", ".hidden", "backup~", "a-b_c.d09~"];
        for name in plain_names {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let encoded_name = "hello world#1?.txt";
        std::fs::write(dir.path().join(encoded_name), b"xy").unwrap();
        let raw_bytes = b"raw\xffname";
        let raw_path = dir.path().join(OsStr::from_bytes(raw_bytes));
        std::fs::write(&raw_path, b"xyz").unwrap();
        let uri = crate::location::file_uri(dir.path());
        let entries = list(&uri).unwrap();
        assert_eq!(entries.len(), plain_names.len() + 2);
        let anchor = &entries[0];
        for entry in &entries {
            assert!(
                entry.shares_folder(anchor),
                "folder not shared for {}",
                entry.name
            );
        }
        for name in plain_names {
            let entry = entries.iter().find(|e| &*e.name == name).unwrap();
            assert!(!entry.has_rare(), "unexpected Rare allocation for {name}");
            let expected_uri = gio::File::for_path(dir.path().join(name)).uri();
            assert_eq!(entry.path().as_os_str(), OsStr::new(expected_uri.as_str()));
            assert_eq!(entry.raw_name(), OsStr::new(name));
        }
        let encoded = entries.iter().find(|e| &*e.name == encoded_name).unwrap();
        assert!(encoded.has_rare());
        assert_eq!(encoded.raw_name(), OsStr::new(encoded_name));
        let expected_encoded_uri = gio::File::for_path(dir.path().join(encoded_name)).uri();
        assert_eq!(
            encoded.path().as_os_str(),
            OsStr::new(expected_encoded_uri.as_str())
        );
        let raw_entry = entries
            .iter()
            .find(|e| e.raw_name() == OsStr::from_bytes(raw_bytes))
            .unwrap();
        assert!(raw_entry.has_rare());
        let expected_raw_uri = gio::File::for_path(&raw_path).uri();
        assert_eq!(
            raw_entry.path().as_os_str(),
            OsStr::new(expected_raw_uri.as_str())
        );
        let shared = Arc::new(OsString::from("sftp://host/dir/"));
        let same = Entry::from_uri(
            Arc::clone(&shared),
            OsStr::new("doc.txt"),
            OsStr::new("doc.txt"),
        );
        assert!(!same.has_rare());
        assert_eq!(&*same.name, "doc.txt");
        let renamed = Entry::from_uri(
            Arc::clone(&shared),
            OsStr::new("opaque-id"),
            OsStr::new("Quarterly Report.pdf"),
        );
        assert!(renamed.has_rare());
        assert_eq!(&*renamed.name, "Quarterly Report.pdf");
        assert_eq!(
            renamed.path().as_os_str(),
            OsStr::new("sftp://host/dir/opaque-id")
        );
        assert!(same.shares_folder(&renamed));
    }

    #[test]
    fn deadline_cancellation_fires_promptly_and_isolates_siblings() {
        let _gate = DEADLINE_TEST_GATE
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let short_cancel = gio::Cancellable::new();
        let long_cancel = gio::Cancellable::new();
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        let watcher = short_cancel.connect_cancelled(move |_| {
            let _ = tx.send(());
        });
        let long_result = std::thread::scope(|scope| {
            let long_handle = scope.spawn(|| {
                with_deadline(Duration::from_secs(5), &long_cancel, || {
                    std::thread::sleep(Duration::from_millis(120));
                    Ok(!long_cancel.is_cancelled())
                })
            });
            let short_result: Result<()> =
                with_deadline(Duration::from_millis(40), &short_cancel, || {
                    rx.recv_timeout(Duration::from_secs(2))
                        .map_err(|_| anyhow::anyhow!("did not cancel"))?;
                    bail!("cancelled")
                });
            if let Some(watcher) = watcher {
                short_cancel.disconnect_cancelled(watcher);
            }
            assert!(short_result.unwrap_err().to_string().contains("timed out"));
            assert!(start.elapsed() < Duration::from_millis(500));
            long_handle.join().unwrap()
        });
        assert!(long_result.unwrap());
        let dir = tempfile::tempdir().unwrap();
        let uri = crate::location::file_uri(dir.path());
        let err = list_with_timeout(&uri, Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert_eq!(pending_deadlines(), (0, 0));
    }

    #[test]
    fn concurrent_list_calls_share_timer_without_leaks() {
        let _gate = DEADLINE_TEST_GATE
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let name = if i % 4 == 0 {
                format!("spaced file {i}.txt")
            } else {
                format!("plain_{i}.txt")
            };
            std::fs::write(dir.path().join(name), b"data").unwrap();
        }
        let uri = crate::location::file_uri(dir.path());
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let uri = uri.as_str();
                handles.push(scope.spawn(move || {
                    for _ in 0..25 {
                        let entries = list(uri).unwrap();
                        assert_eq!(entries.len(), 20);
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
        });
        assert_eq!(pending_deadlines(), (0, 0));
    }

    #[test]
    fn nonexistent_and_unreadable_uris_return_errors_cleanly() {
        use std::os::unix::fs::PermissionsExt;
        let _gate = DEADLINE_TEST_GATE.read().unwrap_or_else(|e| e.into_inner());
        let missing = tempfile::tempdir().unwrap();
        let missing_uri = crate::location::file_uri(&missing.path().join("does-not-exist"));
        assert!(list(&missing_uri).is_err());
        if !rustix::process::geteuid().is_root() {
            let locked_parent = tempfile::tempdir().unwrap();
            let locked = locked_parent.path().join("secret");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let result = list(&crate::location::file_uri(&locked));
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(result.is_err());
        }
    }
}
