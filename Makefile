VERSION         := 0.4.0
NAME            := wayland-virtual-monitors
PREFIX          ?= /usr/local
MANDIR          ?= $(PREFIX)/share/man
SYSCONFDIR      ?= /etc
SYSTEMD_UNITDIR ?= /etc/systemd/system
UDEV_RULESDIR   ?= /etc/udev/rules.d
DESTDIR         ?=

CARGO           ?= cargo
INSTALL         ?= install

HERMES_DIR       = third_party/Hermes-KMS
DIST_DIR         = dist
RPM_TOPDIR       = $(CURDIR)/$(DIST_DIR)/rpmbuild
TARBALL          = $(DIST_DIR)/$(NAME)-$(VERSION).tar.gz
VENDOR_TARBALL   = $(DIST_DIR)/$(NAME)-$(VERSION)-vendor.tar.gz

.PHONY: all build test check install install-services install-dkms uninstall-dkms uninstall-services uninstall dist dist-vendor rpm clean

all: build

build:
	$(CARGO) build --release
	@if [ -f "$(HERMES_DIR)/Makefile" ]; then \
		echo "Building Hermes-KMS kernel module..."; \
		$(MAKE) -C "$(HERMES_DIR)"; \
	fi

test:
	$(CARGO) test --workspace

check: test

# Safe install: binaries, desktop entry, and default config ONLY (no systemd/udev changes).
install:
	@for bin in vmon-presenter vmonctl vmon-gui; do \
		if [ ! -x "target/release/$$bin" ]; then \
			echo "Missing target/release/$$bin — run 'make build' first." >&2; \
			exit 1; \
		fi; \
	done
	$(INSTALL) -Dm755 target/release/vmon-presenter "$(DESTDIR)$(PREFIX)/bin/vmon-presenter"
	$(INSTALL) -Dm755 target/release/vmonctl "$(DESTDIR)$(PREFIX)/bin/vmonctl"
	$(INSTALL) -Dm755 target/release/vmon-gui "$(DESTDIR)$(PREFIX)/bin/vmon-gui"
	$(INSTALL) -Dm644 packaging/vmon-gui.desktop "$(DESTDIR)$(PREFIX)/share/applications/io.github.wayland_virtual_monitors.VmonGui.desktop"
	sed -i 's|/usr/local/bin/vmon-gui|$(PREFIX)/bin/vmon-gui|g' "$(DESTDIR)$(PREFIX)/share/applications/io.github.wayland_virtual_monitors.VmonGui.desktop"
	$(INSTALL) -Dm644 packaging/io.github.wayland_virtual_monitors.VmonGui.svg "$(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/io.github.wayland_virtual_monitors.VmonGui.svg"
	rm -f "$(DESTDIR)$(PREFIX)/share/applications/vmon-gui.desktop"
	@if [ -z "$(DESTDIR)" ]; then \
		gtk-update-icon-cache -f -t "$(PREFIX)/share/icons/hicolor" 2>/dev/null || true; \
		update-desktop-database "$(PREFIX)/share/applications" 2>/dev/null || true; \
	fi
	$(INSTALL) -Dm644 packaging/99-vmon-seat.rules "$(DESTDIR)$(PREFIX)/share/$(NAME)/99-vmon-seat.rules"
	$(INSTALL) -Dm644 docs/man/vmonctl.1 "$(DESTDIR)$(MANDIR)/man1/vmonctl.1"
	$(INSTALL) -Dm644 docs/man/vmon-gui.1 "$(DESTDIR)$(MANDIR)/man1/vmon-gui.1"
	$(INSTALL) -Dm644 docs/man/vmon.conf.5 "$(DESTDIR)$(MANDIR)/man5/vmon.conf.5"
	$(INSTALL) -Dm644 docs/man/vmon-presenter.8 "$(DESTDIR)$(MANDIR)/man8/vmon-presenter.8"
	@if [ ! -f "$(DESTDIR)$(SYSCONFDIR)/vmon/config.toml" ]; then \
		$(INSTALL) -Dm644 config/default.toml "$(DESTDIR)$(SYSCONFDIR)/vmon/config.toml"; \
	else \
		echo "Preserving existing $(DESTDIR)$(SYSCONFDIR)/vmon/config.toml"; \
	fi
	@if [ -z "$(DESTDIR)" ]; then \
		echo ""; \
		echo "Installed vmon binaries and desktop launcher to $(PREFIX) (no boot/udev changes made)."; \
		echo "Next steps:"; \
		echo "  1. Test safely first: open 'Virtual Monitors' (vmon-gui) -> Daemon & System -> Start Test Mode"; \
		echo "     (or run 'vmonctl system test-start')."; \
		echo "  2. Once satisfied, install permanent boot services & udev rules:"; \
		echo "     sudo make install-services && sudo make install-dkms"; \
	fi

