#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unreachable,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )
)]

mod actions;
mod apart;
mod arrivals;
mod auth;
mod browser;
mod bundled;
mod clipboard;
mod decoder;
mod depth;
mod diagnostics;
mod dialogs;
mod drag_card;
#[cfg(test)]
mod fuzz;
mod glance;
mod icons;
mod ipc;
#[cfg(test)]
mod isolated_test;
mod keycaps;
mod keys;
mod lucide;
mod marquee;
mod menus;
mod nearby;
mod operations_ui;
#[cfg(test)]
#[path = "../../crates/tally-core/tests/own_home/mod.rs"]
mod own_home;
mod palette;
#[cfg(test)]
mod patience;
mod plugins;
mod portal;
mod preview;
mod row_key;
mod runtime;
#[cfg(test)]
#[path = "../../crates/tally-core/tests/scripts/mod.rs"]
mod scripts;
mod selection;
mod services;
mod settings;
mod shade;
mod sidebar;
mod state;
mod table;
mod tabs;
mod thumbs;
mod toolbar;
mod view;
mod watch;
mod windows;

use std::path::PathBuf;

use rune::Tx;
use tally_core::location::Location;

use crate::services::{AppCommand, Services};
use crate::state::Ui;

const SELF_EXE: &str = "/proc/self/exe";
const APP_ID: &str = "dev.tally.Tally";

