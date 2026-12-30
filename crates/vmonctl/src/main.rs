use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use vmon_core::client::VmonClient;
use vmon_core::config::{DEFAULT_SOCKET_PATH, MAX_VIRTUAL_OUTPUTS};
use vmon_core::ipc::SplitDirection;
use vmon_core::layout::parse_monitor_spec;
use vmon_core::systemd;

#[derive(Debug, Parser)]
#[command(
    name = "vmonctl",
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SystemAction {
    Status,
    Install,
    Uninstall,
    TestStart,
    TestStop,
    SyncGdmMonitors,
    ClearGdmMonitors,
}

fn parse_split_ratio(s: &str) -> Result<f32, String> {
    let v: f32 = s
        .parse()
        .map_err(|_| format!("invalid ratio '{s}': expected a number in 0.1..=0.9"))?;
    if !v.is_finite() || !(0.1..=0.9).contains(&v) {
        return Err(format!("split ratio must be a finite number in 0.1..=0.9 (got {v})"));
    }
    Ok(v)
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Show physical display, active layout, and virtual output status
    Status,
    /// List configured virtual monitor layouts
    List,
    /// Hot-switch to another configured layout without restarting your desktop
    Layout {
        /// Name of the layout profile (e.g. dual-16x9-right, triple-left-stack, dual-50-50, triple, single)
        name: String,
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
    },
    /// Apply an ad-hoc geometry on the fly (e.g. `vmonctl apply 880x720+0+0 880x720+0+720 2560x1440+880+0`)
    Apply {
        /// Monitor specs in `[name=]WxH+X+Y` format
        #[arg(required = true)]
        specs: Vec<String>,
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
        action: SystemAction,
        /// Also enable vmon-presenter.service on boot when installing
        #[arg(long)]
        enable: bool,
        /// Source monitors.xml path for sync-gdm-monitors (defaults to ~/.config/monitors.xml)
        #[arg(long)]
        monitors_xml: Option<PathBuf>,
    },
    /// Gracefully stop vmon-presenter
    Shutdown,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let client = VmonClient::new(&cli.socket);

    match cli.command {
        Commands::Status => {
            let st = client.status()?;
            println!(
                "Physical:   {} ({}) {}x{}@{}Hz",
                st.physical_card,
                st.physical_connector,
                st.physical_width,
                st.physical_height,
                st.physical_refresh_hz
            );
            println!(
                "Virtual:    {} (capture: {})",
                st.hermes_card, st.hermes_render_node
            );
            println!("Layout:     {}", st.active_layout);
            println!("Presents:   {}", st.presents_total);
            if st.max_outputs > 0 {
                println!("Outputs ({}/{}):", st.outputs.len(), st.max_outputs);
            } else {
                println!("Outputs:");
            }
            for o in st.outputs {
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
        Commands::List => {
            let (active, layouts) = client.list_layouts()?;
            println!("Active layout: {active}\n");
            for l in layouts {
                let marker = if l.active { "*" } else { " " };
                println!(
                    "{marker} {:<20} ({} monitors)  {}",
                    l.name, l.monitor_count, l.description
                );
            }
        }
        Commands::Layout { name } => {
            println!("{}", client.set_layout(name)?);
        }
        Commands::Split {
            target,
            direction,
            ratio,
        } => {
            println!("{}", client.split_monitor(target, direction.into(), ratio)?);
        }
        Commands::Apply { specs } => {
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
            println!("{}", client.apply_custom(monitors)?);
        }
        Commands::Reload => {
            println!("{}", client.reload_config()?);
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
        Commands::System {
            action,
            enable,
            monitors_xml,
        } => match action {
            SystemAction::Status => {
                let st = systemd::InstallationStatus::probe();
                println!("Systemd units:      {}", if st.units_installed { "installed" } else { "not installed" });
                println!("Boot state:         {}", st.unit_file_state);
                println!("Udev rule (/etc):   {}", if st.udev_permanent { "installed" } else { "not installed" });
                println!("Udev rule (RAM):    {}", if st.udev_ram_only { "active" } else { "inactive" });
                println!("Binaries (/usr/local/bin): {}", if st.binaries_installed { "installed" } else { "not installed" });
                println!("Config (/etc/vmon): {}", if st.system_config_installed { "installed" } else { "not installed" });
                println!(
                    "Hermes-KMS module:  {} (loaded: {})",
                    if st.hermes_module_installed { "installed (DKMS)" } else { "not installed" },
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
            SystemAction::Install => {
                if systemd::is_root() {
                    let exe = std::env::current_exe()?;
                    let bin_dir = exe.parent().unwrap_or(std::path::Path::new("."));
                    let cfg = vmon_core::config::VmonConfig::find_default_path();
                    println!(
                        "{}",
                        systemd::install_system_files(bin_dir, Some(&cfg), enable)?
                    );
                } else {
                    let mut args = vec!["system", "install"];
                    if enable {
                        args.push("--enable");
                    }
                    println!("{}", systemd::run_self_privileged(&args)?);
                }
            }
            SystemAction::Uninstall => {
                if systemd::is_root() {
                    println!("{}", systemd::uninstall_system_files()?);
                } else {
                    println!("{}", systemd::run_self_privileged(&["system", "uninstall"])?);
                }
            }
            SystemAction::TestStart => {
                if systemd::is_root() {
                    let exe = std::env::current_exe()?;
                    let bin_dir = exe.parent().unwrap_or(std::path::Path::new("."));
                    let cfg = vmon_core::config::VmonConfig::find_default_path();
                    println!("{}", systemd::start_ram_test(bin_dir, &cfg)?);
                } else {
                    println!(
                        "{}",
                        systemd::spawn_self_privileged_detached(&["system", "test-start"])?
                    );
                }
            }
            SystemAction::TestStop => {
                if systemd::is_root() {
                    println!("{}", systemd::stop_ram_test()?);
                } else {
                    println!(
                        "{}",
                        systemd::spawn_self_privileged_detached(&["system", "test-stop"])?
                    );
                }
            }
            SystemAction::SyncGdmMonitors => {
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
            SystemAction::ClearGdmMonitors => {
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
