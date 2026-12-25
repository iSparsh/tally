use rune::{El, Icon, Tx, row, text};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, Spinner,
};
use tally_core::config::Integration;
use tally_core::nearby::tailscale::TailscaleState;
use tally_core::needs::{Missing, Need};

use crate::actions;
use crate::lucide;
use crate::services::{TailscaleAsk, sign_in_key};
use crate::state::Ui;

const COMMAND_RADIUS: f32 = 6.0;
const SPINNER: f32 = 14.0;

pub fn title(which: Integration) -> &'static str {
    match which {
        Integration::Tailscale => "Tailscale",
        Integration::LocalSend => "LocalSend",
        Integration::Servers => "Network Servers",
        Integration::GoogleDrive => "Google Drive",
        Integration::OneDrive => "OneDrive",
        Integration::OtherDrives => "Other Online Drives",
    }
}

pub fn about(which: Integration) -> &'static str {
    match which {
        Integration::Tailscale => "Open and send files to your own devices anywhere.",
        Integration::LocalSend => "Send and receive files on this network.",
        Integration::Servers => "Open SFTP, SMB, WebDAV, FTP and NFS folders.",
        Integration::GoogleDrive | Integration::OneDrive => {
            "Files stay online and load only when you open them."
        }
        Integration::OtherDrives => "Dropbox, pCloud and other drives you added to rclone.",
    }
}

pub fn icon(which: Integration) -> &'static Icon {
    match which {
        Integration::Tailscale => &lucide::MONITOR,
        Integration::LocalSend => &lucide::WIFI,
        Integration::Servers => &lucide::SERVER,
        Integration::GoogleDrive | Integration::OneDrive | Integration::OtherDrives => {
            &lucide::CLOUD
        }
    }
}

pub enum Fix {
    Install(Need),
    Run(String, Option<TailscaleAsk>),
    Ask(TailscaleAsk),
    SignIn(Integration),
}

pub struct Standing {
    pub note: String,
    pub fix: Option<Fix>,
}

impl Standing {
    fn fine(note: impl Into<String>) -> Self {
        Self {
            note: note.into(),
            fix: None,
        }
    }

    fn needs(note: impl Into<String>, fix: Fix) -> Self {
        Self {
            note: note.into(),
            fix: Some(fix),
        }
    }

    fn missing(need: Need) -> Self {
        Self::needs(
            format!("{} is not installed", need.label()),
            Fix::Install(need),
        )
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    match n {
        0 => format!("No {many}"),
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    }
}

pub fn standing(s: &Ui, which: Integration) -> Standing {
    let missing = &s.missing;
    match which {
        Integration::Tailscale => tailscale_standing(s),
        Integration::LocalSend => Standing::fine(if s.nearby.receiver.is_some() {
            "Receiving"
        } else {
            "Ready"
        }),
        Integration::Servers => match [Need::Gvfs, Need::GvfsSmb, Need::GvfsNfs]
            .into_iter()
            .find(|need| missing.lacks(*need))
        {
            Some(need) => Standing::missing(need),
            None => Standing::fine("Ready"),
        },
        Integration::GoogleDrive | Integration::OneDrive | Integration::OtherDrives => {
            if let Some(need) = [Need::Rclone, Need::Fuse]
                .into_iter()
                .find(|need| missing.lacks(*need))
            {
                return Standing::missing(need);
            }
            let drives = s
                .cloud_remotes
                .iter()
                .filter(|remote| Integration::for_backend(&remote.backend) == which)
                .count();
            if drives == 0 && which != Integration::OtherDrives {
                Standing::needs("Not signed in", Fix::SignIn(which))
            } else {
                Standing::fine(count(drives, "drive", "drives"))
            }
        }
    }
}

fn tailscale_standing(s: &Ui) -> Standing {
    if let Some((asked, command)) = &s.nearby.tailscale_refused {
        return Standing::needs(
            "Needs your permission",
            Fix::Run(command.clone(), Some(*asked)),
        );
    }
    match &s.nearby.tailscale {
        _ if !s.nearby.tailscale_loaded => Standing::fine(""),
        TailscaleState::NotInstalled => Standing::missing(Need::Tailscale),
        TailscaleState::DaemonStopped => {
            Standing::needs("Not running", Fix::Ask(TailscaleAsk::Start))
        }
        TailscaleState::SignedOut => Standing::needs("Signed out", Fix::Ask(TailscaleAsk::SignIn)),
        TailscaleState::Disconnected => {
            Standing::needs("Disconnected", Fix::Ask(TailscaleAsk::Connect))
        }
        TailscaleState::NeedsPermission { command } => {
            Standing::needs("Needs your permission", Fix::Run(command.clone(), None))
        }
        TailscaleState::Error(error) => Standing::fine(error.clone()),
        TailscaleState::Ready { peers, .. } => {
            let online = peers.iter().filter(|peer| peer.online).count();
            Standing::fine(count(online, "device online", "devices online"))
        }
    }
}

pub fn look(s: &mut Ui) {
    s.services
        .offload(s.id, Missing::look, |s, _, missing| s.missing = missing);
}

pub fn ask_label(ask: TailscaleAsk) -> &'static str {
    match ask {
        TailscaleAsk::Start => "Start Tailscale",
        TailscaleAsk::Connect => "Connect",
        TailscaleAsk::Disconnect => "Disconnect",
        TailscaleAsk::SignIn => "Sign In…",
    }
}

