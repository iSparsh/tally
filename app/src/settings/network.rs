use std::path::PathBuf;

use rune::{El, TextEdit, row};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit,
    SegmentedControl, TextInput,
};
use tally_core::config::{Integration, Integrations, TailnetProtocol};
use tally_core::location::display_local;
use tally_core::nearby::rclone::CloudRemote;
use tally_core::needs::Need;

use super::{
    CAPTURE, CAPTURE_PAGE, EntryRow, Panel, ROW_GAP, ROW_ICON, ROW_MIN_H, ROW_PX, ROW_PY,
    SettingsState, SubPage, entry_row, go, row_text, segment_kit,
};
use crate::integrations::{self, Fix};
use crate::lucide;
use crate::services::TailscaleAsk;
use crate::state::{Ui, stray};

const RECEIVE_LIMITS: [(&str, u32); 5] = [
    ("5 min", 5),
    ("10 min", 10),
    ("30 min", 30),
    ("1 hour", 60),
    ("Never", 0),
];
const PROTOCOLS: [(&str, TailnetProtocol); 3] = [
    ("Auto", TailnetProtocol::Auto),
    ("SFTP", TailnetProtocol::Sftp),
    ("SMB", TailnetProtocol::Smb),
];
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
const GROUPS: [(&str, &[Integration]); 3] = [
    ("Devices", &[Integration::Tailscale, Integration::LocalSend]),
    ("Servers", &[Integration::Servers]),
    (
        "Online Drives",
        &[
            Integration::GoogleDrive,
            Integration::OneDrive,
            Integration::OtherDrives,
        ],
    ),
];

pub fn tab(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    let capturing = CAPTURE.with(|c| c.borrow().is_some());
    if query.is_empty()
        && !capturing
        && let Some(SubPage::Integration(which)) = &settings.page
    {
        return Some(page(s, k, settings, *which));
    }
    let config = s.services.config();
    let mut p = Panel::new(k, query);
    for (title, group) in GROUPS {
        p.section(title);
        for &which in group {
            let on = config.integrations.on(which);
            let standing = integrations::standing(s, which);
            let note = if on && !standing.note.is_empty() {
                standing.note
            } else {
                integrations::about(which).to_owned()
            };
            p.custom(
                integrations::title(which),
                integrations::about(which),
                entry_row(
                    k,
                    EntryRow {
                        key: format!("integration-{which:?}"),
                        icon: integrations::icon(which),
                        title: integrations::title(which).to_owned(),
                        note,
                        failed: false,
                        on,
                        locked: false,
                    },
                    move |s| s.services.switch_integration(s.id, which, !on),
                    move |s| go(s, super::NETWORK_TAB, Some(SubPage::Integration(which))),
                ),
            );
        }
    }
    if capturing || !query.is_empty() {
        for which in Integration::ALL {
            CAPTURE_PAGE.with(|at| at.set(Some(which)));
            p.section(integrations::title(which));
            settings_of(&mut p, s, settings, which);
        }
        CAPTURE_PAGE.with(|at| at.set(None));
    }
    p.finish()
}

fn page(s: &Ui, k: &Kit, settings: &SettingsState, which: Integration) -> El {
    let config = s.services.config();
    let on = config.integrations.on(which);
    let mut p = Panel::new(k, "");
    p.section("");
    p.toggle(
        integrations::title(which),
        integrations::about(which),
        on,
        move |s: &mut Ui| s.services.switch_integration(s.id, which, !on),
    );
    if !on {
        return p.finish().unwrap_or_else(rune::col);
    }
    let callout = (which != Integration::Servers)
        .then(|| integrations::callout(s, k, which))
        .flatten();
    if which == Integration::Tailscale && s.nearby.tailscale.is_ready() {
        let standing = integrations::standing(s, which);
        p.custom(
            "Connection",
            &standing.note,
            control_row(
                k,
                "Connection",
                &standing.note,
                integrations::ask_button(s, k, TailscaleAsk::Disconnect),
            ),
        );
    }
    let mut out = rune::col().w_full().gap(12.0).children(p.finish());
    if let Some(callout) = callout {
        out = out.child(callout);
    }
    let mut p = Panel::new(k, "");
    p.section(match which {
        Integration::Servers => "Support",
        which if which.is_drive() => "Drives",
        _ => "Settings",
    });
    settings_of(&mut p, s, settings, which);
    out.children(p.finish())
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

fn change(s: &mut Ui, edit: impl FnOnce(&mut Integrations)) {
    s.services.update_config(|c| edit(&mut c.integrations));
}

fn settings_of(p: &mut Panel, s: &Ui, settings: &SettingsState, which: Integration) {
    match which {
        Integration::Tailscale => tailscale(p, s, settings),
        Integration::LocalSend => localsend(p, s, settings),
        Integration::Servers => servers(p, s),
        Integration::GoogleDrive | Integration::OneDrive | Integration::OtherDrives => {
            drives(p, s, which)
        }
    }
}

fn tailscale(p: &mut Panel, s: &Ui, settings: &SettingsState) {
    let config = s.services.config();
    let now = &config.integrations;
    p.toggle(
        "Show devices in sidebar",
        "",
        now.tailnet_in_sidebar,
        |s: &mut Ui| change(s, |i| i.tailnet_in_sidebar = !i.tailnet_in_sidebar),
    );
    p.toggle(
        "Show offline devices",
        "",
        now.tailnet_offline,
        |s: &mut Ui| change(s, |i| i.tailnet_offline = !i.tailnet_offline),
    );
    let k = p.k;
    p.choice(
        "Open devices with",
        "Auto uses SMB for Windows and SFTP for the rest.",
        SegmentedControl::new(
            &PROTOCOLS.map(|(label, _)| label),
            PROTOCOLS
                .iter()
                .position(|(_, value)| *value == now.tailnet_protocol),
        )
        .fit()
        .on_pick(|s: &mut Ui, index, _| {
            change(s, |i| i.tailnet_protocol = PROTOCOLS[index].1);
        })
        .build(segment_kit(k)),
    );
    p.field(
        "User name",
        "Your login on those devices, when it is not the same as here.",
        TextInput::new(&settings.tailnet_user)
            .width(None)
            .label("User name")
            .placeholder("Same as here")
            .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                Some(state) => &mut state.tailnet_user,
                None => stray(&mut s.stray),
            })
            .on_submit(|s: &mut Ui, _| commit_user(s))
            .on_blur(|s: &mut Ui, _| commit_user(s))
            .build(k),
    );
}

