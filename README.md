<p align="center">
  <img src="assets/dev.tally.Tally.svg" width="72" height="72" alt="Tally icon">
</p>

<h1 align="center">Tally</h1>

<p align="center">A fast, native file manager for Wayland.</p>

![Tally showing a folder of photos in light and dark mode](assets/screenshot.png)

Tally is a GPU-rendered file manager for Linux, built in [Rune](https://github.com/anomalyco/rune).

> [!WARNING]
> Tally is in alpha. Expect bugs, and back up important files before large operations.

## Contents

- [Features](#features)
- [Install](#install)
  - [Arch Linux](#arch-linux)
  - [Debian and Ubuntu](#debian-and-ubuntu)
  - [Fedora](#fedora)
  - [openSUSE](#opensuse)
  - [Nix](#nix)
- [Usage](#usage)
- [Build from source](#build-from-source)
- [Contributing](#contributing)
- [Credits](#credits)

## Features

- **Command palette:** find files, folders, commands and settings from one place with `Ctrl+P`.
- **Split view:** drag tabs to split, reorder or detach them, and drop files between panes.
- **Quick Look:** press `Space` to preview images, video, audio, PDFs and text.
- **Persistent search:** fuzzy search over an index stored on disk.
- **Resumable operations:** interrupted copies and moves continue after a crash or restart.
- **Safe undo:** undo and redo skip files that have changed since the operation.
- **Nearby sharing:** send and receive files with LocalSend and Taildrop.
- **Vim keys:** optional Vim-style navigation and commands.
- **Plugins and scripts:** add actions to menus and the command palette, or control Tally with `tally --action`.

See [FEATURES.md](FEATURES.md) for the full list.

## Install

Tally requires a Wayland session. For every distro except Nix, download the package from [Releases](https://github.com/iSparsh/tally/releases) and run the command from the same folder. Packages do not update automatically yet.

### Arch Linux

```sh
sudo pacman -U ./tally-fm-bin-*.pkg.tar.zst
```

### Debian and Ubuntu

Requires Debian 13 or Ubuntu 24.04 or newer.

```sh
sudo apt install ./tally-fm_*.deb
```

### Fedora

```sh
sudo dnf install ./tally-fm-*.rpm
```

### openSUSE

Requires Tumbleweed.

```sh
sudo zypper install --allow-unsigned-rpm ./tally-fm-*.rpm
```

### Nix

```sh
nix run github:iSparsh/tally
```

## Usage

```sh
tally [PATH]
tally --new-window [PATH]
tally --help
```

To make Tally the default file manager, go to **Settings > General** and select **Make Default**. Select **Switch Back** before uninstalling.

Settings are stored in `~/.config/tally/config.toml` and reload when the file changes. Run `tally config validate` to check for errors.

## Build from source

### Dependencies

Install [Rust](https://rustup.rs) and the packages for your distro.

#### Arch Linux

```sh
sudo pacman -S --needed base-devel git pkg-config cmake fontconfig glib2 xz
```

#### Debian and Ubuntu

```sh
sudo apt install build-essential git pkg-config cmake libfontconfig1-dev libglib2.0-dev liblzma-dev
```

#### Fedora

```sh
sudo dnf install gcc gcc-c++ make git pkgconf-pkg-config cmake fontconfig-devel glib2-devel xz-devel
```

#### openSUSE

```sh
sudo zypper install gcc gcc-c++ make git pkg-config cmake fontconfig-devel glib2-devel xz-devel
```

### Build and install

```sh
git clone https://github.com/iSparsh/tally.git
cd tally
cargo build --release --locked
sudo make install
```

Run `sudo make uninstall` to remove it.

## Contributing

Report bugs and request features in [Issues](https://github.com/iSparsh/tally/issues). Before opening a pull request, run:

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
```

## Credits

Thanks to projects like [Flea](https://github.com/thisisgm/flea), [Luciole](https://github.com/noctalia-dev/luciole), [File Pilot](https://filepilot.tech/), [Dolphin](https://apps.kde.org/dolphin/) and [Nautilus](https://apps.gnome.org/Nautilus/).
