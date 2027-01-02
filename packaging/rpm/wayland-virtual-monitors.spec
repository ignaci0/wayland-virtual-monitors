Name:           wayland-virtual-monitors
Version:        0.5.0
Release:        1%{?dist}
Summary:        DE/WM-agnostic Wayland virtual monitor splitting (Software PBP)

License:        MIT
URL:            https://github.com/ignaci0/wayland-virtual-monitors
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

BuildRequires:  cargo
BuildRequires:  rustc
BuildRequires:  gcc
BuildRequires:  pkgconf-pkg-config
BuildRequires:  libdrm-devel
BuildRequires:  mesa-libgbm-devel
BuildRequires:  mesa-libEGL-devel
BuildRequires:  gtk4-devel
BuildRequires:  systemd-rpm-macros

Requires:       libdrm
Requires:       mesa-libgbm
Requires:       mesa-libEGL
Requires:       mesa-libGLES
Requires:       polkit
Recommends:     hermes-kms-dkms
Requires(post): systemd
Requires(preun): systemd
Requires(postun): systemd
Obsoletes:      %{name}-systemd < 0.2.0
Provides:       %{name}-systemd = %{version}-%{release}

%description
Wayland Virtual Monitors (vmon) implements software Picture-by-Picture (PBP)
at the Linux DRM/KMS layer using Hermes-KMS so that any Wayland compositor
(GNOME/Mutter, KDE/KWin, Sway, Hyprland, Niri, COSMIC) or Xorg treats slices
of a single physical ultrawide display as independent hardware monitors, with
10-bit HDR10 passthrough and native refresh rates.

This core package installs the vmon-presenter daemon, vmonctl CLI, default
system configuration, manpages, disabled systemd units (vmon-presenter.service
and vmon-fallback.service), and the udev seat-isolation template under
%{_datadir}/%{name}/99-vmon-seat.rules with zero boot or udev side effects
until you explicitly opt into permanent mode (via 'vmonctl system install --enable'
or vmon-gui).

%package gui
Summary:        GTK4 graphical layout editor for Wayland Virtual Monitors
Requires:       %{name} = %{version}-%{release}
Requires:       gtk4

%description gui
Native GTK4 desktop application (styled after GNOME Settings) for visually
creating, editing, splitting, reordering, and applying virtual monitor layouts,
plus safe RAM-only test mode and D-Bus systemd management.

%prep
%autosetup -n %{name}-%{version}
tar -xf %{SOURCE1}

%build
cargo build --release --locked --offline

%check
cargo test --workspace --locked --offline

%install
# Core binaries, config, and manpages
install -Dm755 target/release/vmon-presenter %{buildroot}%{_bindir}/vmon-presenter
install -Dm755 target/release/vmonctl %{buildroot}%{_bindir}/vmonctl
install -Dm644 config/default.toml %{buildroot}%{_sysconfdir}/vmon/config.toml
install -Dm644 docs/man/vmonctl.1 %{buildroot}%{_mandir}/man1/vmonctl.1
install -Dm644 docs/man/vmon.conf.5 %{buildroot}%{_mandir}/man5/vmon.conf.5
install -Dm644 docs/man/vmon-presenter.8 %{buildroot}%{_mandir}/man8/vmon-presenter.8

# GUI binary, desktop launcher (matching GTK4 APP_ID and pointing to /usr/bin), icon, and manpage
install -Dm755 target/release/vmon-gui %{buildroot}%{_bindir}/vmon-gui
install -Dm644 packaging/vmon-gui.desktop %{buildroot}%{_datadir}/applications/io.github.wayland_virtual_monitors.VmonGui.desktop
sed -i 's|/usr/local/bin/vmon-gui|%{_bindir}/vmon-gui|g' %{buildroot}%{_datadir}/applications/io.github.wayland_virtual_monitors.VmonGui.desktop
install -Dm644 packaging/io.github.wayland_virtual_monitors.VmonGui.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.github.wayland_virtual_monitors.VmonGui.svg
install -Dm644 docs/man/vmon-gui.1 %{buildroot}%{_mandir}/man1/vmon-gui.1

# Disabled systemd units, fallback script (pointing to /usr/bin and /usr/libexec),
# and inactive udev seat-isolation template under /usr/share
install -Dm755 packaging/vmon-fallback.sh %{buildroot}%{_libexecdir}/vmon-fallback.sh
install -Dm644 packaging/vmon-presenter.service %{buildroot}%{_unitdir}/vmon-presenter.service
sed -i 's|/usr/local/bin/vmon-presenter|%{_bindir}/vmon-presenter|g' %{buildroot}%{_unitdir}/vmon-presenter.service
install -Dm644 packaging/vmon-fallback.service %{buildroot}%{_unitdir}/vmon-fallback.service
sed -i 's|/usr/local/libexec/vmon-fallback.sh|%{_libexecdir}/vmon-fallback.sh|g' %{buildroot}%{_unitdir}/vmon-fallback.service
install -Dm644 packaging/99-vmon-seat.rules %{buildroot}%{_datadir}/%{name}/99-vmon-seat.rules

%post
%systemd_post vmon-presenter.service

%preun
%systemd_preun vmon-presenter.service

%postun
%systemd_postun vmon-presenter.service
if [ "$1" -eq 0 ]; then
    rm -f /etc/udev/rules.d/99-vmon-seat.rules \
          /etc/udev/rules.d/99-vmon-seat.rules.disabled \
          /run/udev/rules.d/99-vmon-seat.rules
    /usr/bin/udevadm control --reload-rules >/dev/null 2>&1 || :
fi