fn commit_user(s: &mut Ui) {
    let Some(name) = s
        .settings
        .as_ref()
        .map(|state| state.tailnet_user.text.trim().to_owned())
    else {
        return;
    };
    if !name.is_empty() && !tally_core::nearby::tailscale::valid_login(&name) {
        crate::actions::error_with_location(
            s,
            "Could not save the user name",
            "A user name has no spaces, slashes or colons.".to_owned(),
            None,
        );
        return;
    }
    change(s, |i| i.tailnet_user = name);
}

fn localsend(p: &mut Panel, s: &Ui, settings: &SettingsState) {
    let config = s.services.config();
    let now = &config.integrations;
    let k = p.k;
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
    p.choice(
        "Stop receiving after",
        "",
        SegmentedControl::new(
            &RECEIVE_LIMITS.map(|(label, _)| label),
            RECEIVE_LIMITS
                .iter()
                .position(|(_, minutes)| *minutes == now.receive_minutes),
        )
        .fit()
        .on_pick(|s: &mut Ui, index, _| {
            change(s, |i| i.receive_minutes = RECEIVE_LIMITS[index].1);
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Accept files without asking",
        "Anyone on this network can send you files while receiving is on.",
        now.receive_without_asking,
        |s: &mut Ui| change(s, |i| i.receive_without_asking = !i.receive_without_asking),
    );
    p.toggle(
        "Require a PIN",
        "The sender types a code shown here.",
        now.receive_pin,
        |s: &mut Ui| change(s, |i| i.receive_pin = !i.receive_pin),
    );
    p.field(
        "Save to",
        "",
        TextInput::new(&settings.receive_folder)
            .width(None)
            .label("Save to")
            .placeholder(display_local(&tally_core::nearby::default_receive_dir()))
            .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                Some(state) => &mut state.receive_folder,
                None => stray(&mut s.stray),
            })
            .on_submit(|s: &mut Ui, _| commit_folder(s))
            .on_blur(|s: &mut Ui, _| commit_folder(s))
            .build(k),
    );
}

fn commit_folder(s: &mut Ui) {
    let Some(typed) = s
        .settings
        .as_ref()
        .map(|state| state.receive_folder.text.trim().to_owned())
    else {
        return;
    };
    if typed.is_empty() {
        change(s, |i| i.receive_folder = None);
        return;
    }
    let folder = match typed.strip_prefix('~') {
        Some(rest) => dirs::home_dir()
            .unwrap_or_default()
            .join(rest.trim_start_matches('/')),
        None => PathBuf::from(&typed),
    };
    if !folder.is_absolute() {
        crate::actions::error_with_location(
            s,
            "Could not save the folder",
            "Type the whole path, like ~/Downloads.".to_owned(),
            None,
        );
        return;
    }
    s.services.offload(
        s.id,
        move || (folder.is_dir(), folder),
        move |s, _, (there, folder)| {
            if there {
                change(s, |i| i.receive_folder = Some(folder));
            } else {
                crate::actions::error_with_location(
                    s,
                    "Could not save the folder",
                    format!("There is no folder at {typed}."),
                    None,
                );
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
            p.field(title, note, integrations::command_line(k, command));
        } else {
            p.custom(
                title,
                note,
                control_row(k, title, &format!("Install {}", need.label()), rune::el()),
            );
        }
    }
}

fn drives(p: &mut Panel, s: &Ui, which: Integration) {
    let k = p.k;
    let standing = integrations::standing(s, which);
    let ready = !matches!(standing.fix, Some(Fix::Install(_)));
    let mine: Vec<&CloudRemote> = s
        .cloud_remotes
        .iter()
        .filter(|remote| Integration::for_backend(&remote.backend) == which)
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
    if which == Integration::OtherDrives {
        if mine.is_empty() && ready {
            let note = "Run this in a terminal and follow the steps.";
            p.field(
                "Add a drive",
                note,
                integrations::command_line(k, "rclone config"),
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
                integrations::sign_in_button(s, k, which, "Sign In…"),
            ),
        );
    }
}

pub fn fields(config: &Integrations) -> (TextEdit, TextEdit) {
    (
        TextEdit::new(config.tailnet_user.clone()),
        TextEdit::new(
            config
                .receive_folder
                .as_deref()
                .map(display_local)
                .unwrap_or_default(),
        ),
    )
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
                    .map(|command| integrations::command_line(k, command)),
            )
            .build(k),
    )
}