fn main() {
    tally_core::process::return_large_blocks();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(tally_core::worker::POOL_FLAG) {
        std::process::exit(tally_core::worker::serve_pool(&args[1..], decoder::decode));
    }
    if args.first().map(String::as_str) == Some(tally_core::worker::FLAG) {
        std::process::exit(tally_core::worker::serve(&args[1..], decoder::decode));
    }
    if args.first().map(String::as_str) == Some(tally_core::background::FLAG) {
        std::process::exit(tally_core::background::serve(&apart::Desktop::default()));
    }
    tally_core::worker::enable(SELF_EXE);
    let loaded_config = tally_core::config::Config::load();
    init_logging(&loaded_config.config.advanced.log_level);
    let extra = rune::extra_args();
    let mut args: Vec<String> = extra.to_vec();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.first().map(String::as_str) == Some("help") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("tally {}", tally_core::version());
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "config")
        && args.get(pos + 1).map(String::as_str) == Some("validate")
    {
        let path = args
            .get(pos + 2)
            .map(PathBuf::from)
            .unwrap_or_else(tally_core::config::Config::path);
        let diagnostics = tally_core::config::Config::validate(&path);
        let mut failed = false;
        if diagnostics.is_empty() {
            println!("{}: ok", path.display());
        } else {
            for d in diagnostics {
                failed |= matches!(d.severity, tally_core::config::DiagnosticSeverity::Error);
                println!("{:?}: {}: {}", d.severity, d.path, d.message);
            }
        }
        if failed {
            std::process::exit(1);
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "plugin")
        && args.get(pos + 1).map(String::as_str) == Some("validate")
    {
        let Some(path) = args.get(pos + 2).map(PathBuf::from) else {
            eprintln!("missing plugin path");
            std::process::exit(2);
        };
        match tally_core::plugins::validate_path(&path) {
            Ok(manifest) => {
                println!("{}: ok ({})", path.display(), manifest.id);
            }
            Err(error) => {
                eprintln!("{}: {error:#}", path.display());
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--portal-only" || a == "--portal") {
        let _ = std::env::set_current_dir("/");
        if let Err(e) = portal::run_daemon() {
            eprintln!("tally portal: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--describe") {
        match ipc::describe() {
            Ok(value) => println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            ),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--action" || a == "-a") {
        let Some(action) = args.get(pos + 1).cloned() else {
            eprintln!("missing action id");
            std::process::exit(2);
        };
        let json = args
            .iter()
            .position(|a| a == "--args")
            .and_then(|p| args.get(p + 1))
            .cloned();
        let args_value = json
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(serde_json::Value::Null);
        match ipc::action(&action, &args_value) {
            Ok(value) => println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            ),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--apply-window") {
        let Some(json) = args.get(pos + 1) else {
            eprintln!("missing window definition");
            std::process::exit(2);
        };
        match ipc::apply_window(json) {
            Ok(()) => println!("ok"),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--ipc-json") {
        let Some(json) = args.get(pos + 1) else {
            eprintln!("missing request");
            std::process::exit(2);
        };
        match ipc::raw(json) {
            Ok(value) => println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            ),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let show_files = args
        .iter()
        .any(|a| a == tally_core::defaults::SHOW_FILES_FLAG);
    let new_window = args.iter().any(|a| a == "--new-window" || a == "-n");
    let hosting = args.iter().any(|a| a == portal::HOST_FLAG);
    args.retain(|a| !a.starts_with("--new-window") && a != "-n" && a != "--no-portal");
    let cwd = std::env::current_dir().ok();
    let inputs: Vec<_> = args
        .into_iter()
        .filter(|a| !a.starts_with('-'))
        .map(|arg| Location::from_input(&arg, cwd.as_deref()).uri())
        .collect();
    let initial_input = inputs.first().cloned();
    let initial = initial_input
        .as_deref()
        .map(|s| Location::from_input(s, None));

    let running = ipc::answers();
    if running && hosting {
        return;
    }
    if running && initial.is_none() && !new_window && ipc::focus().is_ok() {
        return;
    }
    if running && (initial.is_some() || new_window) {
        let request = if new_window {
            let mut def = tally_core::agent::WindowDef::single(
                initial
                    .as_ref()
                    .map(Location::uri)
                    .unwrap_or_else(|| "~".into()),
            );
            for uri in inputs.iter().skip(1) {
                def.tabs
                    .extend(tally_core::agent::WindowDef::single(uri).tabs);
            }
            ipc::open_window(&def)
        } else if let Some(input) = initial_input.as_deref() {
            ipc::action(
                "navigate",
                &serde_json::json!({ "path": input,"additional":&inputs[1..] }),
            )
        } else {
            ipc::focus()
        };
        if request.is_ok() {
            return;
        }
    }

    let _ = std::env::set_current_dir("/");
    let services = Services::init_global(loaded_config);
    auth::install();
    let appearance_services = services.clone();
    rune::last_appearance(services.saved_appearance(), move |appearance| {
        appearance_services.save_appearance(appearance);
    });
    rune::set_app_id(APP_ID);
    let spec = windows::spec();
    let primary = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let app = rune::App::new(spec)
        .init({
            let slot = primary.clone();
            move || {
                if hosting {
                    let ui = Ui::new_host();
                    slot.store(ui.id, std::sync::atomic::Ordering::Release);
                    return ui;
                }
                let mut ui = Ui::new(initial.clone(), None);
                ui.waiting_for_files = show_files;
                if initial.is_none() && !new_window && !show_files {
                    let mut windows = ui.services.last_session().into_iter();
                    if let Some(first) = windows.next() {
                        ui.apply_def(first);
                    }
                    for def in windows {
                        ui.services
                            .push_command(AppCommand::OpenWindow { def, reply: None });
                    }
                }
                slot.store(ui.id, std::sync::atomic::Ordering::Release);
                for uri in inputs.iter().skip(1) {
                    ui.add_tab(Location::from_input(uri, None));
                }
                if inputs.len() > 1 {
                    ui.active_tab = 0;
                }
                ui
            }
        })
        .keep_running()
        .on_close(windows::close_window)
        .on_window({
            let slot = primary.clone();
            let services = services.clone();
            move |handle| windows::attach(&services, &slot, handle)
        })
        .on_open_files(open_files)
        .on_open_url(open_url)
        .on_field_menu(menus::open_field_menu);
    let app = if hosting { app.windowless() } else { app };
    #[cfg(target_os = "linux")]
    let _ = &services;
    rune::fast_exit(put_away);
    app.run();
    put_away();
}

fn put_away() {
    ipc::stop();
    Services::global().shutdown_jobs();
    Services::global().cleanup_nearby();
    Services::global().flush_saves();
    Services::global().finish_session();
    tally_core::archive::cleanup_temp();
}

fn open_files(s: &mut Ui, paths: &[PathBuf], tx: &mut Tx) {
    for (index, path) in paths.iter().enumerate() {
        if index == 0 {
            let place = tally_core::location::Location::local(path.clone());
            actions::visit(s, place, |_| ());
        } else {
            s.add_tab(tally_core::location::Location::local(path.clone()));
        }
    }
    let _ = tx;
}

fn open_url(s: &mut Ui, url: &str, _tx: &mut Tx) {
    if let Some(path) = tally_core::location::uri_to_path(url) {
        actions::visit(s, tally_core::location::Location::local(path), |_| ());
    } else {
        s.navigate(tally_core::location::Location::from_input(url, None));
    }
}

fn init_logging(configured: &str) {
    use tracing_subscriber::filter::Targets;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let fallback = format!("tally={configured},rune=warn");
    let filter: Targets = std::env::var("RUST_LOG")
        .ok()
        .and_then(|wanted| wanted.parse().ok())
        .or_else(|| fallback.parse().ok())
        .unwrap_or_default();
    let terminal = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false);
    if std::env::var_os("JOURNAL_STREAM").is_some()
        && let Ok(journal) = tracing_journald::layer()
    {
        let subscriber = tracing_subscriber::registry().with(filter).with(journal);
        let _ = subscriber.try_init();
        return;
    }
    let subscriber = tracing_subscriber::registry().with(filter).with(terminal);
    let _ = subscriber.try_init();
}

fn print_help() {
    println!(
        "Tally {}\n\
         A fast, native Wayland file manager.\n\n\
         USAGE:\n\
           tally [PATH]\n\
           tally --new-window [PATH]\n\
           tally --describe\n\
           tally --action <id> [--args <json>]\n\
           tally --apply-window <json>\n\
           tally --ipc-json <json>\n\
           tally config validate [FILE]\n\
           tally plugin validate <PATH>\n\
           tally --portal-only\n\n\
         FLAGS:\n\
           -n, --new-window   Open PATH in a new window\n\
           --describe         Print the running windows as JSON\n\
           --action <id>      Run a command in the focused window\n\
           --apply-window     Replace a window from a JSON definition\n\
           --ipc-json         Send a raw JSON request over the local socket\n\
           --portal-only      Run the xdg-desktop-portal FileChooser backend\n",
        tally_core::version()
    );
}
