<p align="center">
  <img src="assets/dev.tally.Tally.svg" width="72" height="72" alt="Tally icon">
</p>

<h1 align="center">Tally</h1>

<p align="center">A fast, native file manager for Wayland and X11.</p>

> **Alpha.** Tally is under active development. Expect rough edges, and back up
> anything important before using it for bulk file operations.

Tally is a Linux file manager built in Rust with
[Rune](https://github.com/anomalyco/rune). It browses local folders, archives,
and removable drives, previews images and documents, and ships a command palette
with indexed file search.

## Features

- Native Wayland and X11 window with a compact, keyboard-first layout.
- Tabs, split panes, Miller columns, list and grid views.
- Command palette with grouped commands, settings, paths, recent locations, and
  FFF-powered file search that honors `.gitignore` and `.ignore`.
- Async file search in the current folder.
- Archive browsing and extraction for ZIP, 7z, TAR, GZip, BZip2, XZ, and Zstd.
- Image and document previews, thumbnails, and folder sizes.
- Removable drive detection, LUKS unlock, mount, unmount, and eject.
- xdg-desktop-portal FileChooser backend and `org.freedesktop.FileManager1`.
- Configurable keybinds, toolbar, views, columns, and appearance.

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

The first build fetches Rune from Git and can take several minutes.

To install the binary and desktop integration into `/usr/local`:

```sh
sudo make install
```

For a user-local install:

```sh
make install PREFIX="$HOME/.local"
```

`make install` installs the binary, desktop entry, icon, AppStream metadata,
D-Bus services, systemd user unit, and the xdg-desktop-portal backend.

Uninstall with `sudo make uninstall` (or the same `PREFIX` you installed with).

## Prebuilt release

Download the latest tarball from
[GitHub Releases](https://github.com/iSparsh/tally/releases), then:

```sh
tar xf tally-*-x86_64-unknown-linux-gnu.tar.gz
cd tally-*
./install.sh
```

Set `PREFIX` to choose an install prefix:

```sh
PREFIX="$HOME/.local" ./install.sh
```

The release tarball contains a prebuilt `tally` binary for x86_64 Linux, built
against glibc 2.35 (Ubuntu 22.04). Build from source if your distribution is
older or uses a different CPU architecture.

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
