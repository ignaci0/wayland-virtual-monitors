//! Pure-Rust D-Bus systemd management and permanent system installation helpers.
//!
//! - All systemd lifecycle actions (`StartUnit`, `StopUnit`, `RestartUnit`, `Reload`,
//!   `EnableUnitFiles`, `DisableUnitFiles`, `GetUnitFileState`) talk directly to
//!   `org.freedesktop.systemd1` over D-Bus with Polkit `MethodFlags::AllowInteractiveAuth`
//!   (never spawning `systemctl`).
//! - Permanent file installation/uninstallation (`/etc/systemd/system/`, `/etc/udev/rules.d/`,
//!   `/usr/local/bin/`, `/usr/local/libexec/`, `/etc/vmon/config.toml`) is implemented in pure
//!   Rust and shared between `vmonctl` and `vmon-gui`. When invoked as a non-root user, callers
//!   can re-invoke themselves via `pkexec` only for the privileged file-write step.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use zbus::blocking::Connection;
use zbus::proxy::MethodFlags;
use zbus::zvariant::OwnedObjectPath;

const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER_IFACE: &str = "org.freedesktop.systemd1.Manager";
const UNIT_IFACE: &str = "org.freedesktop.DBus.Properties";

pub const PROD_UNIT: &str = "vmon-presenter.service";
pub const FALLBACK_UNIT: &str = "vmon-fallback.service";
pub const TEST_UNIT: &str = "vmon-presenter-test.service";

pub const PRESENTER_UNIT_PATH: &str = "/etc/systemd/system/vmon-presenter.service";
pub const FALLBACK_UNIT_PATH: &str = "/etc/systemd/system/vmon-fallback.service";
pub const SYSTEM_PRESENTER_UNIT_PATH: &str = "/usr/lib/systemd/system/vmon-presenter.service";
pub const SYSTEM_FALLBACK_UNIT_PATH: &str = "/usr/lib/systemd/system/vmon-fallback.service";
pub const FALLBACK_SCRIPT_PATH: &str = "/usr/local/libexec/vmon-fallback.sh";
pub const SYSTEM_FALLBACK_SCRIPT_PATH: &str = "/usr/libexec/vmon-fallback.sh";
pub const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/99-vmon-seat.rules";
pub const RAM_UDEV_RULE_PATH: &str = "/run/udev/rules.d/99-vmon-seat.rules";
pub const UDEV_RULE_TEMPLATE_PATHS: &[&str] = &[
    "/usr/share/wayland-virtual-monitors/99-vmon-seat.rules",
    "/usr/local/share/wayland-virtual-monitors/99-vmon-seat.rules",
];
pub const SYSTEM_CONFIG_PATH: &str = "/etc/vmon/config.toml";
pub const BIN_DIR: &str = "/usr/local/bin";
pub const SYSTEM_BIN_DIR: &str = "/usr/bin";

const PRESENTER_SERVICE_SRC: &str = include_str!("../../../packaging/vmon-presenter.service");
const FALLBACK_SERVICE_SRC: &str = include_str!("../../../packaging/vmon-fallback.service");
const FALLBACK_SCRIPT_SRC: &str = include_str!("../../../packaging/vmon-fallback.sh");
const UDEV_RULE_SRC: &str = include_str!("../../../packaging/99-vmon-seat.rules");
const DEFAULT_CONFIG_SRC: &str = include_str!("../../../config/default.toml");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceState {
    pub unit_name: String,
    pub active_state: String,
    pub sub_state: String,
    pub unit_file_state: String,
}

#[derive(Debug, Clone)]
pub struct InstallationStatus {
    pub units_installed: bool,
    pub udev_permanent: bool,
    pub udev_ram_only: bool,
    pub binaries_installed: bool,
    pub system_config_installed: bool,
    pub hermes_module_installed: bool,
    pub hermes_module_loaded: bool,
    pub unit_file_state: String,
}

fn root_path(root: &Path, abs: &str) -> PathBuf {
    let rel = abs.strip_prefix('/').unwrap_or(abs);
    if root == Path::new("/") {
        PathBuf::from(abs)
    } else {
        root.join(rel)
    }
}

