use rune::{El, row};
use rune_kit::{Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit};
use tally_core::nearby::rclone::CloudRemote;
use tally_core::nearby::tailscale::valid_login;
use tally_core::needs::Need;
use tally_core::plugins::Bundled;
use tally_core::plugins::bundled::{FOLDER, USER, home_path};

use super::{Panel, ROW_GAP, ROW_ICON, ROW_MIN_H, ROW_PX, ROW_PY, row_text, save_plugin_string};
use crate::bundled::{self, Fix};
use crate::lucide;
use crate::services::TailscaleAsk;
use crate::state::Ui;

const SERVERS: [(&str, &str, Need); 4] = [
    (
        "SFTP, FTP and WebDAV",
        "sftp, ftp and https addresses",
        Need::Gvfs,
    ),
    ("Windows shares", "smb addresses", Need::GvfsSmb),
    ("NFS", "nfs addresses", Need::GvfsNfs),
    ("SSHFS", "SFTP servers as an ordinary folder", Need::Sshfs),
];
pub fn rows(p: &mut Panel, s: &Ui, which: Bundled) {
    match which {
        Bundled::Tailscale => tailscale(p, s),
        Bundled::LocalSend => localsend(p, s),
        Bundled::Servers => servers(p, s),
        Bundled::GoogleDrive | Bundled::OneDrive | Bundled::OtherDrives => drives(p, s, which),
    }
}

fn control_row(k: &Kit, title: &str, note: &str, control: El) -> El {
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .items_center()
        .child(row_text(k, title, note))
        .child(control)
}

fn tailscale(p: &mut Panel, s: &Ui) {
    if !s.nearby.tailscale.is_ready() {
        return;
    }
    let k = p.k;
    let note = bundled::standing(s, Bundled::Tailscale).note;
    p.custom(
        "Connection",
        &note,
        control_row(
            k,
            "Connection",
            &note,
            bundled::ask_button(s, k, TailscaleAsk::Disconnect),
        ),
    );
}

fn localsend(p: &mut Panel, s: &Ui) {
    let receiving = s.nearby.receiver.is_some();
    p.action(
        "Receive files",
        if receiving {
            "Other devices can see this one."
        } else {
            ""
        },
        Button::new(if receiving { "Stop" } else { "Receive Now" }).on_press(move |s: &mut Ui| {
            crate::nearby::toggle_receive(s);
            if !receiving {
                s.settings = None;
                s.navigate(tally_core::location::Location::Network);
            }
        }),
    );
}

pub fn commit(s: &mut Ui, which: Bundled, key: &str, value: String) {
    let value = value.trim().to_owned();
    match key {
        USER if !value.is_empty() && !valid_login(&value) => refuse(
            s,
            "Could not save the user name",
            "A user name has no spaces, slashes or colons.".to_owned(),
        ),
        FOLDER if !value.is_empty() => commit_folder(s, which, value),
        _ => save_plugin_string(s, which.id(), key, value),
    }
}

fn refuse(s: &mut Ui, title: &str, why: String) {
    crate::actions::error_with_location(s, title, why, None);
}

fn commit_folder(s: &mut Ui, which: Bundled, typed: String) {
    const REFUSED: &str = "Could not save the folder";
    let Some(folder) = home_path(&typed) else {
        refuse(
            s,
            REFUSED,
            "Type the whole path, like ~/Downloads.".to_owned(),
        );
        return;
    };
    s.services.offload(
        s.id,
        move || folder.is_dir(),
        move |s, _, there| {
            if there {
                save_plugin_string(s, which.id(), FOLDER, typed);
            } else {
                refuse(s, REFUSED, format!("There is no folder at {typed}."));
            }
        },
    );
}

fn servers(p: &mut Panel, s: &Ui) {
    let k = p.k;
    for (title, note, need) in SERVERS {
        if !s.missing.lacks(need) {
            p.custom(
                title,
                note,
                control_row(
                    k,
                    title,
                    note,
                    rune::icon(&lucide::CHECK, ROW_ICON)
                        .color(k.c.icon_muted)
                        .help("Installed"),
                ),
            );
        } else if let Some(command) = s.missing.command(need) {
            p.field(title, note, bundled::command_line(k, command));
        } else {
            p.custom(
                title,
                note,
                control_row(k, title, &format!("Install {}", need.label()), rune::el()),
            );
        }
    }
}

fn drives(p: &mut Panel, s: &Ui, which: Bundled) {
    let k = p.k;
    let standing = bundled::standing(s, which);
    let ready = !matches!(standing.fix, Some(Fix::Install(_)));
    let mine: Vec<&CloudRemote> = s
        .cloud_remotes
        .iter()
        .filter(|remote| Bundled::for_backend(&remote.backend) == which)
        .collect();
    for remote in &mine {
        let mounted = s.managed_mount_path(&remote.name);
        let open = (*remote).clone();
        let note = if mounted.is_some() {
            "Connected"
        } else {
            "Not connected"
        };
        let mut controls = row().gap(8.0).items_center();
        if let Some(path) = mounted {
            let label = remote.name.clone();
            controls = controls.child(
                IconButton::new(&lucide::UNPLUG)
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .help("Disconnect")
                    .on_press(move |s: &mut Ui| {
                        crate::nearby::disconnect_network_mount(s, path.clone(), label.clone());
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            );
        }
        controls = controls.child(
            Button::new("Open")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| {
                    s.settings = None;
                    crate::nearby::open_cloud_remote(s, open.clone());
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        );
        p.custom(
            &remote.name,
            note,
            control_row(k, &remote.name, note, controls),
        );
    }
    if which == Bundled::OtherDrives {
        if mine.is_empty() && ready {
            let note = "Run this in a terminal and follow the steps.";
            p.field(
                "Add a drive",
                note,
                bundled::command_line(k, "rclone config"),
            );
        }
    } else if !mine.is_empty() && ready {
        p.custom(
            "Another account",
            "",
            control_row(
                k,
                "Another account",
                "",
                bundled::sign_in_button(s, k, which, "Sign In…"),
            ),
        );
    }
}

pub fn thumbnails_callout(s: &Ui, k: &Kit) -> Option<El> {
    let need = [Need::Ffmpeg, Need::Poppler, Need::Sandbox]
        .into_iter()
        .find(|need| s.missing.lacks(*need))?;
    Some(
        Callout::neutral()
            .icon(&lucide::DOWNLOAD)
            .title(match need {
                Need::Ffmpeg => "Install FFmpeg to show video frames",
                Need::Poppler => "Install Poppler to show PDF pages",
                _ => "Install Bubblewrap to show previews",
            })
            .children(
                s.missing
                    .command(need)
                    .map(|command| bundled::command_line(k, command)),
            )
            .build(k),
    )
}
