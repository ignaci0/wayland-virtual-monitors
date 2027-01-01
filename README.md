# Wayland Virtual Monitors (`vmon`)

> [!WARNING]
> **Disclaimer:** This is 100% AI slop, use it at your own risk.

Desktop-environment and window-manager agnostic virtual monitor splitting ("Software Picture-by-Picture") for Linux ultrawide displays, with 10-bit HDR10 passthrough, a GTK4 layout editor (`vmon-gui`), and CLI (`vmonctl`).

> **Wayland & Xorg Support:** Although built primarily to solve the lack of compositor-agnostic monitor splitting on **Wayland** (GNOME/Mutter, KDE/KWin, Sway, Hyprland, Niri, COSMIC), **Xorg is also supported** (in SDR mode via Xorg's `modesetting` driver) because virtual monitors are exposed at the Linux DRM/KMS layer below the display server.

## Limitations

- ✅ **Multi-physical-monitor support (same-GPU & multi-GPU):**
  - Configure multiple `[[displays]]` entries per connector `(card, connector)` — each owns its own strictly scoped `layouts` and its own Hermes-KMS `role=host` configfs card (up to 8 virtual outputs *per physical display*).
  - **Zero-blank-screen laptop support:** Any unconfigured connected monitor on an isolated GPU card is automatically exposed as a **1:1 fullscreen passthrough** virtual output (`auto_passthrough_siblings = true` by default), and live DRM hotplug/unplug (`NETLINK_KOBJECT_UEVENT` + fallback scan) immediately lights up plugged-in external displays and tears them down cleanly on unplug without triggering `vmon-fallback.service`.
  - **Mixed-vendor multi-GPU fallback:** If direct cross-GPU `DMA-BUF` import fails (e.g. Intel/AMD iGPU + NVIDIA dGPU laptops), `vmon-presenter` automatically falls back to a read-only linear system-RAM copy (`DMA_BUF_IOCTL_SYNC` + `mmap` → `glTexImage2D`) and reports `cpu_fallback_active` in status instead of leaving the screen blank.
  - **Same-GPU passthrough trade-offs:** Because Linux DRM master is per-`/dev/dri/cardN`, unsplit monitors on the *same* GPU still route through `vmon-presenter` (one extra GPU blit hop; VRR/FreeSync/G-Sync and Night Light / ICC LUT forwarding are not yet forwarded by Hermes-KMS). Monitors on an *unisolated* GPU remain 100% native on `seat0`.
- ⚠️ **Breaking configuration change:** Legacy single-display `[physical]` / top-level `[layouts.*]` configuration format is **ignored** (and fails validation if no `[[displays]]` entries are present). Migrate to `[[displays]]` with per-connector `[displays.layouts.*]`.
- ℹ️ **Maximum of 8 virtual monitors per physical display:**
  - Hermes-KMS enforces a hard cap of **8** outputs per virtual DRM card (`HERMES_KMS_MAX_OUTPUTS = 8`). Because `vmon-presenter` creates one configfs virtual card per physical display, each physical display can expose at most **8** virtual monitors (**4** by default via `displays.virtual_driver.max_outputs`).
  - The output count is fixed when the virtual card is created, so changing `max_outputs` requires restarting `vmon-presenter`. Both `vmon-gui` and `vmonctl` enforce this limit.

## Screenshots

### Dual Virtual Monitor Layout (`Right 16:9`)
![Dual virtual monitor layout editor](docs/screenshots/layout-dual.png)

### Triple Virtual Monitor Layout (`90s`)
![Triple virtual monitor layout editor](docs/screenshots/layout-triple.png)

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

### Installing from Fedora COPR (once published)

```bash
# Enable the COPR repository (ships both wayland-virtual-monitors and an
# unofficial rebuild of upstream hermes-kms-dkms for fedora-45 x86_64/aarch64)
sudo dnf copr enable ignaci0/wayland-virtual-monitors

# Install core + GUI (pulls in hermes-kms-dkms via Recommends:)
sudo dnf install wayland-virtual-monitors wayland-virtual-monitors-gui
```

> **Note:** On **Secure Boot** systems, DKMS kernel modules (`hermes-kms-dkms`) require MOK enrollment before the kernel will load them.

### COPR Repository Setup (Maintainers)

`.copr/Makefile` supports COPR's **`make_srpm`** builder for both packages in the same COPR repository (target chroots: `fedora-45-x86_64`, `fedora-45-aarch64`):

1. **Create a COPR project** named `wayland-virtual-monitors` with chroots `fedora-45-x86_64` and `fedora-45-aarch64`, crediting <https://github.com/Open-Pantheon/Hermes-KMS> as the upstream source for the unofficial `hermes-kms-dkms` rebuild.
2. **Add package `wayland-virtual-monitors`:**
   - Source Type: **SCM** → Clone URL `https://github.com/ignaci0/wayland-virtual-monitors.git`
   - Build SRPM method: **`make_srpm`**
   - Spec File: `packaging/rpm/wayland-virtual-monitors.spec`
   - Makefile: `.copr/Makefile`
   - **Enable internet access** for SRPM generation (needed for `cargo vendor`; the RPM build itself runs strictly `--offline`)
   - Enable **Auto-rebuild** via the GitHub webhook on `ignaci0/wayland-virtual-monitors`
3. **Add package `hermes-kms-dkms`:**
   - Source Type: **SCM** → Clone URL `https://github.com/ignaci0/wayland-virtual-monitors.git`
   - Build SRPM method: **`make_srpm`**
   - Spec File: `hermes-kms.spec`
   - Makefile: `.copr/Makefile`
   - **Enable internet access** for SRPM generation (downloads the unmodified upstream release tarball and spec from `Open-Pantheon/Hermes-KMS`)
   - Leave **Auto-rebuild** disabled and trigger a manual rebuild whenever `HERMES_VERSION` in `.copr/Makefile` is bumped.

### Building Locally

Build versioned `0.4.0` binary RPMs and SRPM locally:

```bash
make rpm
```

This produces two clean packages under `dist/rpmbuild/RPMS/x86_64/`:
- `wayland-virtual-monitors-0.4.0-1.*.rpm` — core `vmon-presenter`, `vmonctl`, `/etc/vmon/config.toml` (`noreplace`), manpages, disabled systemd units (`vmon-presenter.service`, `vmon-fallback.service`), and the inactive udev template `/usr/share/wayland-virtual-monitors/99-vmon-seat.rules` (safe to install; zero boot/udev side effects).
- `wayland-virtual-monitors-gui-0.4.0-1.*.rpm` — GTK4 `vmon-gui`, app launcher entry, custom ultrawide icon, and `vmon-gui(1)`.

Safe installation order on Fedora:

```bash
# 1. Install core + GUI safely first (zero boot/udev side effects)
sudo dnf install dist/rpmbuild/RPMS/x86_64/wayland-virtual-monitors-0.4.0-*.rpm \
                 dist/rpmbuild/RPMS/x86_64/wayland-virtual-monitors-gui-0.4.0-*.rpm

# 2. Test safely via vmon-gui -> Daemon & System -> Start Test Mode
#    (or: vmonctl system test-start)

# 3. Opt into permanent boot mode once verified (with Hermes-KMS installed via DKMS):
#    Use vmon-gui -> Daemon & System -> Install Permanently, or:
sudo vmonctl system install --enable
# Reboot to activate
```

## Backlog

- [ ] **Optional Hermes-KMS enhancements for passthrough parity:** Add VRR/Adaptive Sync (`VRR_ENABLED` / `vrr_capable`), real physical EDID HDR metadata/luminance passthrough, and `GAMMA_LUT` / `DEGAMMA_LUT` / `CTM` forwarding (Night Light / ICC profiles).