/// Load the udev seat-isolation rule template, preferring `/usr/share/wayland-virtual-monitors/`
/// (RPM install), then `/usr/local/share/wayland-virtual-monitors/` (source install), and
/// finally the compiled-in fallback template.
pub fn load_udev_rule_template() -> String {
    load_udev_rule_template_in(Path::new("/"))
}

fn load_udev_rule_template_in(root: &Path) -> String {
    for candidate in UDEV_RULE_TEMPLATE_PATHS {
        let p = root_path(root, candidate);
        if let Ok(content) = fs::read_to_string(&p) {
            if !content.trim().is_empty() {
                return content;
            }
        }
    }
    UDEV_RULE_SRC.to_string()
}

fn is_usr_packaged_in(root: &Path) -> bool {
    root_path(root, SYSTEM_BIN_DIR).join("vmon-presenter").exists()
        && root_path(root, SYSTEM_PRESENTER_UNIT_PATH).exists()
        && root_path(root, SYSTEM_FALLBACK_UNIT_PATH).exists()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FsProbe {
    units_installed: bool,
    udev_permanent: bool,
    udev_ram_only: bool,
    binaries_installed: bool,
    system_config_installed: bool,
}

fn probe_fs_in(root: &Path) -> FsProbe {
    let etc_units = root_path(root, PRESENTER_UNIT_PATH).exists()
        && root_path(root, FALLBACK_UNIT_PATH).exists();
    let usr_units = root_path(root, SYSTEM_PRESENTER_UNIT_PATH).exists()
        && root_path(root, SYSTEM_FALLBACK_UNIT_PATH).exists();
    let local_bins = root_path(root, BIN_DIR).join("vmon-presenter").exists()
        && root_path(root, BIN_DIR).join("vmonctl").exists();
    let usr_bins = root_path(root, SYSTEM_BIN_DIR).join("vmon-presenter").exists()
        && root_path(root, SYSTEM_BIN_DIR).join("vmonctl").exists();

    FsProbe {
        units_installed: etc_units || usr_units,
        udev_permanent: root_path(root, UDEV_RULE_PATH).exists(),
        udev_ram_only: root_path(root, RAM_UDEV_RULE_PATH).exists(),
        binaries_installed: local_bins || usr_bins,
        system_config_installed: root_path(root, SYSTEM_CONFIG_PATH).exists(),
    }
}

impl InstallationStatus {
    pub fn probe() -> Self {
        let fs_probe = probe_fs_in(Path::new("/"));
        let hermes_module_loaded = Path::new("/sys/module/hermes_kms").exists();
        let hermes_module_installed = Command::new("/usr/sbin/modinfo")
            .arg("hermes_kms")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let unit_file_state =
            get_unit_file_state(PROD_UNIT).unwrap_or_else(|_| "not-installed".to_string());

        Self {
            units_installed: fs_probe.units_installed,
            udev_permanent: fs_probe.udev_permanent,
            udev_ram_only: fs_probe.udev_ram_only,
            binaries_installed: fs_probe.binaries_installed,
            system_config_installed: fs_probe.system_config_installed,
            hermes_module_installed,
            hermes_module_loaded,
            unit_file_state,
        }
    }

    pub fn is_fully_installed(&self) -> bool {
        self.units_installed
            && self.udev_permanent
            && self.binaries_installed
            && self.hermes_module_installed
    }
}

pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Detect whichever vmon presenter systemd unit is active/loaded (`vmon-presenter.service`
/// or `vmon-presenter-test.service`).
pub fn query_presenter_service() -> Result<ServiceState> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    for unit in [PROD_UNIT, TEST_UNIT] {
        if let Ok(state) = query_unit(&conn, unit) {
            if state.active_state == "active" || state.active_state == "activating" {
                return Ok(state);
            }
        }
    }
    if let Ok(state) = query_unit(&conn, PROD_UNIT) {
        return Ok(state);
    }
    Ok(ServiceState {
        unit_name: PROD_UNIT.to_string(),
        active_state: "inactive".to_string(),
        sub_state: "dead".to_string(),
        unit_file_state: get_unit_file_state(PROD_UNIT)
            .unwrap_or_else(|_| "not-installed".to_string()),
    })
}

pub fn get_unit_file_state(unit_name: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let reply = conn
        .call_method(
            Some(SYSTEMD_DEST),
            SYSTEMD_PATH,
            Some(MANAGER_IFACE),
            "GetUnitFileState",
            &(unit_name,),
        )
        .with_context(|| format!("GetUnitFileState({unit_name})"))?;
    let state: String = reply.body().deserialize()?;
    Ok(state)
}

fn query_unit(conn: &Connection, unit_name: &str) -> Result<ServiceState> {
    let reply = conn
        .call_method(
            Some(SYSTEMD_DEST),
            SYSTEMD_PATH,
            Some(MANAGER_IFACE),
            "GetUnit",
            &(unit_name,),
        )
        .with_context(|| format!("GetUnit({unit_name})"))?;
    let unit_path: OwnedObjectPath = reply.body().deserialize()?;

    let active_reply = conn.call_method(
        Some(SYSTEMD_DEST),
        unit_path.as_str(),
        Some(UNIT_IFACE),
        "Get",
        &("org.freedesktop.systemd1.Unit", "ActiveState"),
    )?;
    let active_val: zbus::zvariant::OwnedValue = active_reply.body().deserialize()?;
    let active_state: String = active_val.try_into()?;

    let sub_reply = conn.call_method(
        Some(SYSTEMD_DEST),
        unit_path.as_str(),
        Some(UNIT_IFACE),
        "Get",
        &("org.freedesktop.systemd1.Unit", "SubState"),
    )?;
    let sub_val: zbus::zvariant::OwnedValue = sub_reply.body().deserialize()?;
    let sub_state: String = sub_val.try_into()?;

    let unit_file_state = get_unit_file_state(unit_name).unwrap_or_else(|_| "transient".to_string());

    Ok(ServiceState {
        unit_name: unit_name.to_string(),
        active_state,
        sub_state,
        unit_file_state,
    })
}

/// Call StartUnit / StopUnit / RestartUnit on systemd over D-Bus with Polkit
/// interactive authorization enabled (prompts for password only when required).
pub fn control_unit(unit_name: &str, action: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let method = match action {
        "start" => "StartUnit",
        "stop" => "StopUnit",
        "restart" => "RestartUnit",
        other => bail!("unsupported systemd action: {other}"),
    };

    let proxy = zbus::blocking::Proxy::new(&conn, SYSTEMD_DEST, SYSTEMD_PATH, MANAGER_IFACE)?;
    let job_path: Option<OwnedObjectPath> = proxy
        .call_with_flags(
            method,
            MethodFlags::AllowInteractiveAuth.into(),
            &(unit_name, "replace"),
        )
        .with_context(|| format!("{method}({unit_name}) failed"))?;

    let job_str = job_path
        .as_ref()
        .map(|p| p.as_str())
        .unwrap_or("(no job path)");
    Ok(format!("{method}({unit_name}) queued: {job_str}"))
}

/// Equivalent of `systemctl daemon-reload` over pure D-Bus with Polkit interactive auth.
pub fn reload_daemon() -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let proxy = zbus::blocking::Proxy::new(&conn, SYSTEMD_DEST, SYSTEMD_PATH, MANAGER_IFACE)?;
    let _: Option<()> = proxy
        .call_with_flags("Reload", MethodFlags::AllowInteractiveAuth.into(), &())
        .context("systemd Manager.Reload() failed")?;
    Ok("Systemd manager reloaded (daemon-reload).".to_string())
}