%files
%license LICENSE
%doc README.md
%{_bindir}/vmon-presenter
%{_bindir}/vmonctl
%{_libexecdir}/vmon-fallback.sh
%{_unitdir}/vmon-presenter.service
%{_unitdir}/vmon-fallback.service
%dir %{_datadir}/%{name}
%{_datadir}/%{name}/99-vmon-seat.rules
%dir %{_sysconfdir}/vmon
%config(noreplace) %{_sysconfdir}/vmon/config.toml
%{_mandir}/man1/vmonctl.1*
%{_mandir}/man5/vmon.conf.5*
%{_mandir}/man8/vmon-presenter.8*

%files gui
%{_bindir}/vmon-gui
%{_datadir}/applications/io.github.wayland_virtual_monitors.VmonGui.desktop
%{_datadir}/icons/hicolor/scalable/apps/io.github.wayland_virtual_monitors.VmonGui.svg
%{_mandir}/man1/vmon-gui.1*

%changelog
* Sat Jan 02 2027 Ignacio <ignacio@localhost> - 0.5.0-1
- Add vmon-gui Display & Driver Settings editor (default_layout, physical mode,
  max_outputs, 10-bit HDR10, auto_physical_mm, monitor_name, output_prefix, and
  auto_passthrough_siblings), unsaved-edits guards across all discard paths,
  pending-release GPU state, and user-config layout precedence over stale daemon.
- Add vmonctl CLI parity subcommands (gpus, display mode/unmanage, save, delete),
  unified multi-display lookup, disconnected status output, and active udev GPU
  reporting.
- Add sd_notify Type=notify readiness to vmon-presenter and harden RAM test
  startup/rollback sequencing, live per-display ReloadConfig hot-restart,
  hotplug topology locking, SO_PEERCRED group authorization, and card validation.
- Fix PhysicalOutput EGL/GBM drop order, hermes fd leaks, cursor geometry reuse,
  HDR-to-SDR color_depth reset, RPM %%postun udev cleanup, and add GitHub Actions
  CI (clippy, tests, MSRV 1.85, strict manpage/unit checks, Fedora RPM builds).

* Fri Jan 01 2027 Ignacio <ignacio@localhost> - 0.4.0-1
- Add multi-physical-monitor support with per-connector [[displays]] layouts,
  auto-passthrough for unconfigured monitors, live DRM hotplug/unplug, and
  mixed-vendor multi-GPU CPU readback fallback.
- Reorganize vmon-gui sidebar with top-level GPU cards (Managed/Unmanaged
  switch with confirmation dialogs and udev seat-rule sync), drag-and-drop
  layout reordering indicators, larger 1280x900 default window, and preserved
  layouts when toggling passthrough mode.
- BREAKING: legacy single-display [physical] / top-level [layouts.*] config
  format is ignored; migrate to [[displays]] with [displays.layouts.*].
- Bundle vendored Cargo crates and .copr/Makefile for Fedora COPR builds
  (x86_64 and aarch64), and add Recommends: hermes-kms-dkms.
- Update README screenshots and COPR install/setup documentation.

* Fri Jan 01 2027 Ignacio <ignacio@localhost> - 0.3.0-2
- Bundle vendored Cargo crates as Source1 and build/test with --offline for
  Fedora COPR compatibility.
- Add Recommends: hermes-kms-dkms so users installing from COPR get the driver
  automatically while keeping upstream installs possible.
- Add .copr/Makefile for automated COPR make_srpm builds of both
  wayland-virtual-monitors and hermes-kms-dkms.

* Wed Dec 30 2026 Ignacio <ignacio@localhost> - 0.3.0-1
- Sync per-user and system configs cleanly: vmonctl list/layout/reload/system
  status now recognize ~/.config/vmon/config.toml profiles, apply user-only or
  modified profiles live under their real name, and provide
  `vmonctl system sync-config` (plus Sync to System / Sync Config UI in vmon-gui)
  to atomically update /etc/vmon/config.toml and reload vmon-presenter.
- Support optional profile name labels on IpcRequest::ApplyCustom so
  vmonctl status reports the real layout name instead of "custom".
- Add optional GDM monitors.xml sync to vmon-core, vmonctl, and vmon-gui.
- Enforce Hermes-KMS MAX_VIRTUAL_OUTPUTS (8) across core, daemon, CLI, and GUI,
  and document single-GPU multi-monitor limitations.
- Fix P0/P1 review findings across crates, packaging, and scripts.

* Tue Dec 29 2026 Ignacio <ignacio@localhost> - 0.2.1-1
- Add custom 21:9 ultrawide split-monitor SVG app icon installed into
  hicolor/scalable/apps/.
- Fix Wayland/Xorg dock & taskbar icon matching across all DEs by aligning the
  desktop entry filename and StartupWMClass with GTK4 APP_ID.
- Make vmon-gui a single-instance application (re-launching focuses the
  existing window instead of opening duplicates).

* Tue Dec 29 2026 Ignacio <ignacio@localhost> - 0.2.0-1
- Merge wayland-virtual-monitors-systemd into the core package (obsoleting
  wayland-virtual-monitors-systemd < 0.2.0).
- Ship 99-vmon-seat.rules as an inactive template under
  /usr/share/wayland-virtual-monitors/99-vmon-seat.rules so installing the RPM
  has zero boot or udev side effects until permanent mode is opted into.
- Update vmon-core (used by both vmonctl and vmon-gui) to load the udev rule
  template from /usr/share and handle RPM /usr layouts without shadowing.
- Add a Fill button to the vmon-gui Resolution row to expand the selected
  monitor into available left/right and top/bottom gaps without moving or
  overlapping other monitors.

* Tue Dec 29 2026 Ignacio <ignacio@localhost> - 0.1.0-1
- Initial 0.1.0 release with core presenter daemon, vmonctl CLI, GTK4 vmon-gui,
  10-bit HDR10 passthrough, manpages, and opt-in systemd/udev subpackage.