# Opt-in permanent integration: systemd units, emergency fallback, and udev seat isolation rule.
install-services:
	$(INSTALL) -Dm755 packaging/vmon-fallback.sh "$(DESTDIR)$(PREFIX)/libexec/vmon-fallback.sh"
	$(INSTALL) -Dm644 packaging/vmon-presenter.service "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-presenter.service"
	sed -i 's|/usr/local/bin/vmon-presenter|$(PREFIX)/bin/vmon-presenter|g' "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-presenter.service"
	$(INSTALL) -Dm644 packaging/vmon-fallback.service "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-fallback.service"
	sed -i 's|/usr/local/libexec/vmon-fallback.sh|$(PREFIX)/libexec/vmon-fallback.sh|g' "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-fallback.service"
	$(INSTALL) -Dm644 packaging/99-vmon-seat.rules "$(DESTDIR)$(UDEV_RULESDIR)/99-vmon-seat.rules"
	@if [ -z "$(DESTDIR)" ]; then \
		DETECTED_CARDS=""; \
		for d in /sys/class/drm/card[0-9]*; do \
			case "$$(basename "$$d")" in *-*) continue;; esac; \
			if readlink -f "$$d/device/driver" 2>/dev/null | grep -q hermes; then continue; fi; \
			for st in "$$d"/card*-*/status; do \
				case "$$st" in *-Writeback-*) continue;; esac; \
				if [ -f "$$st" ] && [ "$$(cat "$$st")" = "connected" ]; then \
					DETECTED_CARDS="$$DETECTED_CARDS $$(basename "$$d")"; break; \
				fi; \
			done; \
		done; \
		DETECTED_CARDS="$${DETECTED_CARDS# }"; \
		if [ -n "$$DETECTED_CARDS" ]; then \
			echo "Configuring udev seat rule for detected physical card(s): $$DETECTED_CARDS"; \
			tmp_rule="$$(mktemp)"; \
			grep -E '^(#|$$)' packaging/99-vmon-seat.rules > "$$tmp_rule"; \
			for c in $$DETECTED_CARDS; do \
				printf 'SUBSYSTEM=="drm", KERNEL=="%s", ENV{DEVTYPE}=="drm_minor", TAG-="seat", TAG-="master-of-seat", ENV{ID_SEAT}="vmon-physical"\n' "$$c" >> "$$tmp_rule"; \
			done; \
			$(INSTALL) -Dm644 "$$tmp_rule" "$(UDEV_RULESDIR)/99-vmon-seat.rules"; \
			rm -f "$$tmp_rule"; \
		else \
			echo "WARNING: could not auto-detect physical card; check $(UDEV_RULESDIR)/99-vmon-seat.rules" >&2; \
		fi; \
		systemctl daemon-reload || true; \
		udevadm control --reload-rules || true; \
		echo ""; \
		echo "Installed systemd units and udev seat rule."; \
		echo "Enable on boot with: sudo systemctl enable vmon-presenter.service"; \
	fi

install-dkms:
	@if [ ! -f "$(HERMES_DIR)/dkms.conf" ]; then \
		echo "Hermes-KMS not found at $(HERMES_DIR). Clone https://github.com/Open-Pantheon/Hermes-KMS first." >&2; \
		exit 1; \
	fi
	@if ! out=$$(dkms add "./$(HERMES_DIR)" 2>&1); then \
		echo "$$out" | grep -qi "already" || { echo "$$out" >&2; exit 1; }; \
	fi
	dkms autoinstall

uninstall-dkms:
	@if command -v dkms >/dev/null 2>&1; then \
		dkms status hermes-kms 2>/dev/null | awk -F'[,:/ ]+' '{print $$1"/"$$2}' | sort -u | while read -r modver; do \
			[ -n "$$modver" ] && dkms remove "$$modver" --all || true; \
		done; \
	fi