/// Equivalent of `systemctl enable <unit>` over pure D-Bus with Polkit interactive auth.
pub fn enable_unit(unit_name: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let proxy = zbus::blocking::Proxy::new(&conn, SYSTEMD_DEST, SYSTEMD_PATH, MANAGER_IFACE)?;
    let files = vec![unit_name];
    let _: Option<(bool, Vec<(String, String, String)>)> = proxy
        .call_with_flags(
            "EnableUnitFiles",
            MethodFlags::AllowInteractiveAuth.into(),
            &(files, false, true),
        )
        .with_context(|| format!("EnableUnitFiles({unit_name}) failed"))?;
    let _ = reload_daemon();
    Ok(format!("Enabled {unit_name} to start on boot."))
}

/// Equivalent of `systemctl disable <unit>` over pure D-Bus with Polkit interactive auth.
pub fn disable_unit(unit_name: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let proxy = zbus::blocking::Proxy::new(&conn, SYSTEMD_DEST, SYSTEMD_PATH, MANAGER_IFACE)?;
    let files = vec![unit_name];
    let _: Option<Vec<(String, String, String)>> = proxy
        .call_with_flags(
            "DisableUnitFiles",
            MethodFlags::AllowInteractiveAuth.into(),
            &(files, false),
        )
        .with_context(|| format!("DisableUnitFiles({unit_name}) failed"))?;
    let _ = reload_daemon();
    Ok(format!("Disabled {unit_name} from starting on boot."))
}

