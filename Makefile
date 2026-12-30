PREFIX ?= /usr/local
DESTDIR ?=
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
BIN ?= $(or $(CARGO_TARGET_DIR),target)/release/tally
PREFIX_ROOT := $(patsubst %/,%,$(PREFIX))
SYSTEMD_USER_DIR ?= $(if $(filter /usr /usr/local,$(PREFIX_ROOT)),$(PREFIX_ROOT)/lib/systemd/user,$(DATADIR)/systemd/user)
APPID := dev.tally.Tally
TALLY := $(BINDIR)/tally
FILE_SERVICE := $(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.FileManager1.service
empty :=
space := $(empty) $(empty)
TALLY_EXEC := "$(subst ",\",$(subst \,\\,$(TALLY)))"
TALLY_NEEDS_QUOTES := $(shell case '$(subst ','\'',$(TALLY))' in (*[!A-Za-z0-9/._+-]*) echo yes;; esac)
TALLY_DESKTOP_EXEC := $(if $(TALLY_NEEDS_QUOTES),"$(subst ",\",$(subst \,\\\\,$(TALLY)))",$(TALLY))
TALLY_TRYEXEC := $(subst $(space),\s,$(subst \,\\,$(TALLY)))
EXEC_SED := $(subst |,\|,$(subst &,\&,$(subst \,\\,$(TALLY_EXEC))))
DESKTOP_EXEC_SED := $(subst |,\|,$(subst &,\&,$(subst \,\\,$(TALLY_DESKTOP_EXEC))))
TRYEXEC_SED := $(subst |,\|,$(subst &,\&,$(subst \,\\,$(TALLY_TRYEXEC))))
EXEC_SED_Q := $(subst ','\'',$(EXEC_SED))
DESKTOP_EXEC_SED_Q := $(subst ','\'',$(DESKTOP_EXEC_SED))
TRYEXEC_SED_Q := $(subst ','\'',$(TRYEXEC_SED))

.PHONY: all build dev check test fmt fmt-changed install stage uninstall clean

all: build

build:
	cargo build --release --locked -p tally

.PHONY: fast
fast:
	cargo build --profile fast --locked -p tally

dev:
	cargo build --locked -p tally

.PHONY: seed
seed:
	tools/seed-target

check:
	cargo fmt --all --check
	cargo clippy --workspace --locked --all-targets -- -D warnings
	$(MAKE) test

test:
	cargo test --workspace --locked --no-fail-fast

fmt:
	cargo fmt --all

fmt-changed: SHELL := /bin/bash
fmt-changed: .SHELLFLAGS := -eo pipefail -c
fmt-changed:
	{ git diff --name-only -z --diff-filter=ACMRT HEAD -- '*.rs' && git ls-files -z --others --exclude-standard -- '*.rs'; } | \
		xargs -0 -r rustfmt --edition 2024 --check --config skip_children=true --

install: build
	$(MAKE) stage

stage:
	install -Dm755 "$(BIN)" "$(DESTDIR)$(BINDIR)/tally"
	install -Dm644 assets/$(APPID).svg "$(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(APPID).svg"
	install -Dm644 assets/$(APPID).metainfo.xml "$(DESTDIR)$(DATADIR)/metainfo/$(APPID).metainfo.xml"
	install -Dm644 assets/tally.portal "$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tally.portal"
	sed -e 's|@TALLY_DESKTOP_EXEC@|$(DESKTOP_EXEC_SED_Q)|g' -e 's|@TALLY_TRYEXEC@|$(TRYEXEC_SED_Q)|g' assets/$(APPID).desktop.in | install -Dm644 /dev/stdin "$(DESTDIR)$(DATADIR)/applications/$(APPID).desktop"
	sed -e 's|@TALLY_EXEC@|$(EXEC_SED_Q)|g' assets/org.freedesktop.impl.portal.desktop.tally.service.in | install -Dm644 /dev/stdin "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
	sed -e 's|@TALLY_EXEC@|$(EXEC_SED_Q)|g' assets/tally-portal.service.in | install -Dm644 /dev/stdin "$(DESTDIR)$(SYSTEMD_USER_DIR)/tally-portal.service"
	install -Dm644 LICENSE "$(DESTDIR)$(DATADIR)/doc/tally/LICENSE"
	install -Dm644 README.md "$(DESTDIR)$(DATADIR)/doc/tally/README.md"
	$(if $(DESTDIR),,-update-desktop-database -q "$(DATADIR)/applications")

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/tally"
	rm -f "$(DESTDIR)$(DATADIR)/applications/$(APPID).desktop"
	rm -f "$(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(APPID).svg"
	rm -f "$(DESTDIR)$(DATADIR)/metainfo/$(APPID).metainfo.xml"
	rm -f "$(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/tally.portal"
	rm -f "$(DESTDIR)$(DATADIR)/dbus-1/services/org.freedesktop.impl.portal.desktop.tally.service"
	if grep -qsF "$(TALLY)" "$(FILE_SERVICE)"; then rm -f "$(FILE_SERVICE)"; fi
	rm -f "$(DESTDIR)$(SYSTEMD_USER_DIR)/tally-portal.service"
	rm -f "$(DESTDIR)$(DATADIR)/doc/tally/LICENSE"
	rm -f "$(DESTDIR)$(DATADIR)/doc/tally/README.md"
	$(if $(DESTDIR),,-update-desktop-database -q "$(DATADIR)/applications")

clean:
	cargo clean
