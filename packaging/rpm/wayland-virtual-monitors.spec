Name:           wayland-virtual-monitors
Version:        0.1.0
Release:        1%{?dist}
Summary:        DE/WM-agnostic Wayland virtual monitor splitting (Software PBP)

License:        MIT
URL:            https://github.com/ignaci0/wayland-virtual-monitors
Source0:        %{name}-%{version}.tar.gz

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

%description
Wayland Virtual Monitors (vmon) implements software Picture-by-Picture (PBP)
at the Linux DRM/KMS layer using Hermes-KMS so that any Wayland compositor
(GNOME/Mutter, KDE/KWin, Sway, Hyprland, Niri, COSMIC) or Xorg treats slices
of a single physical ultrawide display as independent hardware monitors, with
10-bit HDR10 passthrough and native refresh rates.

This core package installs only the vmon-presenter daemon, vmonctl CLI,
default system configuration, and manpages with no boot or udev side effects.

%package gui
Summary:        GTK4 graphical layout editor for Wayland Virtual Monitors
Requires:       %{name} = %{version}-%{release}
Requires:       gtk4

%description gui
Native GTK4 desktop application (styled after GNOME Settings) for visually
creating, editing, splitting, reordering, and applying virtual monitor layouts,
plus safe RAM-only test mode and D-Bus systemd management.

%package systemd
Summary:        Opt-in systemd boot units and udev seat isolation for Wayland Virtual Monitors
Requires:       %{name} = %{version}-%{release}
Requires(post): systemd
Requires(preun): systemd
Requires(postun): systemd

%description systemd
Optional boot-time integration for Wayland Virtual Monitors: installs
vmon-presenter.service, vmon-fallback.service (automatic native-display
recovery on failure), and /usr/lib/udev/rules.d/99-vmon-seat.rules.

Installing this package does NOT automatically enable vmon-presenter.service;
test safely first, ensure hermes_kms is installed (e.g. via DKMS), and then
enable explicitly with 'sudo systemctl enable vmon-presenter.service'.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --locked

%check
cargo test --workspace --locked

%install
# Core binaries, config, and manpages
install -Dm755 target/release/vmon-presenter %{buildroot}%{_bindir}/vmon-presenter
install -Dm755 target/release/vmonctl %{buildroot}%{_bindir}/vmonctl
install -Dm644 config/default.toml %{buildroot}%{_sysconfdir}/vmon/config.toml
install -Dm644 docs/man/vmonctl.1 %{buildroot}%{_mandir}/man1/vmonctl.1
install -Dm644 docs/man/vmon.conf.5 %{buildroot}%{_mandir}/man5/vmon.conf.5
install -Dm644 docs/man/vmon-presenter.8 %{buildroot}%{_mandir}/man8/vmon-presenter.8

# GUI binary, desktop launcher (pointing to /usr/bin), and manpage
install -Dm755 target/release/vmon-gui %{buildroot}%{_bindir}/vmon-gui
install -Dm644 packaging/vmon-gui.desktop %{buildroot}%{_datadir}/applications/vmon-gui.desktop
sed -i 's|/usr/local/bin/vmon-gui|%{_bindir}/vmon-gui|g' %{buildroot}%{_datadir}/applications/vmon-gui.desktop
install -Dm644 docs/man/vmon-gui.1 %{buildroot}%{_mandir}/man1/vmon-gui.1

# Opt-in systemd units, fallback script (pointing to /usr/bin and /usr/libexec), and udev rule
install -Dm755 packaging/vmon-fallback.sh %{buildroot}%{_libexecdir}/vmon-fallback.sh
install -Dm644 packaging/vmon-presenter.service %{buildroot}%{_unitdir}/vmon-presenter.service
sed -i 's|/usr/local/bin/vmon-presenter|%{_bindir}/vmon-presenter|g' %{buildroot}%{_unitdir}/vmon-presenter.service
install -Dm644 packaging/vmon-fallback.service %{buildroot}%{_unitdir}/vmon-fallback.service
sed -i 's|/usr/local/libexec/vmon-fallback.sh|%{_libexecdir}/vmon-fallback.sh|g' %{buildroot}%{_unitdir}/vmon-fallback.service
install -Dm644 packaging/99-vmon-seat.rules %{buildroot}%{_udevrulesdir}/99-vmon-seat.rules

%post systemd
%systemd_post vmon-presenter.service

%preun systemd
%systemd_preun vmon-presenter.service

%postun systemd
%systemd_postun vmon-presenter.service

%files
%license LICENSE
%doc README.md
%{_bindir}/vmon-presenter
%{_bindir}/vmonctl
%dir %{_sysconfdir}/vmon
%config(noreplace) %{_sysconfdir}/vmon/config.toml
%{_mandir}/man1/vmonctl.1*
%{_mandir}/man5/vmon.conf.5*
%{_mandir}/man8/vmon-presenter.8*

%files gui
%{_bindir}/vmon-gui
%{_datadir}/applications/vmon-gui.desktop
%{_mandir}/man1/vmon-gui.1*

%files systemd
%{_libexecdir}/vmon-fallback.sh
%{_unitdir}/vmon-presenter.service
%{_unitdir}/vmon-fallback.service
%{_udevrulesdir}/99-vmon-seat.rules

%changelog
* Tue Dec 29 2026 Ignacio <ignacio@localhost> - 0.1.0-1
- Initial 0.1.0 release with core presenter daemon, vmonctl CLI, GTK4 vmon-gui,
  10-bit HDR10 passthrough, manpages, and opt-in systemd/udev subpackage.
