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
pub const FALLBACK_SCRIPT_PATH: &str = "/usr/local/libexec/vmon-fallback.sh";
pub const UDEV_RULE_PATH: &str = "/etc/udev/rules.d/99-vmon-seat.rules";
pub const RAM_UDEV_RULE_PATH: &str = "/run/udev/rules.d/99-vmon-seat.rules";
pub const SYSTEM_CONFIG_PATH: &str = "/etc/vmon/config.toml";
pub const BIN_DIR: &str = "/usr/local/bin";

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

impl InstallationStatus {
    pub fn probe() -> Self {
        let units_installed =
            Path::new(PRESENTER_UNIT_PATH).exists() && Path::new(FALLBACK_UNIT_PATH).exists();
        let udev_permanent = Path::new(UDEV_RULE_PATH).exists();
        let udev_ram_only = Path::new(RAM_UDEV_RULE_PATH).exists();
        let binaries_installed = Path::new(BIN_DIR).join("vmon-presenter").exists()
            && Path::new(BIN_DIR).join("vmonctl").exists();
        let system_config_installed = Path::new(SYSTEM_CONFIG_PATH).exists();
        let hermes_module_loaded = Path::new("/sys/module/hermes_kms").exists();
        let hermes_module_installed = Command::new("/usr/sbin/modinfo")
            .arg("hermes_kms")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let unit_file_state =
            get_unit_file_state(PROD_UNIT).unwrap_or_else(|_| "not-installed".to_string());

        Self {
            units_installed,
            udev_permanent,
            udev_ram_only,
            binaries_installed,
            system_config_installed,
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

/// Install binaries (from `bin_source_dir`), `/etc/vmon/config.toml` (if missing or `source_config`
/// provided), systemd units, emergency fallback script, and udev seat isolation rule.
/// Then reloads systemd via D-Bus. Must be run as root.
pub fn install_system_files(
    bin_source_dir: &Path,
    source_config: Option<&Path>,
    enable_on_boot: bool,
) -> Result<String> {
    if !is_root() {
        bail!("root privileges required to install system files");
    }

    // 1. Install binaries from bin_source_dir into /usr/local/bin
    fs::create_dir_all(BIN_DIR).context("create /usr/local/bin")?;
    for bin_name in ["vmon-presenter", "vmonctl", "vmon-gui"] {
        let src = bin_source_dir.join(bin_name);
        if src.exists() {
            let dst = Path::new(BIN_DIR).join(bin_name);
            if src != dst {
                fs::copy(&src, &dst)
                    .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
                fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
            }
        }
    }

    // 2. Install /etc/vmon/config.toml (preserve existing unless copying user's active config)
    let sys_cfg = Path::new(SYSTEM_CONFIG_PATH);
    if let Some(parent) = sys_cfg.parent() {
        fs::create_dir_all(parent).context("create /etc/vmon")?;
    }
    if let Some(src_cfg) = source_config {
        if src_cfg.exists() && src_cfg != sys_cfg {
            fs::copy(src_cfg, sys_cfg)
                .with_context(|| format!("copy {} -> {}", src_cfg.display(), sys_cfg.display()))?;
        }
    } else if !sys_cfg.exists() {
        fs::write(sys_cfg, DEFAULT_CONFIG_SRC).context("write /etc/vmon/config.toml")?;
    }
    fs::set_permissions(sys_cfg, fs::Permissions::from_mode(0o644))?;

    // 3. Install fallback script
    let fb_script = Path::new(FALLBACK_SCRIPT_PATH);
    if let Some(parent) = fb_script.parent() {
        fs::create_dir_all(parent).context("create /usr/local/libexec")?;
    }
    fs::write(fb_script, FALLBACK_SCRIPT_SRC).context("write vmon-fallback.sh")?;
    fs::set_permissions(fb_script, fs::Permissions::from_mode(0o755))?;

    // 4. Install systemd units
    fs::write(PRESENTER_UNIT_PATH, PRESENTER_SERVICE_SRC)
        .context("write vmon-presenter.service")?;
    fs::set_permissions(PRESENTER_UNIT_PATH, fs::Permissions::from_mode(0o644))?;
    fs::write(FALLBACK_UNIT_PATH, FALLBACK_SERVICE_SRC)
        .context("write vmon-fallback.service")?;
    fs::set_permissions(FALLBACK_UNIT_PATH, fs::Permissions::from_mode(0o644))?;

    // 5. Install permanent udev rule (and clear any prior .disabled fallback file)
    if let Some(parent) = Path::new(UDEV_RULE_PATH).parent() {
        fs::create_dir_all(parent).context("create /etc/udev/rules.d")?;
    }
    let _ = fs::remove_file(format!("{UDEV_RULE_PATH}.disabled"));
    fs::write(UDEV_RULE_PATH, UDEV_RULE_SRC).context("write 99-vmon-seat.rules")?;
    fs::set_permissions(UDEV_RULE_PATH, fs::Permissions::from_mode(0o644))?;

    // 6. Install Hermes-KMS kernel module via DKMS if not already installed in /lib/modules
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

    // 7. Reload systemd via D-Bus and optionally enable on boot
    let _ = reload_daemon();
    if enable_on_boot {
        let _ = enable_unit(PROD_UNIT);
    }

    if mod_installed {
        Ok("Installed binaries, Hermes-KMS DKMS module, systemd units, udev rule, and reloaded systemd. Reboot to activate."
            .to_string())
    } else {
        Ok("Installed binaries, systemd units, and udev rule. Hermes-KMS module still needs `sudo make install-dkms` before rebooting."
            .to_string())
    }
}

/// Remove installed systemd units, fallback script, and udev seat rule, and reload systemd.
/// Must be run as root.
pub fn uninstall_system_files() -> Result<String> {
    if !is_root() {
        bail!("root privileges required to uninstall system files");
    }

    let _ = disable_unit(PROD_UNIT);
    for path in [
        PRESENTER_UNIT_PATH,
        FALLBACK_UNIT_PATH,
        FALLBACK_SCRIPT_PATH,
        UDEV_RULE_PATH,
        RAM_UDEV_RULE_PATH,
    ] {
        let p = Path::new(path);
        if p.exists() {
            let _ = fs::remove_file(p);
        }
    }
    let _ = reload_daemon();
    Ok("Removed systemd units, fallback script, and udev seat rule, and reloaded systemd."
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

    // 2. Write RAM-only udev rule in /run/udev/rules.d/
    if let Some(parent) = Path::new(RAM_UDEV_RULE_PATH).parent() {
        fs::create_dir_all(parent).context("create /run/udev/rules.d")?;
    }
    fs::write(RAM_UDEV_RULE_PATH, UDEV_RULE_SRC).context("write RAM udev rule")?;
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