uninstall-services:
	@if [ -z "$(DESTDIR)" ]; then \
		systemctl disable vmon-presenter.service 2>/dev/null || true; \
		rm -f /run/udev/rules.d/99-vmon-seat.rules; \
	fi
	rm -f "$(DESTDIR)$(PREFIX)/libexec/vmon-fallback.sh"
	rm -f "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-presenter.service"
	rm -f "$(DESTDIR)$(SYSTEMD_UNITDIR)/vmon-fallback.service"
	rm -f "$(DESTDIR)$(UDEV_RULESDIR)/99-vmon-seat.rules"
	rm -f "$(DESTDIR)$(UDEV_RULESDIR)/99-vmon-seat.rules.disabled"
	@if [ -z "$(DESTDIR)" ]; then \
		systemctl daemon-reload || true; \
		udevadm control --reload-rules || true; \
		udevadm trigger --subsystem-match=drm || true; \
		echo "Removed permanent services and udev rules (reboot if vmon-presenter is currently driving this session)."; \
	fi

uninstall: uninstall-services
	rm -f "$(DESTDIR)$(PREFIX)/bin/vmon-presenter"
	rm -f "$(DESTDIR)$(PREFIX)/bin/vmonctl"
	rm -f "$(DESTDIR)$(PREFIX)/bin/vmon-gui"
	rm -f "$(DESTDIR)$(PREFIX)/share/applications/io.github.wayland_virtual_monitors.VmonGui.desktop"
	rm -f "$(DESTDIR)$(PREFIX)/share/applications/vmon-gui.desktop"
	rm -f "$(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/io.github.wayland_virtual_monitors.VmonGui.svg"
	rm -f "$(DESTDIR)$(PREFIX)/share/$(NAME)/99-vmon-seat.rules"
	rmdir --ignore-fail-on-non-empty "$(DESTDIR)$(PREFIX)/share/$(NAME)" 2>/dev/null || true
	rm -f "$(DESTDIR)$(MANDIR)/man1/vmonctl.1"
	rm -f "$(DESTDIR)$(MANDIR)/man1/vmon-gui.1"
	rm -f "$(DESTDIR)$(MANDIR)/man5/vmon.conf.5"
	rm -f "$(DESTDIR)$(MANDIR)/man8/vmon-presenter.8"
	@if [ -z "$(DESTDIR)" ]; then \
		$(MAKE) uninstall-dkms; \
		echo "Uninstalled Wayland Virtual Monitors (preserved $(SYSCONFDIR)/vmon/config.toml and user XDG configs)."; \
	fi

dist:
	mkdir -p "$(DIST_DIR)"
	tar --transform "s,^\.,$(NAME)-$(VERSION)," \
		--exclude='./.git' \
		--exclude='./target' \
		--exclude='./third_party' \
		--exclude='./dist' \
		--exclude='./.copr' \
		-czf "$(TARBALL)" .
	@echo "Created release tarball: $(TARBALL)"

dist-vendor:
	mkdir -p "$(DIST_DIR)"
	@set -eu; \
	stage="$$(mktemp -d)"; \
	trap 'rm -rf "$$stage"' EXIT; \
	mkdir -p "$$stage/.cargo"; \
	$(CARGO) vendor --locked "$$stage/vendor" > "$$stage/.cargo/config.toml"; \
	sed -i "s|$$stage/vendor|vendor|g" "$$stage/.cargo/config.toml"; \
	tar -C "$$stage" -czf "$(VENDOR_TARBALL)" vendor .cargo
	@echo "Created vendored crate tarball: $(VENDOR_TARBALL)"

rpm: dist dist-vendor
	mkdir -p "$(RPM_TOPDIR)/SOURCES" "$(RPM_TOPDIR)/SPECS" "$(RPM_TOPDIR)/BUILD" "$(RPM_TOPDIR)/RPMS" "$(RPM_TOPDIR)/SRPMS"
	cp "$(TARBALL)" "$(VENDOR_TARBALL)" "$(RPM_TOPDIR)/SOURCES/"
	cp packaging/rpm/$(NAME).spec "$(RPM_TOPDIR)/SPECS/"
	rpmbuild --define "_topdir $(RPM_TOPDIR)" -ba "$(RPM_TOPDIR)/SPECS/$(NAME).spec"
	@echo ""
	@echo "Built RPM packages:"
	@find "$(RPM_TOPDIR)/RPMS" "$(RPM_TOPDIR)/SRPMS" -name '*.rpm' | sort

clean:
	$(CARGO) clean
	rm -rf "$(DIST_DIR)"
	@if [ -f "$(HERMES_DIR)/Makefile" ]; then \
		$(MAKE) -C "$(HERMES_DIR)" clean || true; \
	fi
