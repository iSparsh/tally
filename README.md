<p align="center">
  <img src="assets/dev.tally.Tally.svg" width="72" height="72" alt="Tally icon">
</p>

<h1 align="center">Tally</h1>

<p align="center">A fast, native file manager for Wayland, built with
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
   reacts without delays.
3. Native XDG and freedesktop support, including acting as the default file
   manager and as the system file picker.
4. A snappy feel that stays out of the way.

Grid, list and Miller views, tabs and split view, drag and drop, Space to
glance, archives, drives and LUKS, remote locations, a command palette that
searches files, folders and settings, and Undo for most operations. See
[FEATURES.md](FEATURES.md) for the full list.

## Requirements

- Linux with a Wayland session and a Vulkan, OpenGL or software renderer.
- Rust `1.101.0` or newer (pinned in `rust-toolchain.toml`).
- `git`, `pkg-config`, `cmake`, a C toolchain, and the GLib, Fontconfig and
  liblzma headers:

```sh
sudo pacman -S --needed base-devel git pkg-config cmake fontconfig glib2 xz                      # Arch
sudo apt install build-essential git pkg-config cmake libfontconfig1-dev libglib2.0-dev liblzma-dev  # Debian / Ubuntu
sudo dnf install gcc gcc-c++ make git pkgconf-pkg-config cmake fontconfig-devel glib2-devel xz-devel  # Fedora
sudo zypper install gcc gcc-c++ make git pkg-config cmake fontconfig-devel glib2-devel xz-devel       # openSUSE
```

## Build and install

Clone the latest alpha (or drop `--branch` for `main`) and build:

```sh
git clone --branch v0.1.0-alpha.3 https://github.com/iSparsh/tally.git
cd tally
cargo build --release --locked
./target/release/tally
```

The first build fetches the pinned Rune revision and takes a few minutes.

Install system-wide, then log out and back in to see Tally in your launcher:

```sh
sudo make install
```

For a user-local install, use `make install PREFIX="$HOME/.local"` and make sure
`$HOME/.local/bin` is on your session's `PATH`. Uninstall with `make uninstall`
and the same `PREFIX`.

Installing leaves your current file manager and file picker as they are. To use
Tally instead, choose **Make Default** in Settings > General. Choose
**Switch Back** there before you uninstall.

## Run

```sh
tally [PATH]
tally --new-window [PATH]
tally --help
```

Settings live in `~/.config/tally/config.toml` and reload live. Check them with
`tally config validate`.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
```

## License

Tally is released under the [MIT License](LICENSE).