/// Core filesystem installation logic parameterized by `root` for sandboxed testing.
fn install_system_files_in(
    root: &Path,
    bin_source_dir: &Path,
    source_config: Option<&Path>,
) -> Result<()> {
    let usr_packaged = is_usr_packaged_in(root);

    if !usr_packaged {
        // 1. Install binaries from bin_source_dir into /usr/local/bin
        let bin_dir = root_path(root, BIN_DIR);
        fs::create_dir_all(&bin_dir).context("create /usr/local/bin")?;
        for bin_name in ["vmon-presenter", "vmonctl", "vmon-gui"] {
            let src = bin_source_dir.join(bin_name);
            if src.exists() {
                let dst = bin_dir.join(bin_name);
                if src != dst {
                    fs::copy(&src, &dst)
                        .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
                    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
                }
            }
        }

        // 2. Install fallback script
        let fb_script = root_path(root, FALLBACK_SCRIPT_PATH);
        if let Some(parent) = fb_script.parent() {
            fs::create_dir_all(parent).context("create /usr/local/libexec")?;
        }
        fs::write(&fb_script, FALLBACK_SCRIPT_SRC).context("write vmon-fallback.sh")?;
        fs::set_permissions(&fb_script, fs::Permissions::from_mode(0o755))?;

        // 3. Install systemd units
        let presenter_unit = root_path(root, PRESENTER_UNIT_PATH);
        if let Some(parent) = presenter_unit.parent() {
            fs::create_dir_all(parent).context("create /etc/systemd/system")?;
        }
        fs::write(&presenter_unit, PRESENTER_SERVICE_SRC)
            .context("write vmon-presenter.service")?;
        fs::set_permissions(&presenter_unit, fs::Permissions::from_mode(0o644))?;

        let fallback_unit = root_path(root, FALLBACK_UNIT_PATH);
        fs::write(&fallback_unit, FALLBACK_SERVICE_SRC)
            .context("write vmon-fallback.service")?;
        fs::set_permissions(&fallback_unit, fs::Permissions::from_mode(0o644))?;

        // 4. Install local udev rule template if no template exists yet
        let local_tpl = root_path(root, UDEV_RULE_TEMPLATE_PATHS[1]);
        if !root_path(root, UDEV_RULE_TEMPLATE_PATHS[0]).exists() && !local_tpl.exists() {
            if let Some(parent) = local_tpl.parent() {
                fs::create_dir_all(parent).context("create /usr/local/share/wayland-virtual-monitors")?;
            }
            fs::write(&local_tpl, UDEV_RULE_SRC).context("write udev rule template")?;
            fs::set_permissions(&local_tpl, fs::Permissions::from_mode(0o644))?;
        }
    }

    // Install /etc/vmon/config.toml (preserve existing unless copying user's active config)
    let sys_cfg = root_path(root, SYSTEM_CONFIG_PATH);
    if let Some(parent) = sys_cfg.parent() {
        fs::create_dir_all(parent).context("create /etc/vmon")?;
    }
    if let Some(src_cfg) = source_config {
        if src_cfg.exists() && src_cfg != sys_cfg {
            fs::copy(src_cfg, &sys_cfg)
                .with_context(|| format!("copy {} -> {}", src_cfg.display(), sys_cfg.display()))?;
        }
    } else if !sys_cfg.exists() {
        fs::write(&sys_cfg, DEFAULT_CONFIG_SRC).context("write /etc/vmon/config.toml")?;
    }
    fs::set_permissions(&sys_cfg, fs::Permissions::from_mode(0o644))?;

    // Install permanent udev rule from /usr/share (or /usr/local/share) template
    let udev_rule = root_path(root, UDEV_RULE_PATH);
    if let Some(parent) = udev_rule.parent() {
        fs::create_dir_all(parent).context("create /etc/udev/rules.d")?;
    }
    let _ = fs::remove_file(root_path(root, &format!("{UDEV_RULE_PATH}.disabled")));
    let udev_content = load_udev_rule_template_in(root);
    fs::write(&udev_rule, udev_content).context("write 99-vmon-seat.rules")?;
    fs::set_permissions(&udev_rule, fs::Permissions::from_mode(0o644))?;

    Ok(())
}

