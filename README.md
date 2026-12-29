# Wayland Virtual Monitors (`vmon`)

> [!WARNING]
> **Disclaimer:** This is 100% AI slop, use it at your own risk.

Desktop-environment and window-manager agnostic virtual monitor splitting ("Software Picture-by-Picture") for Linux ultrawide displays, with 10-bit HDR10 passthrough, a GTK4 layout editor (`vmon-gui`), and CLI (`vmonctl`).

> **Wayland & Xorg Support:** Although built primarily to solve the lack of compositor-agnostic monitor splitting on **Wayland** (GNOME/Mutter, KDE/KWin, Sway, Hyprland, Niri, COSMIC), **Xorg is also supported** (in SDR mode via Xorg's `modesetting` driver) because virtual monitors are exposed at the Linux DRM/KMS layer below the display server.

## Screenshots

### Dual Virtual Monitor Layout (`Right 16:9`)
![Dual virtual monitor layout editor](docs/screenshots/layout-dual.png)

### Single Full-Screen Profile
![Single full-screen profile](docs/screenshots/layout-single.png)

### Daemon & System Management
![Daemon and System tab](docs/screenshots/daemon-system.png)

## How It Works

1. **[Hermes-KMS](https://github.com/Open-Pantheon/Hermes-KMS)** (stock Linux kernel DRM/KMS virtual display driver) exposes N independent virtual monitors as standard Linux DRM connectors with CVT timings, HDR10 support, and unique EDID serials.
2. **Any DE or WM** (GNOME/Mutter, KDE/KWin, Sway, Hyprland, Niri, COSMIC, or Xorg) drives those virtual connectors natively with full hardware acceleration, workspaces, panels, maximize/fullscreen boundaries, native `libinput`, and screen-sharing.
3. **`vmon-presenter`** (Rust daemon) holds DRM master on your physical display, imports each virtual monitor's scanout framebuffer + hardware cursor plane zero-copy via `DMA-BUF` + `sync_file`, and composites them onto your physical screen at native refresh rate (auto-detected) with dynamic 10-bit HDR10 passthrough.
4. **`vmon-gui`** (GTK4) and **`vmonctl`** (CLI) share all logic in-process via `vmon-core`—live layout switching, splitting, and editing require zero root permissions, while privileged systemd actions use D-Bus/Polkit only when required.

## Configuration Paths (System vs. Per-User)

- **System baseline (`/etc/vmon/config.toml`)**: Used by `vmon-presenter.service` at boot/login before any user logs in. Ships with a single universal `fullscreen` profile (`width = 0, height = 0`) that automatically adapts to any connected monitor.
- **Per-user layouts (`$XDG_CONFIG_HOME/vmon/config.toml`, default `~/.config/vmon/config.toml`)**: Layouts you create, split, or save in `vmon-gui` are saved per-user with zero privilege escalation.

## Build & Install from Source

```bash
# 1. Build all binaries (vmon-presenter, vmonctl, vmon-gui) and Hermes-KMS if present
make

# 2. Run unit tests
make test

# 3. Install binaries, desktop entry, and default config ONLY (no systemd/udev changes)
sudo make install
```

### Test Safely Before Making Changes Permanent

After `sudo make install`, launch **Virtual Monitors** (`vmon-gui`) from your app launcher → **Daemon & System** → **Start Test Mode** (or run `vmonctl system test-start`). This isolates the physical monitor only in RAM (`/run/udev/rules.d/`), so rebooting always restores your stock display.

### Make Permanent (Opt-In)

Once you've verified everything works smoothly in RAM-only test mode, install the permanent systemd units, emergency fallback, udev rule, and DKMS module either from `vmon-gui` (**Daemon & System → Install Permanently**) or via `make`:

```bash
# 1. Install systemd units, fallback script, and udev seat isolation rule
sudo make install-services

# 2. Install Hermes-KMS via DKMS (rebuilds automatically on future kernel updates)
sudo make install-dkms

# 3. Enable vmon-presenter to start before your display manager at boot
sudo systemctl enable vmon-presenter.service

# 4. Verify all components show as installed
vmonctl system status
```

> [!IMPORTANT]
> **Reboot to activate permanent mode** — do *not* manually start/restart `vmon-presenter.service` while your current desktop session is already running natively on the physical GPU, because your active compositor still holds DRM master on that card (which will trigger `vmon-fallback.service` and disable the udev rule). On reboot, `vmon-presenter.service` automatically quits Plymouth, claims DRM master before GDM/SDDM starts, and hands your desktop the virtual monitors.

To uninstall cleanly (preserving your config files):

```bash
# Remove only boot services & udev rule (keeps binaries installed)
sudo make uninstall-services

# Or remove everything
sudo make uninstall
```

## Building & Installing RPM Packages (Fedora)

Build versioned `0.2.1` binary RPMs and SRPM locally:

```bash
make rpm
```

This produces two clean packages under `dist/rpmbuild/RPMS/x86_64/`:
- `wayland-virtual-monitors-0.2.1-1.*.rpm` — core `vmon-presenter`, `vmonctl`, `/etc/vmon/config.toml` (`noreplace`), manpages, disabled systemd units (`vmon-presenter.service`, `vmon-fallback.service`), and the inactive udev template `/usr/share/wayland-virtual-monitors/99-vmon-seat.rules` (safe to install; zero boot/udev side effects).
- `wayland-virtual-monitors-gui-0.2.1-1.*.rpm` — GTK4 `vmon-gui`, app launcher entry, custom ultrawide icon, and `vmon-gui(1)`.

Safe installation order on Fedora:

```bash
# 1. Install core + GUI safely first (zero boot/udev side effects)
sudo dnf install dist/rpmbuild/RPMS/x86_64/wayland-virtual-monitors-0.2.1-*.rpm \
                 dist/rpmbuild/RPMS/x86_64/wayland-virtual-monitors-gui-0.2.1-*.rpm

# 2. Test safely via vmon-gui -> Daemon & System -> Start Test Mode
#    (or: vmonctl system test-start)

# 3. Opt into permanent boot mode once verified (with Hermes-KMS installed via DKMS):
#    Use vmon-gui -> Daemon & System -> Install Permanently, or:
sudo vmonctl system install --enable
# Reboot to activate
```
