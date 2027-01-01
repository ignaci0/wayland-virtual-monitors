# Fedora COPR make_srpm builder.
#
# Supports two COPR packages in the same repository:
#   1. wayland-virtual-monitors (default, or spec=*wayland-virtual-monitors.spec)
#      Builds the source tarball + offline Cargo vendor tarball from this repo.
#   2. hermes-kms-dkms (spec=*hermes-kms*.spec)
#      Fetches the exact upstream Hermes-KMS release tarball and spec unmodified.
#
# Enable "Enable internet access" in the COPR package settings so SRPM
# generation can run `cargo vendor` / download the upstream Hermes-KMS tarball.
# Binary RPM builds themselves run completely offline.

NAME           := wayland-virtual-monitors
SPEC_DEFAULT   := packaging/rpm/$(NAME).spec
HERMES_VERSION := 0.5.0
HERMES_URL     := https://github.com/Open-Pantheon/Hermes-KMS/releases/download/v$(HERMES_VERSION)/hermes-kms-$(HERMES_VERSION)-source.tar.gz

outdir ?= $(CURDIR)/dist/srpm
spec   ?= $(SPEC_DEFAULT)

MAKEFILE_PATH := $(abspath $(firstword $(MAKEFILE_LIST)))
REPO_ROOT     := $(abspath $(dir $(MAKEFILE_PATH))/..)

.PHONY: srpm srpm-vmon srpm-hermes

srpm:
ifneq (,$(findstring hermes-kms,$(notdir $(spec))))
	$(MAKE) -f "$(MAKEFILE_PATH)" srpm-hermes outdir="$(outdir)"
else
	$(MAKE) -f "$(MAKEFILE_PATH)" srpm-vmon outdir="$(outdir)" spec="$(spec)"
endif

srpm-vmon:
	@set -eu; \
	if ! command -v cargo >/dev/null 2>&1 || ! command -v rpmbuild >/dev/null 2>&1 || ! command -v tar >/dev/null 2>&1; then \
		dnf -y install cargo rust rpm-build tar gzip; \
	fi; \
	spec_path="$(spec)"; \
	case "$$spec_path" in /*) ;; *) spec_path="$(REPO_ROOT)/$$spec_path" ;; esac; \
	version="$$(awk '/^Version:/ {print $$2; exit}' "$$spec_path")"; \
	mkdir -p "$(outdir)"; \
	work="$$(mktemp -d)"; \
	trap 'rm -rf "$$work"' EXIT; \
	mkdir -p "$$work/SOURCES" "$$work/vendor-stage/.cargo"; \
	tar -C "$(REPO_ROOT)" \
		--transform "s,^\.,$(NAME)-$$version," \
		--exclude='./.git' \
		--exclude='./target' \
		--exclude='./third_party' \
		--exclude='./dist' \
		--exclude='./.copr' \
		-czf "$$work/SOURCES/$(NAME)-$$version.tar.gz" .; \
	(cd "$(REPO_ROOT)" && cargo vendor --locked "$$work/vendor-stage/vendor") > "$$work/vendor-stage/.cargo/config.toml"; \
	sed -i "s|$$work/vendor-stage/vendor|vendor|g" "$$work/vendor-stage/.cargo/config.toml"; \
	tar -C "$$work/vendor-stage" -czf "$$work/SOURCES/$(NAME)-$$version-vendor.tar.gz" vendor .cargo; \
	rpmbuild -bs \
		--define "_topdir $$work" \
		--define "_sourcedir $$work/SOURCES" \
		--define "_srcrpmdir $(outdir)" \
		"$$spec_path"

srpm-hermes:
	@set -eu; \
	if ! command -v curl >/dev/null 2>&1 || ! command -v rpmbuild >/dev/null 2>&1 || ! command -v tar >/dev/null 2>&1; then \
		dnf -y install curl rpm-build tar gzip; \
	fi; \
	mkdir -p "$(outdir)"; \
	work="$$(mktemp -d)"; \
	trap 'rm -rf "$$work"' EXIT; \
	mkdir -p "$$work/SOURCES"; \
	curl -fsSL -o "$$work/SOURCES/Hermes-KMS-$(HERMES_VERSION).tar.gz" "$(HERMES_URL)"; \
	tar -xzf "$$work/SOURCES/Hermes-KMS-$(HERMES_VERSION).tar.gz" \
		-C "$$work" --strip-components=3 Hermes-KMS/packaging/rpm/hermes-kms.spec; \
	rpmbuild -bs \
		--define "_topdir $$work" \
		--define "_sourcedir $$work/SOURCES" \
		--define "_srcrpmdir $(outdir)" \
		"$$work/hermes-kms.spec"