/// Core filesystem uninstallation logic parameterized by `root` for sandboxed testing.
/// Removes only administrator-installed files in `/etc`, `/run`, and `/usr/local`;
/// never removes RPM-packaged files under `/usr/lib` or `/usr/share`.
fn uninstall_system_files_in(root: &Path) {
    let disabled_rule = format!("{UDEV_RULE_PATH}.disabled");
    for path in [
        PRESENTER_UNIT_PATH,
        FALLBACK_UNIT_PATH,
        FALLBACK_SCRIPT_PATH,
        UDEV_RULE_PATH,
        disabled_rule.as_str(),
        RAM_UDEV_RULE_PATH,
    ] {
        let p = root_path(root, path);
        if p.exists() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Install binaries (from `bin_source_dir`), `/etc/vmon/config.toml` (if missing or `source_config`
/// provided), systemd units, emergency fallback script, and udev seat isolation rule.
/// On an RPM-packaged `/usr` installation, preserves `/usr` binaries/units and installs the
/// permanent udev rule from `/usr/share/wayland-virtual-monitors/99-vmon-seat.rules`.
/// Then reloads udev and systemd via D-Bus. Must be run as root.
pub fn install_system_files(
    bin_source_dir: &Path,
    source_config: Option<&Path>,
    enable_on_boot: bool,
) -> Result<String> {
    if !is_root() {
        bail!("root privileges required to install system files");
    }

    install_system_files_in(Path::new("/"), bin_source_dir, source_config)?;

    let _ = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status();

    // Install Hermes-KMS kernel module via DKMS if not already installed in /lib/modules
    let mut mod_installed = Command::new("/usr/sbin/modinfo")
        .arg("hermes_kms")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !mod_installed {
        if let Some(repo_root) = bin_source_dir.parent().and_then(|p| p.parent()) {
            let hermes_dir = repo_root.join("third_party/Hermes-KMS");
            if hermes_dir.join("dkms.conf").exists() {
                let add_out = Command::new("/usr/sbin/dkms")
                    .arg("add")
                    .arg(&hermes_dir)
                    .output()
                    .context("run dkms add for Hermes-KMS")?;
                let add_err = String::from_utf8_lossy(&add_out.stderr);
                if !add_out.status.success() && !add_err.contains("already") {
                    bail!("dkms add failed: {}", add_err.trim());
                }
                let dkms_out = Command::new("/usr/sbin/dkms")
                    .arg("autoinstall")
                    .output()
                    .context("run dkms autoinstall for Hermes-KMS")?;
                if !dkms_out.status.success() {
                    bail!(
                        "dkms autoinstall failed: {}",
                        String::from_utf8_lossy(&dkms_out.stderr).trim()
                    );
                }
                mod_installed = Command::new("/usr/sbin/modinfo")
                    .arg("hermes_kms")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
            }
        }
    }

    // Reload systemd via D-Bus and optionally enable on boot
    let _ = reload_daemon();
    if enable_on_boot {
        let _ = enable_unit(PROD_UNIT);
    }

    if mod_installed {
        Ok("Installed permanent udev rule, systemd integration, and verified Hermes-KMS DKMS module. Reboot to activate."
            .to_string())
    } else {
        Ok("Installed permanent udev rule and systemd integration. Hermes-KMS module still needs DKMS installation before rebooting."
            .to_string())
    }
}

/// Remove installed systemd units, fallback script, and udev seat rule, and reload systemd/udev.
/// Must be run as root.
pub fn uninstall_system_files() -> Result<String> {
    if !is_root() {
        bail!("root privileges required to uninstall system files");
    }

    let _ = disable_unit(PROD_UNIT);
    uninstall_system_files_in(Path::new("/"));
    let _ = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status();
    let _ = reload_daemon();
    Ok("Disabled permanent boot mode, removed udev seat rule, and reloaded systemd."
        .to_string())
}

/// Start RAM-only (non-persistent) test mode.
/// Writes the udev seat rule ONLY to `/run/udev/rules.d/` (tmpfs, vanishes on reboot),
/// loads `hermes_kms` if needed, stops display-manager/kmscon to free DRM master,
/// starts `vmon-presenter-test.service`, and restarts `display-manager.service`.
/// Automatically rolls back if `vmon-presenter-test.service` fails to start.
/// Must be run as root (and detached from the user's graphical session).
pub fn start_ram_test(bin_source_dir: &Path, config_path: &Path) -> Result<String> {
    if !is_root() {
        bail!("root privileges required to start RAM-only test mode");
    }
    let presenter_bin = bin_source_dir.join("vmon-presenter");
    if !presenter_bin.exists() {
        bail!("vmon-presenter binary not found at {}", presenter_bin.display());
    }
    if !config_path.exists() {
        bail!("config file not found at {}", config_path.display());
    }

    // Detach into our own session so stopping display-manager cannot kill us mid-switch.
    unsafe {
        libc::setsid();
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }

    // 1. Ensure hermes_kms is loaded (try modprobe first, then repo third_party build) and configfs mounted.
    if !Path::new("/sys/module/hermes_kms").exists() {
        let modprobe_ok = Command::new("/usr/sbin/modprobe")
            .args(["hermes_kms", "devices=0", "session_devices=0"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !modprobe_ok {
            if let Some(repo_root) = bin_source_dir.parent().and_then(|p| p.parent()) {
                let ko = repo_root.join("third_party/Hermes-KMS/kernel/hermes-kms/hermes_kms.ko");
                if ko.exists() {
                    let _ = Command::new("/usr/sbin/insmod")
                        .arg(&ko)
                        .args(["devices=0", "session_devices=0"])
                        .status();
                }
            }
        }
    }
    if !Path::new("/sys/kernel/config/hermes-kms").exists() {
        let _ = Command::new("/usr/bin/mount")
            .args(["-t", "configfs", "none", "/sys/kernel/config"])
            .status();
    }

    // 2. Write RAM-only udev rule in /run/udev/rules.d/ from the installed template
    if let Some(parent) = Path::new(RAM_UDEV_RULE_PATH).parent() {
        fs::create_dir_all(parent).context("create /run/udev/rules.d")?;
    }
    let udev_content = load_udev_rule_template();
    fs::write(RAM_UDEV_RULE_PATH, udev_content).context("write RAM udev rule")?;
    let _ = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status();
    let _ = Command::new("/usr/bin/udevadm")
        .args(["trigger", "--subsystem-match=drm"])
        .status();
    let _ = Command::new("/usr/bin/udevadm").arg("settle").status();

    // 3. Stop display-manager & kmscon consoles to release DRM master on physical card.
    let _ = control_unit("display-manager.service", "stop");
    let _ = Command::new("/usr/bin/systemctl")
        .args(["stop", "kmsconvt@*.service"])
        .status();
    std::thread::sleep(std::time::Duration::from_secs(1));

    // 4. Start transient vmon-presenter-test.service
    let _ = control_unit(TEST_UNIT, "stop");
    let _ = Command::new("/usr/bin/systemctl")
        .args(["reset-failed", TEST_UNIT])
        .status();
    let run_status = Command::new("/usr/bin/systemd-run")
        .arg(format!("--unit={TEST_UNIT}"))
        .arg("--description=vmon-presenter RAM test")
        .args(["-p", "Restart=on-failure", "-p", "RestartSec=1"])
        .arg(&presenter_bin)
        .arg("--config")
        .arg(config_path)
        .status()
        .context("launch vmon-presenter-test.service")?;

    std::thread::sleep(std::time::Duration::from_secs(1));
    let active = query_presenter_service()
        .map(|s| s.unit_name == TEST_UNIT && s.active_state == "active")
        .unwrap_or(false);

    if !run_status.success() || !active {
        // Automatic rollback to native display
        let _ = fs::remove_file(RAM_UDEV_RULE_PATH);
        let _ = Command::new("/usr/bin/udevadm")
            .args(["control", "--reload-rules"])
            .status();
        let _ = Command::new("/usr/bin/udevadm")
            .args(["trigger", "--subsystem-match=drm"])
            .status();
        let _ = control_unit("display-manager.service", "start");
        bail!("vmon-presenter-test.service failed to start; rolled back to native display");
    }

    // 5. Restart display-manager onto the virtual monitors
    let _ = control_unit("display-manager.service", "start");
    Ok("RAM-only test mode started.".to_string())
}

/// Stop RAM-only test mode, remove `/run/udev/rules.d/99-vmon-seat.rules`,
/// and restore `display-manager.service` back onto the native physical display.
pub fn stop_ram_test() -> Result<String> {
    if !is_root() {
        bail!("root privileges required to stop RAM-only test mode");
    }

    unsafe {
        libc::setsid();
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }

    let _ = control_unit("display-manager.service", "stop");
    let _ = control_unit(TEST_UNIT, "stop");
    let _ = fs::remove_file(RAM_UDEV_RULE_PATH);
    let _ = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status();
    let _ = Command::new("/usr/bin/udevadm")
        .args(["trigger", "--subsystem-match=drm"])
        .status();
    let _ = Command::new("/usr/bin/udevadm").arg("settle").status();
    let _ = control_unit("display-manager.service", "start");
    Ok("Stopped RAM-only test mode and restored native display.".to_string())
}

/// Spawn the current executable via `pkexec systemd-run --no-block --collect` so it runs
/// inside `system.slice` (outside the user's graphical session cgroup) and survives
/// `display-manager.service` stopping and restarting.
pub fn spawn_self_privileged_detached(args: &[&str]) -> Result<String> {
    let exe: PathBuf = std::env::current_exe().context("resolve current executable path")?;
    Command::new("pkexec")
        .args([
            "/usr/bin/systemd-run",
            "--no-block",
            "--collect",
            "--description=vmon RAM test switcher",
        ])
        .arg(&exe)
        .args(args)
        .spawn()
        .context("failed to launch pkexec systemd-run for privilege escalation")?;
    Ok("Privilege prompt opened; switching display manager in system.slice…".to_string())
}

/// Invoke the current executable via `pkexec` ONLY when not already root, passing `args`.
/// Used exclusively for privileged `/etc` and `/usr/local` file writes; systemd actions use
/// pure D-Bus with Polkit interactive authorization directly.
pub fn run_self_privileged(args: &[&str]) -> Result<String> {
    let exe: PathBuf = std::env::current_exe().context("resolve current executable path")?;
    let output = Command::new("pkexec")
        .arg(&exe)
        .args(args)
        .output()
        .context("failed to invoke pkexec for privilege escalation")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "privileged action failed: {} {}",
            stderr.trim(),
            stdout.trim()
        );
    }
    let out = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(if out.is_empty() {
        "Completed privileged action.".to_string()
    } else {
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_sandbox(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vmon-systemd-test-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn template_resolution_prefers_usr_share_then_usr_local_then_embedded() {
        let root = make_sandbox("tpl");

        // Fallback to compiled-in template when neither file exists
        assert_eq!(load_udev_rule_template_in(&root), UDEV_RULE_SRC);

        // /usr/local/share overrides compiled-in
        let local_tpl = root_path(&root, UDEV_RULE_TEMPLATE_PATHS[1]);
        fs::create_dir_all(local_tpl.parent().unwrap()).unwrap();
        fs::write(&local_tpl, "# local template\n").unwrap();
        assert_eq!(load_udev_rule_template_in(&root), "# local template\n");

        // /usr/share overrides /usr/local/share
        let usr_tpl = root_path(&root, UDEV_RULE_TEMPLATE_PATHS[0]);
        fs::create_dir_all(usr_tpl.parent().unwrap()).unwrap();
        fs::write(&usr_tpl, "# rpm usr share template\n").unwrap();
        assert_eq!(
            load_udev_rule_template_in(&root),
            "# rpm usr share template\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rpm_layout_install_uses_usr_share_template_without_shadowing() {
        let root = make_sandbox("rpm");

        // Simulate RPM-installed files under /usr
        for rel in [
            "usr/bin/vmon-presenter",
            "usr/bin/vmonctl",
            "usr/libexec/vmon-fallback.sh",
            "usr/lib/systemd/system/vmon-presenter.service",
            "usr/lib/systemd/system/vmon-fallback.service",
        ] {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "packaged").unwrap();
        }
        let usr_tpl = root_path(&root, UDEV_RULE_TEMPLATE_PATHS[0]);
        fs::create_dir_all(usr_tpl.parent().unwrap()).unwrap();
        fs::write(&usr_tpl, "SUBSYSTEM==\"drm\", KERNEL==\"card0\", TAG-=\"seat\"\n").unwrap();

        // Simulate an old .disabled fallback file
        let disabled = root_path(&root, &format!("{UDEV_RULE_PATH}.disabled"));
        fs::create_dir_all(disabled.parent().unwrap()).unwrap();
        fs::write(&disabled, "old").unwrap();

        // Before permanent install: units & binaries are present, udev rule is NOT active
        let before = probe_fs_in(&root);
        assert!(before.units_installed);
        assert!(before.binaries_installed);
        assert!(!before.udev_permanent);

        // Run permanent install
        install_system_files_in(&root, &root.join("usr/bin"), None).unwrap();

        // Verify: udev rule copied from /usr/share template, .disabled removed, config created
        assert!(!disabled.exists());
        assert_eq!(
            fs::read_to_string(root_path(&root, UDEV_RULE_PATH)).unwrap(),
            "SUBSYSTEM==\"drm\", KERNEL==\"card0\", TAG-=\"seat\"\n"
        );
        assert!(root_path(&root, SYSTEM_CONFIG_PATH).exists());

        // Verify: did NOT shadow /usr binaries or /usr/lib/systemd units
        assert!(!root_path(&root, BIN_DIR).join("vmon-presenter").exists());
        assert!(!root_path(&root, PRESENTER_UNIT_PATH).exists());
        assert!(!root_path(&root, FALLBACK_SCRIPT_PATH).exists());

        let after = probe_fs_in(&root);
        assert!(after.units_installed);
        assert!(after.binaries_installed);
        assert!(after.udev_permanent);
        assert!(after.system_config_installed);

        // Uninstall removes /etc/udev/rules.d/99-vmon-seat.rules but preserves RPM-owned /usr files
        uninstall_system_files_in(&root);
        assert!(!root_path(&root, UDEV_RULE_PATH).exists());
        assert!(root_path(&root, SYSTEM_PRESENTER_UNIT_PATH).exists());
        assert!(root_path(&root, UDEV_RULE_TEMPLATE_PATHS[0]).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_layout_install_populates_usr_local_and_etc() {
        let root = make_sandbox("src");
        let bin_src = root.join("build/release");
        fs::create_dir_all(&bin_src).unwrap();
        for b in ["vmon-presenter", "vmonctl", "vmon-gui"] {
            fs::write(bin_src.join(b), "bin").unwrap();
        }

        install_system_files_in(&root, &bin_src, None).unwrap();

        assert!(root_path(&root, BIN_DIR).join("vmon-presenter").exists());
        assert!(root_path(&root, BIN_DIR).join("vmonctl").exists());
        assert!(root_path(&root, PRESENTER_UNIT_PATH).exists());
        assert!(root_path(&root, FALLBACK_UNIT_PATH).exists());
        assert!(root_path(&root, FALLBACK_SCRIPT_PATH).exists());
        assert!(root_path(&root, UDEV_RULE_TEMPLATE_PATHS[1]).exists());
        assert!(root_path(&root, UDEV_RULE_PATH).exists());
        assert!(root_path(&root, SYSTEM_CONFIG_PATH).exists());

        let probe = probe_fs_in(&root);
        assert!(probe.units_installed);
        assert!(probe.binaries_installed);
        assert!(probe.udev_permanent);
        assert!(probe.system_config_installed);

        uninstall_system_files_in(&root);
        assert!(!root_path(&root, PRESENTER_UNIT_PATH).exists());
        assert!(!root_path(&root, UDEV_RULE_PATH).exists());

        let _ = fs::remove_dir_all(&root);
    }
}
