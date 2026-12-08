<p align="center">
  <img src="assets/dev.tally.Tally.svg" width="72" height="72" alt="Tally icon">
</p>

<h1 align="center">Tally</h1>

<p align="center">A fast, native file manager for Wayland and X11, built with
<a href="https://github.com/anomalyco/rune">Rune</a>.</p>

> **Alpha.** Tally is under active development. Expect rough edges, and back up
> anything important before using it for bulk file operations.

Tally is a Linux file manager built around a GPU-rendered interface, a light UI
thread, and native desktop standards. It is inspired by
[Luciole](https://github.com/noctalia-dev/luciole) for its Linux and Wayland
focus and by [File Pilot](https://filepilot.tech/) for several interaction ideas.

## Why Tally

1. A beautiful, GPU-rendered interface powered by Rune.
2. A light hot path: file operations run off the UI thread so the interface
   reacts without delays, with parallelism inside the process.
3. Native interfaces and protocol support through XDG and freedesktop
   specifications, caches, and standards, including the ability to act as the
   default file manager, file picker, and chooser.
4. A snappy feel that stays out of the way and does not overstep the boundaries
   of being a file manager.

## Features

1. **Browsing:** grid, list, and optional Miller columns, with tabs, separate
   windows, split view, adjustable zoom, sortable detail columns, and type or
   modified-date grouping.
2. **Navigation and search:** clickable breadcrumbs, path completion, recursive
   filename search, and instant filtering of the current folder.
3. **Thumbnails and previews:** images, video, text, and PDF pages, plus file and
   media metadata. Glance previews open from Space on supported files with a
   floating, interactive preview.
4. **File operations:** copy, move, links, batch rename, folder merging,
   conflict choices, Trash and restoration, with Undo and Redo for most actions.
5. **Archives:** browse, create, and extract, with password prompts for encrypted
   formats.
6. **Places:** an adaptive sidebar with shared bookmarks, mounted drives, LUKS
   unlock prompts, and optional folder trees.
7. **File picker:** a portal backend that provides Tally's Open and Save dialogs
   to other applications.
8. **Desktop integration:** SFTP, SMB, and WebDAV locations, Open With, terminal
   actions, and custom scripts.
9. **Configuration:** built-in settings, live-reloaded TOML, icon themes, and
   configurable colors.
10. **Command palette:** common or powerful commands, file paths, settings, and
    operations from one place.
11. **Agent support and IPC:** a window definition format and lean IPC for
    agent-driven workflows.

See [FEATURES.md](FEATURES.md) for the full list.

## Look and feel

Tally uses the OpenCode Rune theme and kit: Rune buttons, panes, fonts, and
surfaces are used throughout instead of custom one-off controls.

## Requirements

- Linux (Wayland or X11).
- Rust `1.99.1` or newer. The repository pins the toolchain in
  `rust-toolchain.toml`.
- `git`, `pkg-config`, `cmake`, a C toolchain, and Fontconfig development
  headers.
- A working Vulkan, OpenGL, or software renderer for Rune.

Distro packages for the build dependencies:

### Arch Linux

```sh
sudo pacman -S --needed base-devel git pkg-config cmake fontconfig
```

### Debian / Ubuntu

```sh
sudo apt update
sudo apt install build-essential git pkg-config cmake libfontconfig1-dev
```

### Fedora

```sh
sudo dnf install gcc gcc-c++ make git pkgconf-pkg-config cmake fontconfig-devel
```

### openSUSE

```sh
sudo zypper install gcc gcc-c++ make git pkg-config cmake fontconfig-devel
```

If your distro splits Wayland or X11 development headers, install those as
well. Tally loads most windowing libraries at runtime, so they are normally
provided by the desktop session.

## Build from source

```sh
git clone https://github.com/iSparsh/tally.git
cd tally
cargo build --release --locked
./target/release/tally
```

The first build fetches the pinned Rune revision from Git and can take several
minutes.

## Install and launcher integration

### System-wide

```sh
sudo make install
```

This installs `tally` to `/usr/local/bin` and its desktop entry, icon,
AppStream metadata, D-Bus services, systemd user unit, and xdg-desktop-portal
backend under `/usr/local/share` and `/usr/local/lib`.

`/usr/local/bin` is normally on `PATH`, so log out and back in and Tally appears
in the application launcher. If the launcher keeps an old cache, refresh it:

```sh
sudo update-desktop-database /usr/local/share/applications
sudo gtk-update-icon-cache -f /usr/local/share/icons/hicolor
```

`systemctl --user daemon-reload` is only needed for the portal service.

### User-local

```sh
make install PREFIX="$HOME/.local"
update-desktop-database "$HOME/.local/share/applications"
gtk-update-icon-cache -f "$HOME/.local/share/icons/hicolor"
systemctl --user daemon-reload
```

The desktop entry uses `TryExec=tally`, so `$HOME/.local/bin` must be on the
graphical session's `PATH`. Add it to your shell profile and log out and back
in:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

Uninstall with `sudo make uninstall` or the same `PREFIX` you installed with.

### Default file manager

```sh
xdg-mime default dev.tally.Tally.desktop inode/directory
```

## Releases

Alpha releases are source archives. Download the source tarball for a tag from
[GitHub Releases](https://github.com/iSparsh/tally/releases), or clone the tag:

```sh
git clone --branch v0.1.0-alpha.2 https://github.com/iSparsh/tally.git
cd tally
cargo build --release --locked
```

The Cargo build fetches the pinned Rune revision, so the first build needs
network access.

## Run

```sh
tally [PATH]
tally --new-window [PATH]
tally --help
```

Configuration lives in `~/.config/tally/config.toml`; state, cache, and data
live under the usual XDG directories. See `tally config validate` for config
diagnostics.

## Development

```sh
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace
```

UI changes are validated with Rune's headless harness. Run the app with a
throwaway `TALLY_CONFIG_DIR` and `TALLY_STATE_DIR` when testing.

## License

Tally is released under the [MIT License](LICENSE).
