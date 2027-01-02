use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use vmon_core::client::VmonClient;
use vmon_core::config::{VmonConfig, DEFAULT_SOCKET_PATH, MAX_VIRTUAL_OUTPUTS};
use vmon_core::ipc::{LayoutSummary, SplitDirection};
use vmon_core::layout::parse_monitor_spec;
use vmon_core::systemd;

#[derive(Debug, Parser)]
#[command(
    name = "vmonctl",
    version,
    about = "Control CLI for Wayland Virtual Monitors (vmon-presenter)"
)]
struct Cli {
    /// Path to vmon-presenter Unix socket
    #[arg(short, long, default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSplitDir {
    /// Split horizontally into top and bottom monitors
    Horizontal,
    /// Split vertically into left and right monitors
    Vertical,
}

impl From<CliSplitDir> for SplitDirection {
    fn from(v: CliSplitDir) -> Self {
        match v {
            CliSplitDir::Horizontal => SplitDirection::Horizontal,
            CliSplitDir::Vertical => SplitDirection::Vertical,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ServiceAction {
    Status,
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
    DaemonReload,
}

#[derive(Debug, Subcommand)]
enum SystemCommand {
    /// Show installation status of systemd units, udev rules, binaries, config, and Hermes-KMS
    Status,
    /// Install permanent systemd units, udev rule, binaries, and config
    Install {
        /// Also enable vmon-presenter.service on boot when installing
        #[arg(long)]
        enable: bool,
        /// Source config.toml path to install to /etc/vmon/config.toml (defaults to active user/system config)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Disable and remove permanent systemd units, fallback script, and udev seat rule
    Uninstall,
    /// Start non-persistent RAM-only test mode (/run/udev/rules.d)
    TestStart {
        /// Config file path to run vmon-presenter-test.service with (defaults to active user/system config)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Stop RAM-only test mode and restore the native display
    TestStop,
    /// Validate and atomically copy user config to /etc/vmon/config.toml and reload daemon
    SyncConfig {
        /// Source config.toml path (defaults to ~/.config/vmon/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Internal flag used during self-invocation to avoid reloading twice
        #[arg(long, hide = true)]
        no_reload: bool,
    },
    /// Copy user GNOME/Mutter monitors.xml to GDM login screen configuration
    SyncGdmMonitors {
        /// Source monitors.xml path (defaults to ~/.config/monitors.xml)
        #[arg(long)]
        monitors_xml: Option<PathBuf>,
    },
    /// Remove monitors.xml from GDM login screen configuration
    ClearGdmMonitors,
}

fn parse_split_ratio(s: &str) -> Result<f32, String> {
    let v: f32 = s
        .parse()
        .map_err(|_| format!("invalid ratio '{s}': expected a number in 0.1..=0.9"))?;
    if !v.is_finite() || !(0.1..=0.9).contains(&v) {
        return Err(format!(
            "split ratio must be a finite number in 0.1..=0.9 (got {v})"
        ));
    }
    Ok(v)
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show physical displays, active layouts, and virtual output status
    Status,
    /// List configured virtual monitor layouts for a connector
    List {
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short, long)]
        display: Option<String>,
    },
    /// Hot-switch to another configured layout on a connector without restarting your desktop
    Layout {
        /// Name of the layout profile
        name: String,
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short, long)]
        display: Option<String>,
    },
    /// Dynamically split an active virtual monitor on the fly
    Split {
        /// Monitor name (e.g. "left") or output index (e.g. "0")
        target: String,
        /// Split axis: horizontal (top/bottom) or vertical (left/right)
        direction: CliSplitDir,
        /// Split ratio for the first half (0.1..=0.9, default 0.5)
        #[arg(short, long, value_parser = parse_split_ratio)]
        ratio: Option<f32>,
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short = 'D', long)]
        display: Option<String>,
    },
    /// Apply an ad-hoc geometry on the fly (e.g. `vmonctl apply 880x720+0+0 2560x1440+880+0`)
    Apply {
        /// Monitor specs in `[name=]WxH+X+Y` format
        #[arg(required = true)]
        specs: Vec<String>,
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short, long)]
        display: Option<String>,
    },
    /// Reload config.toml layouts without restarting vmon-presenter
    Reload,
    /// Manage the systemd daemon directly over D-Bus (prompts via Polkit only when required)
    Service {
        action: ServiceAction,
        /// Optional explicit systemd unit name (auto-detects active unit by default)
        #[arg(short, long)]
        unit: Option<String>,
    },
    /// Install or uninstall permanent systemd units, udev rule, binaries, and config
    System {
        #[command(subcommand)]
        action: SystemCommand,
    },
    /// Gracefully stop vmon-presenter
    Shutdown,
}

