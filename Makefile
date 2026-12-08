PREFIX ?= /usr/local
DESTDIR ?=
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
SYSTEMD_USER_DIR ?= $(PREFIX)/lib/systemd/user
APPID := dev.tally.Tally

.PHONY: all build check test fmt install uninstall package clean

all: build

build:
	cargo build --release --locked

check:
	cargo fmt --all -- --check
	cargo check --workspace
	cargo test --workspace

test:
	cargo test --workspace

fmt:
	cargo fmt --all

install: build
	install -Dm755 target/release/tally "$(DESTDIR)$(BINDIR)/tally"
	install -Dm644 assets/$(APPID).desktop "$(DESTDIR)$(DATADIR)/applications/$(APPID).desktop"
	install -Dm644 assets/$(APPID).svg "$(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(APPID).svg"
	install -Dm644 assets/$(APPID).metainfo.xml "$(DESTDIR)$(DATADIR)/metainfo/$(APPID).metainfo.xml"
	install -Dm644 assets/tally.portal "$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tally.portal"
	install -Dm644 assets/org.freedesktop.impl.portal.desktop.tally.service "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
	install -Dm644 assets/org.freedesktop.FileManager1.service "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.FileManager1.service"
	install -Dm644 assets/tally-portal.service "$(DESTDIR)$(SYSTEMD_USER_DIR)/tally-portal.service"
	install -Dm644 LICENSE "$(DESTDIR)$(DATADIR)/doc/tally/LICENSE"
	install -Dm644 README.md "$(DESTDIR)$(DATADIR)/doc/tally/README.md"

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/tally"
	rm -f "$(DESTDIR)$(DATADIR)/applications/$(APPID).desktop"
	rm -f "$(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(APPID).svg"
	rm -f "$(DESTDIR)$(DATADIR)/metainfo/$(APPID).metainfo.xml"
	rm -f "$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tally.portal"
	rm -f "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
	rm -f "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.FileManager1.service"
	rm -f "$(DESTDIR)$(SYSTEMD_USER_DIR)/tally-portal.service"
	rm -f "$(DESTDIR)$(DATADIR)/doc/tally/LICENSE"
	rm -f "$(DESTDIR)$(DATADIR)/doc/tally/README.md"

package:
	./scripts/package-release.sh

clean:
	cargo clean
	rm -rf dist