pub fn ask(s: &mut Ui, ask: TailscaleAsk) {
    if s.nearby.tailscale_asking.is_none() {
        s.nearby.tailscale_asking = Some(ask);
        s.services.ask_tailscale(s.id, ask);
    }
}

pub fn sign_in(s: &mut Ui, which: Integration) {
    if s.nearby.signing_in.is_none() {
        s.nearby.signing_in = Some(which);
        s.services.sign_in_drive(s.id, which);
    }
}

pub fn command_line(k: &Kit, command: &str) -> El {
    let copied = command.to_owned();
    row()
        .key("command-line")
        .w_full()
        .pl(12.0)
        .pr(4.0)
        .py(4.0)
        .gap(8.0)
        .items_center()
        .radius(COMMAND_RADIUS)
        .fill(k.c.bg_deep)
        .child(
            text(command.to_owned())
                .font(k.ty.mono)
                .color(k.c.text_base)
                .selectable(true)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
        .child(
            IconButton::new(&lucide::COPY)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .help("Copy Command")
                .on_press(move |_: &mut Ui, tx: &mut Tx| {
                    tx.copy_then(copied.clone(), |s: &mut Ui, done, _| {
                        if done.is_ok() {
                            actions::toast(s, "Command copied", None);
                        }
                    });
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        )
}

fn small(k: &Kit, label: &str, press: impl Fn(&mut Ui) + 'static) -> El {
    Button::new(label)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(press)
        .build(k)
        .press_scale(crate::view::PRESS_SCALE)
}

fn busy(k: &Kit, label: &str, cancel: Option<Integration>) -> El {
    let waiting = row()
        .gap(8.0)
        .items_center()
        .child(Spinner::new().size(SPINNER).build(k))
        .child(
            text(label.to_owned())
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    match cancel {
        Some(which) => waiting.child(small(k, "Cancel", move |s: &mut Ui| {
            s.services.cancel_mount(&sign_in_key(which));
        })),
        None => waiting,
    }
}

pub fn ask_button(s: &Ui, k: &Kit, wanted: TailscaleAsk) -> El {
    if s.nearby.tailscale_asking.is_some() {
        return busy(k, "Asking Tailscale…", None);
    }
    small(k, ask_label(wanted), move |s: &mut Ui| ask(s, wanted))
}

pub fn sign_in_button(s: &Ui, k: &Kit, which: Integration, label: &str) -> El {
    if s.nearby.signing_in == Some(which) {
        return busy(k, "Finish in your browser", Some(which));
    }
    small(k, label, move |s: &mut Ui| sign_in(s, which))
}

pub fn callout(s: &Ui, k: &Kit, which: Integration) -> Option<El> {
    let standing = standing(s, which);
    let built = match standing.fix? {
        Fix::Install(need) => Callout::neutral()
            .icon(&lucide::DOWNLOAD)
            .title(format!("Install {}", need.label()))
            .children(
                s.missing
                    .command(need)
                    .map(|command| command_line(k, command)),
            ),
        Fix::Run(command, asked) => {
            let callout = Callout::neutral()
                .icon(&lucide::TERMINAL)
                .title("Run this once to let Tally use Tailscale")
                .child(command_line(k, &command));
            match asked {
                Some(asked) => callout.trailing(ask_button(s, k, asked)),
                None => callout,
            }
        }
        Fix::Ask(wanted) => Callout::neutral()
            .icon(icon(which))
            .title(format!("Tailscale is {}", standing.note.to_lowercase()))
            .trailing(ask_button(s, k, wanted)),
        Fix::SignIn(which) => Callout::neutral()
            .icon(&lucide::CLOUD)
            .title(format!("Sign in to {}", title(which)))
            .trailing(sign_in_button(s, k, which, "Sign In…")),
    };
    Some(built.build(k))
}
