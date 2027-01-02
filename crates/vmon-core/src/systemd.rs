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
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use zbus::blocking::Connection;
use zbus::proxy::MethodFlags;
use zbus::zvariant::OwnedObjectPath;

use crate::config::VmonConfig;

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
pub const GDM_SEAT0_CONFIG_DIR: &str = "/var/lib/gdm/seat0/config";
pub const GDM_LEGACY_CONFIG_DIR: &str = "/var/lib/gdm/.config";
pub const GDM_CONFIG_DIRS: &[&str] = &[GDM_SEAT0_CONFIG_DIR, GDM_LEGACY_CONFIG_DIR];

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

/// Replace the `KERNEL=="cardN"` template line with one rule line per validated target card name
/// (e.g. `["card0", "card1"]`). Non-`^card[0-9]+$` entries are rejected to prevent udev injection.
pub fn render_udev_rules_for_cards(template: &str, card_names: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for c in card_names {
        let trimmed = c.trim();
        if crate::config::is_valid_card_name(trimmed) && !unique.contains(&trimmed) {
            unique.push(trimmed);
        }
    }
    if unique.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() * unique.len());
    for line in template.lines() {
        if let Some(pos) = line.find("KERNEL==\"card") {
            let after = &line[pos + "KERNEL==\"card".len()..];
            if let Some(end_quote) = after.find('"') {
                let prefix = &line[..pos];
                let suffix = &after[end_quote + 1..];
                for card_name in &unique {
                    out.push_str(prefix);
                    out.push_str("KERNEL==\"");
                    out.push_str(card_name);
                    out.push('"');
                    out.push_str(suffix);
                    out.push('\n');
                }
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Determine the deduplicated, sorted list of physical DRM card basenames (e.g. `["card1"]` or
/// `["card0", "card1"]`) from config or sysfs. Skips `hermes-kms` virtual DRM cards and
/// `Writeback-*` pseudo-connectors.
pub fn detect_physical_card_names(config_path: Option<&Path>) -> Vec<String> {
    detect_physical_card_names_in(config_path, Path::new("/sys/class/drm"))
}

fn detect_physical_card_names_in(config_path: Option<&Path>, drm_root: &Path) -> Vec<String> {
    let mut cards: Vec<String> = Vec::new();
    let mut needs_auto = false;

    if let Some(path) = config_path {
        if let Ok(cfg) = VmonConfig::from_file(path) {
            for disp in &cfg.displays {
                let c = disp.card.trim();
                if c == "auto" || c.is_empty() {
                    needs_auto = true;
                } else if let Some(base) = crate::config::card_basename(c) {
                    if !cards.iter().any(|existing| existing == base) {
                        cards.push(base.to_string());
                    }
                }
            }
        } else {
            needs_auto = true;
        }
    } else {
        needs_auto = true;
    }

    if needs_auto {
        if let Some(auto_card) = find_first_connected_physical_card_in(drm_root) {
            if !cards.iter().any(|existing| existing == &auto_card) {
                cards.push(auto_card);
            }
        }
    }

    cards.sort();
    cards.dedup();
    cards
}

fn find_first_connected_physical_card_in(drm_root: &Path) -> Option<String> {
    crate::drm_probe::enumerate_physical_gpus_in(drm_root, false)
        .into_iter()
        .find(|gpu| gpu.connectors.iter().any(|c| c.connected))
        .map(|gpu| gpu.card_name)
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
            && self.system_config_installed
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
        if let Ok(state) = query_unit_with_conn(&conn, unit) {
            if state.active_state == "active" || state.active_state == "activating" {
                return Ok(state);
            }
        }
    }
    if let Ok(state) = query_unit_with_conn(&conn, PROD_UNIT) {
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

/// Query the live systemd state for a specific unit name.
pub fn query_unit(unit_name: &str) -> Result<ServiceState> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    query_unit_with_conn(&conn, unit_name)
}

pub fn get_unit_file_state(unit_name: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    get_unit_file_state_with_conn(&conn, unit_name)
}

fn get_unit_file_state_with_conn(conn: &Connection, unit_name: &str) -> Result<String> {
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

fn query_unit_with_conn(conn: &Connection, unit_name: &str) -> Result<ServiceState> {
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

    let unit_file_state =
        get_unit_file_state_with_conn(conn, unit_name).unwrap_or_else(|_| "transient".to_string());

    Ok(ServiceState {
        unit_name: unit_name.to_string(),
        active_state,
        sub_state,
        unit_file_state,
    })
}

/// Poll `unit_name` until its `ActiveState` matches one of `desired_states` or `timeout` elapses.
pub fn wait_for_unit_state(
    unit_name: &str,
    desired_states: &[&str],
    timeout: Duration,
) -> Result<ServiceState> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let deadline = Instant::now() + timeout;
    let mut last_state;
    loop {
        match query_unit_with_conn(&conn, unit_name) {
            Ok(state) => {
                if desired_states.contains(&state.active_state.as_str()) {
                    return Ok(state);
                }
                last_state = state.active_state;
            }
            Err(_) if desired_states.contains(&"inactive") => {
                return Ok(ServiceState {
                    unit_name: unit_name.to_string(),
                    active_state: "inactive".to_string(),
                    sub_state: "dead".to_string(),
                    unit_file_state: "not-loaded".to_string(),
                });
            }
            Err(e) => {
                last_state = format!("error: {e}");
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for {unit_name} to reach {:?} (last state: {last_state})",
                desired_states
            );
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Call StartUnit / StopUnit / RestartUnit on systemd over D-Bus with Polkit
/// interactive authorization enabled (prompts for password only when required).
///
/// NOTE: This method is asynchronous — it returns as soon as systemd queues the job.
/// Callers that depend on the unit having settled should call `wait_for_unit_state`.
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

type UnitFileChanges = Vec<(String, String, String)>;

/// Equivalent of `systemctl enable <unit>` over pure D-Bus with Polkit interactive auth.
pub fn enable_unit(unit_name: &str) -> Result<String> {
    let conn = Connection::system().context("connect to system D-Bus")?;
    let proxy = zbus::blocking::Proxy::new(&conn, SYSTEMD_DEST, SYSTEMD_PATH, MANAGER_IFACE)?;
    let files = vec![unit_name];
    let _: Option<(bool, UnitFileChanges)> = proxy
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
    let _: Option<UnitFileChanges> = proxy
        .call_with_flags(
            "DisableUnitFiles",
            MethodFlags::AllowInteractiveAuth.into(),
            &(files, false),
        )
        .with_context(|| format!("DisableUnitFiles({unit_name}) failed"))?;
    let _ = reload_daemon();
    Ok(format!("Disabled {unit_name} from starting on boot."))
}

/// Parse any active `KERNEL=="cardN"` card names from `/etc/udev/rules.d/99-vmon-seat.rules`
/// or `/run/udev/rules.d/99-vmon-seat.rules`.
pub fn read_isolated_cards_from_udev_rules() -> Vec<String> {
    let mut cards = Vec::new();
    for path in [UDEV_RULE_PATH, RAM_UDEV_RULE_PATH] {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(pos) = trimmed.find("KERNEL==\"card") {
                let rest = &trimmed[pos + "KERNEL==\"".len()..];
                if let Some(end) = rest.find('"') {
                    let cand = &rest[..end];
                    if crate::config::is_valid_card_name(cand)
                        && !cards.iter().any(|c| c == cand)
                    {
                        cards.push(cand.to_string());
                    }
                }
            }
        }
    }
    cards.sort();
    cards
}

/// Core filesystem installation logic parameterized by `root` for sandboxed testing.
fn install_system_files_in(
    root: &Path,
    bin_source_dir: &Path,
    source_config: Option<&Path>,
) -> Result<()> {
    let usr_packaged = is_usr_packaged_in(root);

    if !usr_packaged {
        // 1. Install binaries atomically (temp file + rename avoids ETXTBSY on running binaries)
        let bin_dir = root_path(root, BIN_DIR);
        fs::create_dir_all(&bin_dir).context("create /usr/local/bin")?;
        for bin_name in ["vmon-presenter", "vmonctl", "vmon-gui"] {
            let src = bin_source_dir.join(bin_name);
            if !src.exists() {
                bail!("required binary not found: {}", src.display());
            }
            let dst = bin_dir.join(bin_name);
            if src != dst {
                let tmp = bin_dir.join(format!(".{bin_name}.tmp.{}", std::process::id()));
                let res = (|| -> Result<()> {
                    fs::copy(&src, &tmp).with_context(|| {
                        format!("copy {} -> {}", src.display(), tmp.display())
                    })?;
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
                    fs::rename(&tmp, &dst).with_context(|| {
                        format!("rename {} -> {}", tmp.display(), dst.display())
                    })?;
                    Ok(())
                })();
                if let Err(err) = res {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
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
        if !src_cfg.exists() {
            bail!("source config file not found: {}", src_cfg.display());
        }
        VmonConfig::from_file(src_cfg)
            .with_context(|| format!("source config file {} is invalid", src_cfg.display()))?;
        if src_cfg != sys_cfg {
            let content = fs::read(src_cfg)
                .with_context(|| format!("read {}", src_cfg.display()))?;
            write_atomic_file_mode(&sys_cfg, &content, 0o644)?;
        }
    } else if !sys_cfg.exists() {
        write_atomic_file_mode(&sys_cfg, DEFAULT_CONFIG_SRC.as_bytes(), 0o644)
            .context("write /etc/vmon/config.toml")?;
    }
    fs::set_permissions(&sys_cfg, fs::Permissions::from_mode(0o644))?;

    // Install permanent udev rule from /usr/share (or /usr/local/share) template
    let udev_rule = root_path(root, UDEV_RULE_PATH);
    if let Some(parent) = udev_rule.parent() {
        fs::create_dir_all(parent).context("create /etc/udev/rules.d")?;
    }
    let _ = fs::remove_file(root_path(root, &format!("{UDEV_RULE_PATH}.disabled")));
    let mut udev_content = load_udev_rule_template_in(root);
    if root == Path::new("/") {
        let cards = detect_physical_card_names(Some(&sys_cfg));
        if !cards.is_empty() {
            udev_content = render_udev_rules_for_cards(&udev_content, &cards);
        }
    }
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

    let udev_status = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status()
        .context("run udevadm control --reload-rules")?;
    if !udev_status.success() {
        bail!("udevadm control --reload-rules exited with {udev_status}");
    }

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
    reload_daemon().context("reload systemd manager after installing units")?;
    if enable_on_boot {
        enable_unit(PROD_UNIT).context("enable vmon-presenter.service on boot")?;
    }

    if mod_installed {
        Ok("Installed permanent udev rule, systemd integration, and verified Hermes-KMS DKMS module. Reboot to activate."
            .to_string())
    } else {
        Ok("Installed permanent udev rule and systemd integration. Hermes-KMS module still needs DKMS installation before rebooting."
            .to_string())
    }
}

/// Status of the GDM-only `monitors.xml` configuration (scoped strictly to GDM;
/// ignored by user sessions, KDE/SDDM, Sway, Hyprland, and other desktops).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GdmMonitorsStatus {
    pub available: bool,
    pub synced: bool,
    pub target_path: Option<PathBuf>,
}

/// Return the current user's GNOME/Mutter `monitors.xml` path
/// (`$XDG_CONFIG_HOME/monitors.xml` when absolute, else `~/.config/monitors.xml`).
pub fn user_monitors_xml_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Some(p.join("monitors.xml"));
        }
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".config/monitors.xml"))
}

fn resolve_gdm_monitors_target_in(root: &Path) -> Option<PathBuf> {
    for dir in GDM_CONFIG_DIRS {
        let p = root_path(root, dir);
        if p.is_dir() {
            return Some(p.join("monitors.xml"));
        }
    }
    None
}

/// Probe whether a GDM config directory exists and whether `monitors.xml` is installed there.
pub fn gdm_monitors_status() -> GdmMonitorsStatus {
    gdm_monitors_status_in(Path::new("/"))
}

fn gdm_monitors_status_in(root: &Path) -> GdmMonitorsStatus {
    match resolve_gdm_monitors_target_in(root) {
        Some(target_path) => GdmMonitorsStatus {
            available: true,
            synced: target_path.exists(),
            target_path: Some(target_path),
        },
        None => GdmMonitorsStatus {
            available: false,
            synced: false,
            target_path: None,
        },
    }
}

fn sync_gdm_monitors_xml_in(root: &Path, source_xml: &Path, apply_chown: bool) -> Result<PathBuf> {
    let meta = fs::metadata(source_xml)
        .with_context(|| format!("failed to access source monitors.xml: {}", source_xml.display()))?;
    if !meta.is_file() {
        bail!("source monitors.xml is not a regular file: {}", source_xml.display());
    }
    let content = fs::read_to_string(source_xml)
        .with_context(|| format!("failed to read source monitors.xml: {}", source_xml.display()))?;
    if !content.contains("<monitors") {
        bail!(
            "source file does not appear to be a valid Mutter monitors.xml: {}",
            source_xml.display()
        );
    }

    let target_path = resolve_gdm_monitors_target_in(root).ok_or_else(|| {
        anyhow::anyhow!(
            "no GDM config directory found (checked {})",
            GDM_CONFIG_DIRS.join(", ")
        )
    })?;
    let target_dir = target_path
        .parent()
        .context("GDM monitors.xml target path has no parent directory")?;

    // Preserve the exact owner/group of the GDM config directory (on GNOME 49+/51,
    // /var/lib/gdm/seat0/config is owned by the dynamic greeter UID, not static `gdm`).
    use std::os::unix::fs::MetadataExt;
    let dir_meta = fs::metadata(target_dir)
        .with_context(|| format!("failed to stat {}", target_dir.display()))?;
    let (dir_uid, dir_gid) = (dir_meta.uid(), dir_meta.gid());

    let tmp_path = target_dir.join(format!(".monitors.xml.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        use std::io::Write;
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("create temp file {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("write temp file {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("sync temp file {}", tmp_path.display()))?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("chmod temp file {}", tmp_path.display()))?;
        if apply_chown {
            if let Ok(cpath) = std::ffi::CString::new(tmp_path.to_string_lossy().as_bytes()) {
                let rc = unsafe { libc::chown(cpath.as_ptr(), dir_uid, dir_gid) };
                if rc != 0 {
                    return Err(anyhow::Error::from(std::io::Error::last_os_error()).context(
                        format!("chown {} to {dir_uid}:{dir_gid}", tmp_path.display()),
                    ));
                }
            }
        }
        fs::rename(&tmp_path, &target_path).with_context(|| {
            format!(
                "rename {} -> {}",
                tmp_path.display(),
                target_path.display()
            )
        })?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(target_path)
}

fn remove_gdm_monitors_xml_in(root: &Path) -> Result<Option<PathBuf>> {
    let Some(target_path) = resolve_gdm_monitors_target_in(root) else {
        return Ok(None);
    };
    match fs::remove_file(&target_path) {
        Ok(()) => Ok(Some(target_path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::from(e)
            .context(format!("remove {}", target_path.display()))),
    }
}

/// Copy `source_xml` (usually `~/.config/monitors.xml`) into GDM's per-seat config directory
/// (`/var/lib/gdm/seat0/config/monitors.xml` on GNOME 49+/51, falling back to
/// `/var/lib/gdm/.config/monitors.xml` on older GDM). Preserves directory ownership and runs
/// `restorecon` when available so SELinux contexts stay valid. Must be run as root.
pub fn sync_gdm_monitors_xml(source_xml: &Path) -> Result<String> {
    if !is_root() {
        bail!("root privileges required to update GDM monitors.xml");
    }
    let target = sync_gdm_monitors_xml_in(Path::new("/"), source_xml, true)?;
    if Path::new("/usr/sbin/restorecon").exists() {
        let _ = Command::new("/usr/sbin/restorecon")
            .arg("-F")
            .arg(&target)
            .status();
    }
    Ok(format!(
        "Synced GDM display layout to {}.",
        target.display()
    ))
}

/// Atomically write `content` to `target_path` with permissions `mode`.
fn write_atomic_file_mode(target_path: &Path, content: &[u8], mode: u32) -> Result<()> {
    let target_dir = target_path
        .parent()
        .context("target path has no parent directory")?;
    fs::create_dir_all(target_dir)
        .with_context(|| format!("create {}", target_dir.display()))?;
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = target_dir.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        use std::io::Write;
        let mut f = fs::File::create(&tmp_path)
            .with_context(|| format!("create temp file {}", tmp_path.display()))?;
        f.write_all(content)
            .with_context(|| format!("write temp file {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("sync temp file {}", tmp_path.display()))?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod temp file {}", tmp_path.display()))?;
        fs::rename(&tmp_path, target_path).with_context(|| {
            format!(
                "rename {} -> {}",
                tmp_path.display(),
                target_path.display()
            )
        })?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Atomically copy a validated TOML config file into `/etc/vmon/config.toml` (under `root`).
fn sync_system_config_in(root: &Path, source_cfg: &Path) -> Result<PathBuf> {
    let meta = fs::metadata(source_cfg).with_context(|| {
        format!(
            "failed to access source config file: {}",
            source_cfg.display()
        )
    })?;
    if !meta.is_file() {
        bail!(
            "source config path is not a regular file: {}",
            source_cfg.display()
        );
    }
    // Validate the config parses cleanly and passes all bounds/overlap checks before writing.
    VmonConfig::from_file(source_cfg).with_context(|| {
        format!("source config file {} is invalid", source_cfg.display())
    })?;
    let content = fs::read_to_string(source_cfg).with_context(|| {
        format!("failed to read source config file: {}", source_cfg.display())
    })?;

    let target_path = root_path(root, SYSTEM_CONFIG_PATH);
    write_atomic_file_mode(&target_path, content.as_bytes(), 0o644)?;
    Ok(target_path)
}

/// Validate `source_cfg` and atomically install it to `/etc/vmon/config.toml` so
/// `vmon-presenter` (at boot and after reload) matches the user's configuration.
/// Runs `restorecon` when available so SELinux contexts stay valid. Must be run as root.
pub fn sync_system_config(source_cfg: &Path) -> Result<String> {
    if !is_root() {
        bail!("root privileges required to update {SYSTEM_CONFIG_PATH}");
    }
    let target = sync_system_config_in(Path::new("/"), source_cfg)?;
    if Path::new("/usr/sbin/restorecon").exists() {
        let _ = Command::new("/usr/sbin/restorecon")
            .arg("-F")
            .arg(&target)
            .status();
    }
    // Keep permanent udev seat-isolation rules aligned with the newly synced [[displays]]
    // cards (takes effect on next reboot; never triggers live unplug on the active desktop).
    let mut udev_note = String::new();
    let udev_path = Path::new(UDEV_RULE_PATH);
    if udev_path.exists() {
        let cards = detect_physical_card_names(Some(&target));
        if !cards.is_empty() {
            let content = render_udev_rules_for_cards(&load_udev_rule_template(), &cards);
            write_atomic_file_mode(udev_path, content.as_bytes(), 0o644)
                .context("update permanent udev seat-isolation rule")?;
            let status = Command::new("/usr/bin/udevadm")
                .args(["control", "--reload-rules"])
                .status()
                .context("run udevadm control --reload-rules after udev update")?;
            if !status.success() {
                bail!("udevadm control --reload-rules exited with {status}");
            }
            udev_note = format!(" Updated udev isolation rule for: {}.", cards.join(", "));
        }
    }
    Ok(format!(
        "Synced {} to {}.{udev_note}",
        source_cfg.display(),
        target.display()
    ))
}

/// Remove `monitors.xml` from GDM's config directory (leaving user sessions untouched).
/// Must be run as root.
pub fn remove_gdm_monitors_xml() -> Result<String> {
    if !is_root() {
        bail!("root privileges required to remove GDM monitors.xml");
    }
    match remove_gdm_monitors_xml_in(Path::new("/"))? {
        Some(target) => Ok(format!("Removed {}.", target.display())),
        None => Ok("No GDM monitors.xml file was installed.".to_string()),
    }
}

/// Remove installed systemd units, fallback script, and udev seat rule, and reload systemd/udev.
/// Must be run as root.
pub fn uninstall_system_files() -> Result<String> {
    if !is_root() {
        bail!("root privileges required to uninstall system files");
    }

    let mut first_err: Option<anyhow::Error> = None;
    let mut record = |res: Result<()>| {
        if let Err(err) = res {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    };

    if Path::new(PRESENTER_UNIT_PATH).exists() || Path::new(SYSTEM_PRESENTER_UNIT_PATH).exists() {
        record(disable_unit(PROD_UNIT).map(|_| ()).context("disable vmon-presenter.service"));
    }
    uninstall_system_files_in(Path::new("/"));
    record(
        Command::new("/usr/bin/udevadm")
            .args(["control", "--reload-rules"])
            .status()
            .context("run udevadm control --reload-rules")
            .and_then(|s| {
                if s.success() {
                    Ok(())
                } else {
                    bail!("udevadm control --reload-rules exited with {s}")
                }
            }),
    );
    record(reload_daemon().map(|_| ()).context("reload systemd manager"));
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok("Disabled permanent boot mode, removed udev seat rule, and reloaded systemd."
        .to_string())
}

fn rollback_ram_test(restart_dm: bool) -> Result<()> {
    let _ = control_unit(TEST_UNIT, "stop");
    let _ = wait_for_unit_state(TEST_UNIT, &["inactive", "failed"], Duration::from_secs(5));
    let _ = fs::remove_file(RAM_UDEV_RULE_PATH);
    let _ = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status();
    let _ = Command::new("/usr/bin/udevadm")
        .args(["trigger", "--subsystem-match=drm"])
        .status();
    let _ = Command::new("/usr/bin/udevadm").arg("settle").status();
    if restart_dm {
        control_unit("display-manager.service", "start")
            .context("restart display-manager.service during rollback")?;
    }
    Ok(())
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
    VmonConfig::from_file(config_path)
        .with_context(|| format!("config file {} is invalid", config_path.display()))?;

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
                    let ins_status = Command::new("/usr/sbin/insmod")
                        .arg(&ko)
                        .args(["devices=0", "session_devices=0"])
                        .status()
                        .context("run insmod for hermes_kms")?;
                    if !ins_status.success() {
                        bail!("failed to load hermes_kms via insmod ({})", ko.display());
                    }
                }
            }
        }
        if !Path::new("/sys/module/hermes_kms").exists() {
            bail!("hermes_kms kernel module is not loaded and could not be loaded automatically");
        }
    }
    if !Path::new("/sys/kernel/config/hermes-kms").exists() {
        let mount_status = Command::new("/usr/bin/mount")
            .args(["-t", "configfs", "none", "/sys/kernel/config"])
            .status()
            .context("mount configfs")?;
        if !mount_status.success() && !Path::new("/sys/kernel/config/hermes-kms").exists() {
            bail!("failed to mount configfs at /sys/kernel/config");
        }
    }

    // 2. Write RAM-only udev rule in /run/udev/rules.d/ from the installed template
    if let Some(parent) = Path::new(RAM_UDEV_RULE_PATH).parent() {
        fs::create_dir_all(parent).context("create /run/udev/rules.d")?;
    }
    let mut udev_content = load_udev_rule_template();
    let cards = detect_physical_card_names(Some(config_path));
    if !cards.is_empty() {
        udev_content = render_udev_rules_for_cards(&udev_content, &cards);
    }
    fs::write(RAM_UDEV_RULE_PATH, udev_content).context("write RAM udev rule")?;
    let reload_res = Command::new("/usr/bin/udevadm")
        .args(["control", "--reload-rules"])
        .status()
        .context("run udevadm control --reload-rules")
        .and_then(|s| {
            if s.success() {
                Ok(())
            } else {
                bail!("udevadm control --reload-rules failed with status {s}")
            }
        });
    if let Err(err) = reload_res {
        let _ = rollback_ram_test(false);
        return Err(err);
    }
    let trigger_res = Command::new("/usr/bin/udevadm")
        .args(["trigger", "--subsystem-match=drm"])
        .status()
        .context("run udevadm trigger")
        .and_then(|s| {
            if s.success() {
                Ok(())
            } else {
                bail!("udevadm trigger --subsystem-match=drm failed with status {s}")
            }
        });
    if let Err(err) = trigger_res {
        let _ = rollback_ram_test(false);
        return Err(err);
    }
    let _ = Command::new("/usr/bin/udevadm").arg("settle").status();

    // 3. Stop display-manager & kmscon consoles to release DRM master on physical card.
    if let Err(err) = control_unit("display-manager.service", "stop")
        .context("stop display-manager.service before starting RAM test")
    {
        let _ = rollback_ram_test(false);
        return Err(err);
    }
    let _ = Command::new("/usr/bin/systemctl")
        .args(["stop", "kmsconvt@*.service"])
        .status();
    if let Err(err) = wait_for_unit_state(
        "display-manager.service",
        &["inactive", "failed"],
        Duration::from_secs(10),
    )
    .context("waiting for display-manager.service to stop")
    {
        if let Err(rb_err) = rollback_ram_test(true) {
            bail!("{err:#}; rollback also failed: {rb_err:#}");
        }
        return Err(err);
    }

    // 4. Start transient vmon-presenter-test.service with Type=notify so systemd-run waits
    //    until vmon-presenter acquires DRM master, creates Hermes-KMS cards, and binds IPC.
    let _ = control_unit(TEST_UNIT, "stop");
    let _ = wait_for_unit_state(TEST_UNIT, &["inactive", "failed"], Duration::from_secs(5));
    let _ = Command::new("/usr/bin/systemctl")
        .args(["reset-failed", TEST_UNIT])
        .status();
    let mut run_cmd = Command::new("/usr/bin/systemd-run");
    run_cmd
        .arg(format!("--unit={TEST_UNIT}"))
        .arg("--description=vmon-presenter RAM test")
        .args([
            "-p",
            "Type=notify",
            "-p",
            "TimeoutStartSec=20",
            "-p",
            "Restart=on-failure",
            "-p",
            "RestartSec=1",
        ]);
    if Path::new(FALLBACK_UNIT_PATH).exists() || Path::new(SYSTEM_FALLBACK_UNIT_PATH).exists() {
        run_cmd.args(["-p", "OnFailure=vmon-fallback.service"]);
    }
    let run_status = match run_cmd
        .arg(&presenter_bin)
        .arg("--config")
        .arg(config_path)
        .status()
        .context("launch vmon-presenter-test.service")
    {
        Ok(s) => s,
        Err(err) => {
            if let Err(rb_err) = rollback_ram_test(true) {
                bail!("{err:#}; rollback also failed: {rb_err:#}");
            }
            return Err(err);
        }
    };

    let active = if run_status.success() {
        wait_for_unit_state(TEST_UNIT, &["active"], Duration::from_secs(10)).is_ok()
    } else {
        false
    };

    // Double-check the IPC socket responds before handing off to display-manager.service.
    let ipc_ready = if active {
        let sock = VmonConfig::from_file(config_path)
            .map(|c| c.socket_path)
            .unwrap_or_else(|_| crate::config::DEFAULT_SOCKET_PATH.to_string());
        let client = crate::client::VmonClient::new(sock);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if client.status().is_ok() {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    } else {
        false
    };

    if !run_status.success() || !active || !ipc_ready {
        // Automatic rollback to native display
        if let Err(err) = rollback_ram_test(true) {
            bail!("vmon-presenter-test.service failed to start, and restarting display-manager.service also failed: {err:#}");
        }
        bail!("vmon-presenter-test.service failed to start; rolled back to native display");
    }

    // 5. Restart display-manager onto the virtual monitors
    control_unit("display-manager.service", "start")
        .context("start display-manager.service after starting RAM test")?;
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

    let mut first_err: Option<anyhow::Error> = None;
    let mut record = |res: Result<()>| {
        if let Err(err) = res {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    };

    record(
        control_unit("display-manager.service", "stop")
            .map(|_| ())
            .context("stop display-manager.service"),
    );
    let _ = wait_for_unit_state(
        "display-manager.service",
        &["inactive", "failed"],
        Duration::from_secs(10),
    );
    record(
        control_unit(TEST_UNIT, "stop")
            .map(|_| ())
            .context("stop vmon-presenter-test.service"),
    );
    let _ = wait_for_unit_state(TEST_UNIT, &["inactive", "failed"], Duration::from_secs(10));
    match fs::remove_file(RAM_UDEV_RULE_PATH) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => record(Err(anyhow::Error::from(e).context("remove RAM udev rule"))),
    }
    record(
        Command::new("/usr/bin/udevadm")
            .args(["control", "--reload-rules"])
            .status()
            .context("udevadm control --reload-rules")
            .and_then(|s| {
                if s.success() {
                    Ok(())
                } else {
                    bail!("udevadm control --reload-rules exited with {s}")
                }
            }),
    );
    record(
        Command::new("/usr/bin/udevadm")
            .args(["trigger", "--subsystem-match=drm"])
            .status()
            .context("udevadm trigger --subsystem-match=drm")
            .and_then(|s| {
                if s.success() {
                    Ok(())
                } else {
                    bail!("udevadm trigger --subsystem-match=drm exited with {s}")
                }
            }),
    );
    let _ = Command::new("/usr/bin/udevadm").arg("settle").status();
    record(
        control_unit("display-manager.service", "start")
            .map(|_| ())
            .context("start display-manager.service"),
    );

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok("Stopped RAM-only test mode and restored native display.".to_string())
}

/// Spawn the current executable via `/usr/bin/pkexec /usr/bin/systemd-run --no-block --collect`
/// so the resulting transient job runs inside `system.slice` (outside the user's graphical
/// session cgroup) and survives `display-manager.service` stopping and restarting.
/// Waits for `pkexec` + `systemd-run --no-block` to exit so Polkit cancellation or launch
/// errors are reported instead of silently swallowed.
pub fn spawn_self_privileged_detached(args: &[&str]) -> Result<String> {
    let exe: PathBuf = std::env::current_exe().context("resolve current executable path")?;
    let output = Command::new("/usr/bin/pkexec")
        .args([
            "/usr/bin/systemd-run",
            "--no-block",
            "--collect",
            "--description=vmon RAM test switcher",
        ])
        .arg(&exe)
        .args(args)
        .output()
        .context("failed to launch /usr/bin/pkexec systemd-run for privilege escalation")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "privileged switch failed: {} {}",
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok("Switching display manager in system.slice…".to_string())
}

/// Invoke the current executable via `/usr/bin/pkexec` ONLY when not already root, passing `args`.
/// Used exclusively for privileged `/etc` and `/usr/local` file writes; systemd actions use
/// pure D-Bus with Polkit interactive authorization directly.
pub fn run_self_privileged(args: &[&str]) -> Result<String> {
    let exe: PathBuf = std::env::current_exe().context("resolve current executable path")?;
    let output = Command::new("/usr/bin/pkexec")
        .arg(&exe)
        .args(args)
        .output()
        .context("failed to invoke /usr/bin/pkexec for privilege escalation")?;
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

    #[test]
    fn renders_udev_rules_for_single_and_multiple_cards() {
        let tpl = "SUBSYSTEM==\"drm\", KERNEL==\"card1\", ENV{DEVTYPE}==\"drm_minor\", TAG-=\"seat\"\n";
        assert_eq!(
            render_udev_rules_for_cards(tpl, &["card0".to_string()]),
            "SUBSYSTEM==\"drm\", KERNEL==\"card0\", ENV{DEVTYPE}==\"drm_minor\", TAG-=\"seat\"\n"
        );
        assert_eq!(
            render_udev_rules_for_cards(
                tpl,
                &["card0".to_string(), "card1".to_string(), "card0".to_string()]
            ),
            "SUBSYSTEM==\"drm\", KERNEL==\"card0\", ENV{DEVTYPE}==\"drm_minor\", TAG-=\"seat\"\nSUBSYSTEM==\"drm\", KERNEL==\"card1\", ENV{DEVTYPE}==\"drm_minor\", TAG-=\"seat\"\n"
        );
        // Rejects injected udev syntax, falling back to unmodified template when no valid cards exist.
        assert_eq!(
            render_udev_rules_for_cards(tpl, &["card1\", MODE=\"0666".to_string()]),
            tpl
        );
    }

    #[test]
    fn install_rejects_missing_binary_and_missing_source_config() {
        let root = make_sandbox("missing");
        let empty_bin = root.join("empty-bin");
        fs::create_dir_all(&empty_bin).unwrap();
        let err = install_system_files_in(&root, &empty_bin, None).unwrap_err();
        assert!(err.to_string().contains("required binary not found"), "got: {err}");

        for b in ["vmon-presenter", "vmonctl", "vmon-gui"] {
            fs::write(empty_bin.join(b), "bin").unwrap();
        }
        let missing_cfg = root.join("nope.toml");
        let err = install_system_files_in(&root, &empty_bin, Some(&missing_cfg)).unwrap_err();
        assert!(err.to_string().contains("source config file not found"), "got: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gdm_monitors_sync_prefers_seat0_validates_and_removes() {
        let root = make_sandbox("gdm");

        // Absent when neither GDM config dir exists.
        assert!(!gdm_monitors_status_in(&root).available);
        let src_xml = root.join("monitors.xml");
        let valid_xml = "<monitors version=\"2\">\n  <configuration/>\n</monitors>\n";
        fs::write(&src_xml, valid_xml).unwrap();
        let err = sync_gdm_monitors_xml_in(&root, &src_xml, false).unwrap_err();
        assert!(err.to_string().contains("no GDM config directory"), "got: {err}");

        // Legacy dir is used if seat0/config is absent.
        let legacy_dir = root_path(&root, GDM_LEGACY_CONFIG_DIR);
        fs::create_dir_all(&legacy_dir).unwrap();
        assert_eq!(
            gdm_monitors_status_in(&root).target_path.unwrap(),
            legacy_dir.join("monitors.xml")
        );

        // seat0/config takes priority over legacy .config.
        let seat0_dir = root_path(&root, GDM_SEAT0_CONFIG_DIR);
        fs::create_dir_all(&seat0_dir).unwrap();
        let st_before = gdm_monitors_status_in(&root);
        assert!(st_before.available);
        assert!(!st_before.synced);
        assert_eq!(st_before.target_path.unwrap(), seat0_dir.join("monitors.xml"));

        // Rejects non-monitors.xml content.
        let bad_xml = root.join("bad.xml");
        fs::write(&bad_xml, "not xml").unwrap();
        let err = sync_gdm_monitors_xml_in(&root, &bad_xml, false).unwrap_err();
        assert!(err.to_string().contains("valid Mutter monitors.xml"), "got: {err}");

        // Copies valid file with 0644 mode and leaves legacy dir untouched.
        let installed = sync_gdm_monitors_xml_in(&root, &src_xml, false).unwrap();
        assert_eq!(installed, seat0_dir.join("monitors.xml"));
        assert_eq!(fs::read_to_string(&installed).unwrap(), valid_xml);
        assert!(!legacy_dir.join("monitors.xml").exists());
        assert_eq!(
            fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(gdm_monitors_status_in(&root).synced);

        // Remove clears installed file and returns Ok(None) on repeat.
        assert_eq!(remove_gdm_monitors_xml_in(&root).unwrap(), Some(installed));
        assert!(!gdm_monitors_status_in(&root).synced);
        assert_eq!(remove_gdm_monitors_xml_in(&root).unwrap(), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_system_config_validates_and_writes_atomically() {
        let root = make_sandbox("syscfg");
        let bad_cfg = root.join("bad.toml");
        fs::write(&bad_cfg, "not valid toml = [[[").unwrap();
        assert!(sync_system_config_in(&root, &bad_cfg).is_err());
        assert!(!root_path(&root, SYSTEM_CONFIG_PATH).exists());

        let good_cfg = root.join("good.toml");
        fs::write(&good_cfg, DEFAULT_CONFIG_SRC).unwrap();
        let installed = sync_system_config_in(&root, &good_cfg).unwrap();
        assert_eq!(installed, root_path(&root, SYSTEM_CONFIG_PATH));
        assert_eq!(fs::read_to_string(&installed).unwrap(), DEFAULT_CONFIG_SRC);
        assert_eq!(
            fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_physical_cards_resolves_auto_alongside_explicit_cards_and_skips_writeback() {
        let root = make_sandbox("detect-cards");
        let drm = root.join("drm");
        fs::create_dir_all(drm.join("card0/device")).unwrap();
        fs::write(drm.join("card0/device/uevent"), "DRIVER=hermes-kms\n").unwrap();
        fs::create_dir_all(drm.join("card0/card0-DP-1")).unwrap();
        fs::write(drm.join("card0/card0-DP-1/status"), "connected\n").unwrap();

        fs::create_dir_all(drm.join("card1/device")).unwrap();
        fs::write(drm.join("card1/device/uevent"), "DRIVER=i915\n").unwrap();
        fs::create_dir_all(drm.join("card1/card1-Writeback-1")).unwrap();
        fs::write(drm.join("card1/card1-Writeback-1/status"), "connected\n").unwrap();

        fs::create_dir_all(drm.join("card2/device")).unwrap();
        fs::write(drm.join("card2/device/uevent"), "DRIVER=amdgpu\n").unwrap();
        fs::create_dir_all(drm.join("card2/card2-DP-1")).unwrap();
        fs::write(drm.join("card2/card2-DP-1/status"), "connected\n").unwrap();

        let cfg_path = root.join("mixed.toml");
        fs::write(
            &cfg_path,
            r#"
[[displays]]
id = "explicit"
card = "/dev/dri/card3"
connector = "HDMI-A-1"
[displays.virtual_driver]
configfs_group = "vmon-a"
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0

[[displays]]
id = "auto-one"
card = "auto"
connector = "auto"
[displays.virtual_driver]
configfs_group = "vmon-b"
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#,
        )
        .unwrap();

        let cards = detect_physical_card_names_in(Some(&cfg_path), &drm);
        assert_eq!(cards, vec!["card2".to_string(), "card3".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }
}