fn load_user_config_if_present() -> Option<(PathBuf, VmonConfig)> {
    let path = VmonConfig::user_config_path()?;
    if !path.exists() {
        return None;
    }
    match VmonConfig::from_file(&path) {
        Ok(cfg) => Some((path, cfg)),
        Err(err) => {
            eprintln!("Warning: ignoring invalid user config {}: {err}", path.display());
            None
        }
    }
}

fn try_reload_daemon(client: &VmonClient) {
    match client.reload_config() {
        Ok(msg) => println!("{msg}"),
        Err(err) => eprintln!("Note: could not reload running daemon: {err}"),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let client = VmonClient::new(&cli.socket);

    match cli.command {
        Commands::Status => {
            let st = client.status()?;
            for (i, d) in st.displays.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                let mut flags = Vec::new();
                if d.passthrough {
                    flags.push("1:1 passthrough");
                }
                if d.cpu_fallback_active {
                    flags.push("CPU fallback active");
                }
                let flag_str = if flags.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", flags.join(", "))
                };
                println!(
                    "Display:    {}  ({} / {}) {}x{}@{}Hz{flag_str}",
                    d.id,
                    d.physical_card,
                    d.physical_connector,
                    d.physical_width,
                    d.physical_height,
                    d.physical_refresh_hz
                );
                println!(
                    "Virtual:    {} (capture: {})",
                    d.hermes_card, d.hermes_render_node
                );
                println!("Layout:     {}", d.active_layout);
                println!("Presents:   {}", d.presents_total);
                if d.max_outputs > 0 {
                    println!("Outputs ({}/{}):", d.outputs.len(), d.max_outputs);
                } else {
                    println!("Outputs:");
                }
                for o in &d.outputs {
                    println!(
                        "  [{}] {:<12} {}x{}+{}+{}  frames={}  cursor={}",
                        o.index,
                        o.name,
                        o.rect.width,
                        o.rect.height,
                        o.rect.x,
                        o.rect.y,
                        o.active_frames,
                        if o.cursor_visible { "visible" } else { "hidden" }
                    );
                }
            }
        }
        Commands::List { display } => {
            let (active, daemon_layouts) = client.list_layouts_for(display.as_deref())?;
            let user_cfg = load_user_config_if_present();
            let (phys_w, phys_h, target_disp_id) = match client.status() {
                Ok(st) => {
                    let matched = display
                        .as_deref()
                        .and_then(|sel| {
                            st.displays
                                .iter()
                                .find(|d| d.id == sel || d.physical_connector == sel)
                        })
                        .or_else(|| st.displays.first());
                    matched
                        .map(|d| (d.physical_width, d.physical_height, Some(d.id.clone())))
                        .unwrap_or((0, 0, display.clone()))
                }
                Err(_) => (0, 0, display.clone()),
            };

            let daemon_map: BTreeMap<&str, &LayoutSummary> = daemon_layouts
                .iter()
                .map(|l| (l.name.as_str(), l))
                .collect();

            if let Some(ref did) = target_disp_id {
                println!("Display: {did}");
            }
            println!("Active layout: {active}\n");
            let mut seen = HashSet::new();
            let mut out_of_sync = false;

            if let Some((_, ref ucfg)) = user_cfg {
                let udisp = target_disp_id
                    .as_deref()
                    .and_then(|sel| ucfg.find_display_index(sel).ok())
                    .map(|idx| &ucfg.displays[idx])
                    .or_else(|| {
                        if ucfg.displays.len() == 1 {
                            ucfg.displays.first()
                        } else {
                            None
                        }
                    });
                if let Some(udisp) = udisp {
                    for name in udisp.ordered_layout_names() {
                        if !seen.insert(name.clone()) {
                            continue;
                        }
                        let uprof = udisp.layouts[&name].resolved(phys_w, phys_h);
                        let marker = if name == active { "*" } else { " " };
                        let tag = match daemon_map.get(name.as_str()) {
                            None => {
                                out_of_sync = true;
                                " [user-only]"
                            }
                            Some(d) if !d.monitors.is_empty() && d.monitors != uprof.monitors => {
                                out_of_sync = true;
                                " [differs from system]"
                            }
                            Some(_) => "",
                        };
                        println!(
                            "{marker} {:<20} ({} monitors){tag}  {}",
                            name,
                            uprof.monitors.len(),
                            uprof.description
                        );
                    }
                }
            }

            for l in &daemon_layouts {
                if !seen.insert(l.name.clone()) {
                    continue;
                }
                let marker = if l.active { "*" } else { " " };
                let tag = if user_cfg.is_some() {
                    out_of_sync = true;
                    " [system-only]"
                } else {
                    ""
                };
                println!(
                    "{marker} {:<20} ({} monitors){tag}  {}",
                    l.name, l.monitor_count, l.description
                );
            }

            if out_of_sync {
                if let Some((ref upath, _)) = user_cfg {
                    println!(
                        "\nNote: {} differs from {}. Run 'vmonctl system sync-config' to sync.",
                        upath.display(),
                        systemd::SYSTEM_CONFIG_PATH
                    );
                }
            }
        }
        Commands::Layout { name, display } => {
            let user_cfg = load_user_config_if_present();
            let daemon_layouts = client
                .list_layouts_for(display.as_deref())
                .ok()
                .map(|(_, ls)| ls);
            if let Some((ref upath, ref ucfg)) = user_cfg {
                let st = client.status().ok();
                let target_idx = display
                    .as_deref()
                    .and_then(|sel| ucfg.find_display_index(sel).ok())
                    .or_else(|| (ucfg.displays.len() == 1).then_some(0));
                if let Some(idx) = target_idx {
                    let udisp = &ucfg.displays[idx];
                    if let Some(raw_prof) = udisp.layouts.get(&name) {
                        let (pw, ph) = st
                            .as_ref()
                            .and_then(|s| {
                                display
                                    .as_deref()
                                    .and_then(|sel| {
                                        s.displays
                                            .iter()
                                            .find(|d| d.id == sel || d.physical_connector == sel)
                                    })
                                    .or_else(|| s.displays.first())
                            })
                            .map(|d| (d.physical_width, d.physical_height))
                            .unwrap_or((0, 0));
                        let resolved = raw_prof.resolved(pw, ph);
                        let daemon_match = daemon_layouts
                            .as_ref()
                            .and_then(|ls| ls.iter().find(|l| l.name == name));
                        let matches_daemon = daemon_match
                            .map(|d| !d.monitors.is_empty() && d.monitors == resolved.monitors)
                            .unwrap_or(false);
                        if matches_daemon {
                            println!("{}", client.set_layout_for(&name, display.as_deref())?);
                        } else {
                            println!(
                                "{}",
                                client.apply_custom_for(
                                    resolved.monitors,
                                    Some(&name),
                                    display.as_deref()
                                )?
                            );
                            println!(
                                "Note: applied from {} (not synced to {}). Run 'vmonctl system sync-config' to persist.",
                                upath.display(),
                                systemd::SYSTEM_CONFIG_PATH
                            );
                        }
                        return Ok(());
                    }
                }
            }
            println!("{}", client.set_layout_for(name, display.as_deref())?);
        }
        Commands::Split {
            target,
            direction,
            ratio,
            display,
        } => {
            println!(
                "{}",
                client.split_monitor_for(target, direction.into(), ratio, display.as_deref())?
            );
        }
        Commands::Apply { specs, display } => {
            if specs.len() > MAX_VIRTUAL_OUTPUTS as usize {
                anyhow::bail!(
                    "cannot apply {} virtual monitors: Hermes-KMS supports at most {MAX_VIRTUAL_OUTPUTS} virtual monitors per card",
                    specs.len()
                );
            }
            let monitors = specs
                .iter()
                .enumerate()
                .map(|(i, s)| parse_monitor_spec(s, i))
                .collect::<Result<Vec<_>>>()?;
            println!(
                "{}",
                client.apply_custom_for(monitors, None, display.as_deref())?
            );
        }
        Commands::Reload => {
            println!("{}", client.reload_config()?);
            if !systemd::is_root() {
                if let Some(upath) = VmonConfig::user_config_path() {
                    if upath.exists()
                        && !VmonConfig::user_and_system_layouts_match(
                            &upath,
                            std::path::Path::new(systemd::SYSTEM_CONFIG_PATH),
                        )
                    {
                        println!(
                            "Note: {} differs from {}. Run 'vmonctl system sync-config' to sync.",
                            upath.display(),
                            systemd::SYSTEM_CONFIG_PATH
                        );
                    }
                }
            }
        }
        Commands::Service { action, unit } => {
            let detected = systemd::query_presenter_service()?;
            let explicit_unit = unit.is_some();
            let target_unit = unit.unwrap_or_else(|| detected.unit_name.clone());
            match action {
                ServiceAction::Status => {
                    let st = if explicit_unit {
                        systemd::query_unit(&target_unit)?
                    } else {
                        detected
                    };
                    println!(
                        "Unit: {}  Active: {} ({})  Boot: {}",
                        st.unit_name, st.active_state, st.sub_state, st.unit_file_state
                    );
                }
                ServiceAction::Start => println!("{}", systemd::control_unit(&target_unit, "start")?),
                ServiceAction::Stop => println!("{}", systemd::control_unit(&target_unit, "stop")?),
                ServiceAction::Restart => {
                    println!("{}", systemd::control_unit(&target_unit, "restart")?)
                }
                ServiceAction::Enable => println!("{}", systemd::enable_unit(&target_unit)?),
                ServiceAction::Disable => println!("{}", systemd::disable_unit(&target_unit)?),
                ServiceAction::DaemonReload => println!("{}", systemd::reload_daemon()?),
            }
        }
        Commands::System { action } => match action {
            SystemCommand::Status => {
                let st = systemd::InstallationStatus::probe();
                println!(
                    "Systemd units:      {}",
                    if st.units_installed {
                        "installed"
                    } else {
                        "not installed"
                    }
                );
                println!("Boot state:         {}", st.unit_file_state);
                println!(
                    "Udev rule (/etc):   {}",
                    if st.udev_permanent {
                        "installed"
                    } else {
                        "not installed"
                    }
                );
                println!(
                    "Udev rule (RAM):    {}",
                    if st.udev_ram_only {
                        "active"
                    } else {
                        "inactive"
                    }
                );
                println!(
                    "Binaries:           {}",
                    if st.binaries_installed {
                        "installed"
                    } else {
                        "not installed"
                    }
                );
                println!(
                    "Config (/etc/vmon): {}",
                    if st.system_config_installed {
                        "installed"
                    } else {
                        "not installed"
                    }
                );
                let cards = systemd::detect_physical_card_names(
                    VmonConfig::user_config_path().as_deref(),
                );
                if !cards.is_empty() {
                    println!("Isolated GPU(s):    {}", cards.join(", "));
                }
                if let Some(upath) = VmonConfig::user_config_path() {
                    if upath.exists() {
                        let synced = VmonConfig::user_and_system_layouts_match(
                            &upath,
                            std::path::Path::new(systemd::SYSTEM_CONFIG_PATH),
                        );
                        println!(
                            "User config sync:   {}",
                            if synced {
                                "synced"
                            } else {
                                "out of sync (run 'vmonctl system sync-config')"
                            }
                        );
                    }
                }
                println!(
                    "Hermes-KMS module:  {} (loaded: {})",
                    if st.hermes_module_installed {
                        "installed (DKMS)"
                    } else {
                        "not installed"
                    },
                    if st.hermes_module_loaded { "yes" } else { "no" }
                );
                let gdm = systemd::gdm_monitors_status();
                if gdm.available {
                    let target = gdm
                        .target_path
                        .as_deref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    println!(
                        "GDM monitors.xml:   {} ({target})",
                        if gdm.synced { "synced" } else { "not synced" }
                    );
                }
            }
            SystemCommand::Install { enable, config } => {
                let resolved_cfg = config.unwrap_or_else(VmonConfig::find_default_path);
                if systemd::is_root() {
                    let exe = std::env::current_exe()?;
                    let bin_dir = exe.parent().unwrap_or(std::path::Path::new("."));
                    println!(
                        "{}",
                        systemd::install_system_files(bin_dir, Some(&resolved_cfg), enable)?
                    );
                } else {
                    let canon = std::fs::canonicalize(&resolved_cfg).map_err(|e| {
                        anyhow::anyhow!("failed to resolve {}: {e}", resolved_cfg.display())
                    })?;
                    let cfg_str = canon
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("config path is not valid UTF-8"))?;
                    let mut args = vec!["system", "install", "--config", cfg_str];
                    if enable {
                        args.push("--enable");
                    }
                    println!("{}", systemd::run_self_privileged(&args)?);
                }
            }
            SystemCommand::Uninstall => {
                if systemd::is_root() {
                    println!("{}", systemd::uninstall_system_files()?);
                } else {
                    println!("{}", systemd::run_self_privileged(&["system", "uninstall"])?);
                }
            }
            SystemCommand::TestStart { config } => {
                let resolved_cfg = config.unwrap_or_else(VmonConfig::find_default_path);
                if systemd::is_root() {
                    let exe = std::env::current_exe()?;
                    let bin_dir = exe.parent().unwrap_or(std::path::Path::new("."));
                    println!("{}", systemd::start_ram_test(bin_dir, &resolved_cfg)?);
                } else {
                    let canon = std::fs::canonicalize(&resolved_cfg).map_err(|e| {
                        anyhow::anyhow!("failed to resolve {}: {e}", resolved_cfg.display())
                    })?;
                    let cfg_str = canon
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("config path is not valid UTF-8"))?;
                    println!(
                        "{}",
                        systemd::spawn_self_privileged_detached(&[
                            "system",
                            "test-start",
                            "--config",
                            cfg_str,
                        ])?
                    );
                }
            }
            SystemCommand::TestStop => {
                if systemd::is_root() {
                    println!("{}", systemd::stop_ram_test()?);
                } else {
                    println!(
                        "{}",
                        systemd::spawn_self_privileged_detached(&["system", "test-stop"])?
                    );
                }
            }
            SystemCommand::SyncConfig { config, no_reload } => {
                let src_path = config
                    .or_else(VmonConfig::user_config_path)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not determine user config path; pass --config <PATH>"
                        )
                    })?;
                let canon = std::fs::canonicalize(&src_path).map_err(|e| {
                    anyhow::anyhow!("failed to resolve {}: {e}", src_path.display())
                })?;
                if systemd::is_root() {
                    println!("{}", systemd::sync_system_config(&canon)?);
                    if !no_reload {
                        try_reload_daemon(&client);
                    }
                } else {
                    let src_str = canon.to_str().ok_or_else(|| {
                        anyhow::anyhow!("config path is not valid UTF-8")
                    })?;
                    println!(
                        "{}",
                        systemd::run_self_privileged(&[
                            "system",
                            "sync-config",
                            "--config",
                            src_str,
                            "--no-reload",
                        ])?
                    );
                    if !no_reload {
                        try_reload_daemon(&client);
                    }
                }
            }
            SystemCommand::SyncGdmMonitors { monitors_xml } => {
                let src_path = monitors_xml
                    .or_else(systemd::user_monitors_xml_path)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not determine monitors.xml path; pass --monitors-xml <PATH>"
                        )
                    })?;
                let canon = std::fs::canonicalize(&src_path).map_err(|e| {
                    anyhow::anyhow!("failed to resolve {}: {e}", src_path.display())
                })?;
                if systemd::is_root() {
                    println!("{}", systemd::sync_gdm_monitors_xml(&canon)?);
                } else {
                    let src_str = canon.to_str().ok_or_else(|| {
                        anyhow::anyhow!("monitors.xml path is not valid UTF-8")
                    })?;
                    println!(
                        "{}",
                        systemd::run_self_privileged(&[
                            "system",
                            "sync-gdm-monitors",
                            "--monitors-xml",
                            src_str,
                        ])?
                    );
                }
            }
            SystemCommand::ClearGdmMonitors => {
                if systemd::is_root() {
                    println!("{}", systemd::remove_gdm_monitors_xml()?);
                } else {
                    println!(
                        "{}",
                        systemd::run_self_privileged(&["system", "clear-gdm-monitors"])?
                    );
                }
            }
        },
        Commands::Shutdown => {
            println!("{}", client.shutdown()?);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_split_ratio_rejects_non_finite_and_out_of_range() {
        assert!((parse_split_ratio("0.5").unwrap() - 0.5).abs() < f32::EPSILON);
        assert!(parse_split_ratio("0.1").is_ok());
        assert!(parse_split_ratio("0.9").is_ok());
        assert!(parse_split_ratio("0.05").is_err());
        assert!(parse_split_ratio("0.95").is_err());
        assert!(parse_split_ratio("NaN").is_err());
        assert!(parse_split_ratio("inf").is_err());
        assert!(parse_split_ratio("-inf").is_err());
    }

    #[test]
    fn system_subcommands_scope_flags_correctly() {
        // Valid subcommand-specific flags parse cleanly
        let parsed = Cli::try_parse_from([
            "vmonctl",
            "system",
            "install",
            "--enable",
            "--config",
            "/tmp/test.toml",
        ])
        .unwrap();
        match parsed.command {
            Commands::System {
                action: SystemCommand::Install { enable, config },
            } => {
                assert!(enable);
                assert_eq!(config, Some(PathBuf::from("/tmp/test.toml")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let test_start = Cli::try_parse_from([
            "vmonctl",
            "system",
            "test-start",
            "--config",
            "/tmp/custom.toml",
        ])
        .unwrap();
        assert!(matches!(
            test_start.command,
            Commands::System {
                action: SystemCommand::TestStart { config: Some(_) }
            }
        ));

        // --enable is rejected on `system status`
        assert!(Cli::try_parse_from(["vmonctl", "system", "status", "--enable"]).is_err());
        // --monitors-xml is rejected on `system sync-config`
        assert!(Cli::try_parse_from([
            "vmonctl",
            "system",
            "sync-config",
            "--monitors-xml",
            "/tmp/m.xml",
        ])
        .is_err());
    }

    #[test]
    fn split_and_service_flags_parse_as_expected() {
        assert!(Cli::try_parse_from(["vmonctl", "split", "left", "vertical", "-r", "NaN"]).is_err());
        let ok = Cli::try_parse_from([
            "vmonctl",
            "split",
            "left",
            "horizontal",
            "--ratio",
            "0.4",
            "--display",
            "card1:DP-1",
        ])
        .unwrap();
        assert!(matches!(
            ok.command,
            Commands::Split {
                display: Some(_),
                ratio: Some(_),
                ..
            }
        ));

        let svc = Cli::try_parse_from([
            "vmonctl",
            "service",
            "status",
            "--unit",
            "vmon-presenter-test.service",
        ])
        .unwrap();
        assert!(matches!(
            svc.command,
            Commands::Service {
                action: ServiceAction::Status,
                unit: Some(_),
            }
        ));
    }
}
