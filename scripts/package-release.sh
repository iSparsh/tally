#!/usr/bin/env bash
set -euo pipefail

root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$root"

version="$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)"
arch="$(uname -m)"
target="${TARGET:-${arch}-unknown-linux-gnu}"
name="tally-${version}-${target}"
dist="dist/${name}"
appid="dev.tally.Tally"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  cargo build --release --locked
fi

rm -rf "$dist"
install -Dm755 target/release/tally "$dist/tally"
install -Dm644 LICENSE "$dist/LICENSE"
install -Dm644 README.md "$dist/README.md"
install -Dm644 "assets/${appid}.desktop" "$dist/share/applications/${appid}.desktop"
install -Dm644 "assets/${appid}.svg" "$dist/share/icons/hicolor/scalable/apps/${appid}.svg"
install -Dm644 "assets/${appid}.metainfo.xml" "$dist/share/metainfo/${appid}.metainfo.xml"
install -Dm644 assets/tally.portal "$dist/share/xdg-desktop-portal/portals/tally.portal"
install -Dm644 assets/org.freedesktop.impl.portal.desktop.tally.service "$dist/share/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
install -Dm644 assets/org.freedesktop.FileManager1.service "$dist/share/dbus-1/services/org.freedesktop.FileManager1.service"
install -Dm644 assets/tally-portal.service "$dist/lib/systemd/user/tally-portal.service"

cat > "$dist/install.sh" <<'INSTALL'
#!/bin/sh
set -eu

prefix="${PREFIX:-/usr/local}"
destdir="${DESTDIR:-}"
root="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"

install -Dm755 "$root/tally" "$destdir$prefix/bin/tally"
install -Dm644 "$root/share/applications/dev.tally.Tally.desktop" "$destdir$prefix/share/applications/dev.tally.Tally.desktop"
install -Dm644 "$root/share/icons/hicolor/scalable/apps/dev.tally.Tally.svg" "$destdir$prefix/share/icons/hicolor/scalable/apps/dev.tally.Tally.svg"
install -Dm644 "$root/share/metainfo/dev.tally.Tally.metainfo.xml" "$destdir$prefix/share/metainfo/dev.tally.Tally.metainfo.xml"
install -Dm644 "$root/share/xdg-desktop-portal/portals/tally.portal" "$destdir$prefix/share/xdg-desktop-portal/portals/tally.portal"
install -Dm644 "$root/share/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service" "$destdir$prefix/share/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
install -Dm644 "$root/share/dbus-1/services/org.freedesktop.FileManager1.service" "$destdir$prefix/share/dbus-1/services/org.freedesktop.FileManager1.service"
install -Dm644 "$root/lib/systemd/user/tally-portal.service" "$destdir$prefix/lib/systemd/user/tally-portal.service"
install -Dm644 "$root/LICENSE" "$destdir$prefix/share/doc/tally/LICENSE"
install -Dm644 "$root/README.md" "$destdir$prefix/share/doc/tally/README.md"
INSTALL
chmod +x "$dist/install.sh"

tar -C dist -czf "dist/${name}.tar.gz" "$name"
(
  cd dist
  sha256sum "${name}.tar.gz" > "${name}.tar.gz.sha256"
)

printf '%s\n' "dist/${name}.tar.gz"
printf '%s\n' "dist/${name}.tar.gz.sha256"
