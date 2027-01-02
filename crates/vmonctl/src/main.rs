use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use vmon_core::client::VmonClient;
use vmon_core::config::{
    card_basename, is_valid_card_name, is_valid_card_spec, LayoutProfile, VirtualMonitorRect,
    VmonConfig, DEFAULT_SOCKET_PATH, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::drm_probe::enumerate_physical_gpus;
use vmon_core::ipc::{find_display_status_index, DisplayStatus, LayoutSummary, SplitDirection};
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

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
enum DisplayMode {
    /// Virtual monitor splitting enabled
    Split,
    /// Single 1:1 full-screen passthrough monitor
    Passthrough,
}

#[derive(Debug, Subcommand)]
enum DisplayCommand {
    /// Set a GPU connector to Split or 1:1 Passthrough mode in config
    Mode {
        /// DRM card name or path (e.g. "card1" or "/dev/dri/card1")
        card: String,
        /// DRM connector name (e.g. "DP-1", "HDMI-A-2", "eDP-1")
        connector: String,
        /// Target mode: split or passthrough
        mode: DisplayMode,
        /// Optional explicit config.toml path (defaults to user config, or /etc/vmon/config.toml as root)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Remove a GPU card from managed config (refuses to remove the last remaining GPU)
    Unmanage {
        /// DRM card name or path (e.g. "card0" or "/dev/dri/card0")
        card: String,
        /// Optional explicit config.toml path (defaults to user config, or /etc/vmon/config.toml as root)
        #[arg(long)]
        config: Option<PathBuf>,
    },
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
    /// List detected physical GPUs, connectors, and vmon management status
    Gpus,
    /// Manage per-connector Split/Passthrough mode and GPU opt-in/opt-out in config
    Display {
        #[command(subcommand)]
        action: DisplayCommand,
    },
    /// Save monitor geometry (explicit specs or current live outputs) as a named layout in config
    Save {
        /// Layout profile name to create or overwrite
        name: String,
        /// Optional monitor specs in `[name=]WxH+X+Y` format (defaults to current live daemon outputs)
        specs: Vec<String>,
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short, long)]
        display: Option<String>,
        /// Optional explicit config.toml path (defaults to user config, or /etc/vmon/config.toml as root)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Delete a named layout profile from config
    Delete {
        /// Layout profile name to delete
        name: String,
        /// Target display ID or connector (e.g. "DP-1", "card1:HDMI-A-2")
        #[arg(short, long)]
        display: Option<String>,
        /// Optional explicit config.toml path (defaults to user config, or /etc/vmon/config.toml as root)
        #[arg(long)]
        config: Option<PathBuf>,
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

fn default_write_config_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if !systemd::is_root() {
        if let Some(up) = VmonConfig::user_config_path() {
            return up;
        }
    }
    VmonConfig::find_default_path()
}

fn load_config_for_edit(write_path: &Path) -> Result<VmonConfig> {
    if write_path.exists() {
        return Ok(VmonConfig::from_file(write_path)?);
    }
    let fallback = VmonConfig::find_default_path();
    VmonConfig::from_file(&fallback).map_err(|e| {
        anyhow::anyhow!(
            "failed to read config from {} or {}: {e}",
            write_path.display(),
            fallback.display()
        )
    })
}

fn normalize_card_arg(raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    let (card_path, card_name) = if is_valid_card_name(trimmed) {
        (format!("/dev/dri/{trimmed}"), trimmed.to_string())
    } else if is_valid_card_spec(trimmed) && trimmed != "auto" {
        let base = card_basename(trimmed)
            .ok_or_else(|| anyhow::anyhow!("invalid DRM card specification '{trimmed}'"))?;
        (trimmed.to_string(), base.to_string())
    } else {
        anyhow::bail!(
            "invalid DRM card '{trimmed}': expected 'card<N>' or '/dev/dri/card<N>'"
        );
    };
    Ok((card_path, card_name))
}

fn match_user_display_index(
    ucfg: &VmonConfig,
    selector: Option<&str>,
    live_display: Option<&DisplayStatus>,
) -> Option<usize> {
    if let Some(sel) = selector {
        if let Ok(idx) = ucfg.find_display_index(sel) {
            return Some(idx);
        }
    }
    if let Some(d) = live_display {
        if let Ok(idx) = ucfg.find_display_index(&d.id) {
            return Some(idx);
        }
        let cbase = card_basename(&d.physical_card);
        if let Some(idx) = ucfg.displays.iter().position(|cfg_d| {
            let same_card = cfg_d.card == d.physical_card
                || (cbase.is_some() && card_basename(&cfg_d.card) == cbase);
            same_card && cfg_d.connector == d.physical_connector
        }) {
            return Some(idx);
        }
        if ucfg.displays.len() == 1
            && ucfg.displays[0].card == "auto"
            && ucfg.displays[0].connector == "auto"
        {
            return Some(0);
        }
    }
    if selector.is_none() && ucfg.displays.len() == 1 {
        return Some(0);
    }
    None
}

fn resolve_live_display<'a>(
    displays: &'a [DisplayStatus],
    selector: Option<&str>,
) -> Result<Option<&'a DisplayStatus>> {
    match selector {
        Some(sel) => {
            let idx = find_display_status_index(displays, sel)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(Some(&displays[idx]))
        }
        None => Ok(displays.first()),
    }
}

fn set_display_mode_in_config(
    write_path: &Path,
    card_arg: &str,
    connector: &str,
    passthrough: bool,
    live_primary: Option<(&str, &str)>,
) -> Result<String> {
    let (card_path, card_name) = normalize_card_arg(card_arg)?;
    let conn = connector.trim();
    if conn.is_empty() {
        anyhow::bail!("connector name cannot be empty");
    }
    let mut cfg = load_config_for_edit(write_path)?;
    if let Some((p_card, p_conn)) = live_primary {
        if p_card != "auto" && p_conn != "auto" {
            cfg.materialize_auto_display(p_card, p_conn);
        }
    }
    let disp = cfg.find_or_insert_display_mut(&card_path, conn, None);
    disp.card = card_path.clone();
    disp.connector = conn.to_string();
    if disp.id.is_none() || disp.id.as_deref() == Some("primary") {
        disp.id = Some(format!("{card_name}:{conn}"));
    }
    disp.passthrough = passthrough;
    if passthrough {
        if disp.layouts.is_empty() {
            disp.layouts.insert(
                "fullscreen".to_string(),
                LayoutProfile {
                    description: "1:1 passthrough".to_string(),
                    monitors: vec![VirtualMonitorRect {
                        name: "main".to_string(),
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                        refresh_hz: 0,
                    }],
                },
            );
            disp.default_layout = "fullscreen".to_string();
            disp.virtual_driver.max_outputs = 1;
        }
    } else if disp.virtual_driver.max_outputs < 2 {
        disp.virtual_driver.max_outputs = 4;
    }
    cfg.save_to_file(write_path)?;
    let mode_label = if passthrough {
        "1:1 passthrough"
    } else {
        "split"
    };
    Ok(format!(
        "Set {conn} ({card_path}) to {mode_label} in {}.",
        write_path.display()
    ))
}

fn unmanage_card_in_config(write_path: &Path, card_arg: &str) -> Result<String> {
    let (_card_path, card_name) = normalize_card_arg(card_arg)?;
    let mut cfg = load_config_for_edit(write_path)?;
    let before = cfg.displays.len();
    cfg.displays
        .retain(|d| card_basename(&d.card) != Some(card_name.as_str()));
    if cfg.displays.len() == before {
        anyhow::bail!(
            "{card_name} is not explicitly listed in {} (may be selected via card = \"auto\")",
            write_path.display()
        );
    }
    if cfg.displays.is_empty() {
        anyhow::bail!(
            "cannot unmanage the last remaining GPU card ({card_name}); use 'vmonctl system test-stop' or 'vmonctl system uninstall' instead"
        );
    }
    cfg.save_to_file(write_path)?;
    Ok(format!(
        "Removed {card_name} from {}. Run 'vmonctl system sync-config' and reboot to return it to your desktop compositor.",
        write_path.display()
    ))
}

fn save_layout_in_config(
    write_path: &Path,
    name: &str,
    monitors: Vec<VirtualMonitorRect>,
    selector: Option<&str>,
    live_display: Option<&DisplayStatus>,
) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("layout name cannot be empty");
    }
    if monitors.is_empty() {
        anyhow::bail!("layout '{trimmed}' must contain at least one monitor");
    }
    if monitors.len() > MAX_VIRTUAL_OUTPUTS as usize {
        anyhow::bail!(
            "cannot save {} virtual monitors: Hermes-KMS supports at most {MAX_VIRTUAL_OUTPUTS} per card",
            monitors.len()
        );
    }
    let mut seen_names = HashSet::new();
    for (i, m) in monitors.iter().enumerate() {
        let mn = m.name.trim();
        if mn.is_empty() {
            anyhow::bail!("monitor #{} name cannot be empty", i + 1);
        }
        if !seen_names.insert(mn) {
            anyhow::bail!("duplicate monitor name '{mn}'");
        }
    }

    let mut cfg = load_config_for_edit(write_path)?;
    if let Some(d) = live_display {
        if d.physical_card != "auto" && d.physical_connector != "auto" {
            cfg.materialize_auto_display(&d.physical_card, &d.physical_connector);
        }
    }

    let disp_idx = match_user_display_index(&cfg, selector, live_display).ok_or_else(|| {
        if let Some(sel) = selector {
            anyhow::anyhow!("display '{sel}' not found in {}", write_path.display())
        } else {
            anyhow::anyhow!(
                "multiple displays configured in {}; specify --display <ID>",
                write_path.display()
            )
        }
    })?;
    let disp = &mut cfg.displays[disp_idx];
    let limit = disp.virtual_driver.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS) as usize;
    if monitors.len() > limit {
        anyhow::bail!(
            "layout has {} monitors, exceeding display max_outputs={limit}",
            monitors.len()
        );
    }
    let prof = LayoutProfile {
        description: format!("{} monitors", monitors.len()),
        monitors,
    };
    disp.layouts.insert(trimmed.to_string(), prof);
    if !disp.layout_order.is_empty() && !disp.layout_order.iter().any(|n| n == trimmed) {
        disp.layout_order.push(trimmed.to_string());
    }
    let disp_label = disp.effective_id(disp_idx);
    cfg.save_to_file(write_path)?;
    Ok(format!(
        "Saved layout '{trimmed}' for {disp_label} to {}.",
        write_path.display()
    ))
}

fn delete_layout_in_config(
    write_path: &Path,
    name: &str,
    selector: Option<&str>,
    live_display: Option<&DisplayStatus>,
) -> Result<String> {
    let trimmed = name.trim();
    let mut cfg = load_config_for_edit(write_path)?;
    let disp_idx = match_user_display_index(&cfg, selector, live_display).ok_or_else(|| {
        if let Some(sel) = selector {
            anyhow::anyhow!("display '{sel}' not found in {}", write_path.display())
        } else {
            anyhow::anyhow!(
                "multiple displays configured in {}; specify --display <ID>",
                write_path.display()
            )
        }
    })?;
    let disp = &mut cfg.displays[disp_idx];
    if !disp.layouts.contains_key(trimmed) {
        anyhow::bail!(
            "layout '{trimmed}' not found for display '{}' in {}",
            disp.effective_id(disp_idx),
            write_path.display()
        );
    }
    if disp.layouts.len() <= 1 {
        anyhow::bail!("cannot delete the last remaining layout '{trimmed}'");
    }
    if disp.default_layout == trimmed {
        if let Some(next_def) = disp
            .ordered_layout_names()
            .into_iter()
            .find(|n| n != trimmed)
        {
            disp.default_layout = next_def;
        }
    }
    disp.layouts.remove(trimmed);
    disp.layout_order.retain(|n| n != trimmed);
    let disp_label = disp.effective_id(disp_idx);
    cfg.save_to_file(write_path)?;
    Ok(format!(
        "Deleted layout '{trimmed}' from {disp_label} in {}.",
        write_path.display()
    ))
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
            if st.displays.is_empty() {
                println!(
                    "vmon-presenter is running, but no physical displays are currently connected."
                );
            }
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
            let live_status = client.status().ok();
            let matched_live = live_status
                .as_ref()
                .and_then(|st| resolve_live_display(&st.displays, display.as_deref()).ok().flatten());
            let (phys_w, phys_h, target_disp_id) = matched_live
                .map(|d| (d.physical_width, d.physical_height, Some(d.id.clone())))
                .unwrap_or((0, 0, display.clone()));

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
                let udisp = match_user_display_index(ucfg, display.as_deref(), matched_live)
                    .map(|idx| &ucfg.displays[idx]);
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
                let live_disp = match st.as_ref() {
                    Some(s) => resolve_live_display(&s.displays, display.as_deref())?,
                    None => None,
                };
                let target_idx = match_user_display_index(ucfg, display.as_deref(), live_disp);
                if let Some(idx) = target_idx {
                    let udisp = &ucfg.displays[idx];
                    if let Some(raw_prof) = udisp.layouts.get(&name) {
                        let (pw, ph) = live_disp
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
        Commands::Gpus => {
            let gpus = enumerate_physical_gpus();
            if gpus.is_empty() {
                println!("No physical DRM GPUs detected under /sys/class/drm.");
                return Ok(());
            }
            let live_status = client.status().ok();
            let active_cfg = VmonConfig::from_file(VmonConfig::find_default_path()).ok();
            let mut live_cards: HashSet<String> = HashSet::new();
            if let Some(ref st) = live_status {
                for d in &st.displays {
                    if let Some(b) = card_basename(&d.physical_card) {
                        live_cards.insert(b.to_string());
                    }
                }
            }
            let mut cfg_cards: HashSet<String> = HashSet::new();
            let mut has_auto = false;
            if let Some(ref cfg) = active_cfg {
                for d in &cfg.displays {
                    if d.card == "auto" {
                        has_auto = true;
                    }
                    if let Some(b) = card_basename(&d.card) {
                        cfg_cards.insert(b.to_string());
                    }
                }
            }
            for (idx, gpu) in gpus.iter().enumerate() {
                if idx > 0 {
                    println!();
                }
                let in_live = live_cards.contains(&gpu.card_name);
                let in_cfg = cfg_cards.contains(&gpu.card_name);
                let mgmt = if in_live && (in_cfg || has_auto) {
                    "managed (live)"
                } else if in_live {
                    "pending release (reboot to release)"
                } else if in_cfg {
                    "managed (in config)"
                } else {
                    "unmanaged"
                };
                println!("{} ({}) — {}  [{}]", gpu.card_name, gpu.card_path, gpu.label, mgmt);
                for conn in &gpu.connectors {
                    let state = if !conn.connected {
                        "disconnected".to_string()
                    } else if let Some(d) = live_status.as_ref().and_then(|st| {
                        st.displays.iter().find(|d| {
                            card_basename(&d.physical_card) == Some(gpu.card_name.as_str())
                                && d.physical_connector == conn.name
                        })
                    }) {
                        let mode = if d.passthrough {
                            "passthrough (1:1)"
                        } else {
                            "split"
                        };
                        format!(
                            "connected • {}x{}@{}Hz • {} (active: {})",
                            d.physical_width,
                            d.physical_height,
                            d.physical_refresh_hz,
                            mode,
                            d.active_layout
                        )
                    } else if let Some(cfg_d) = active_cfg.as_ref().and_then(|cfg| {
                        cfg.displays.iter().find(|d| {
                            card_basename(&d.card) == Some(gpu.card_name.as_str())
                                && d.connector == conn.name
                        })
                    }) {
                        let mode = if cfg_d.passthrough {
                            "passthrough (1:1)"
                        } else {
                            "split"
                        };
                        format!("connected • configured ({mode})")
                    } else {
                        "connected • unmanaged".to_string()
                    };
                    println!("  {:<12} {state}", conn.name);
                }
            }
        }
        Commands::Display { action } => match action {
            DisplayCommand::Mode {
                card,
                connector,
                mode,
                config,
            } => {
                let write_path = default_write_config_path(config);
                let live_status = client.status().ok();
                let live_primary = live_status
                    .as_ref()
                    .and_then(|st| st.displays.first())
                    .map(|d| (d.physical_card.as_str(), d.physical_connector.as_str()));
                let msg = set_display_mode_in_config(
                    &write_path,
                    &card,
                    &connector,
                    mode == DisplayMode::Passthrough,
                    live_primary,
                )?;
                println!("{msg}");
                if write_path == Path::new(systemd::SYSTEM_CONFIG_PATH) {
                    try_reload_daemon(&client);
                } else if !systemd::is_root() {
                    println!(
                        "Note: run 'vmonctl system sync-config' to apply changes to {}.",
                        systemd::SYSTEM_CONFIG_PATH
                    );
                }
            }
            DisplayCommand::Unmanage { card, config } => {
                let write_path = default_write_config_path(config);
                let msg = unmanage_card_in_config(&write_path, &card)?;
                println!("{msg}");
                if write_path == Path::new(systemd::SYSTEM_CONFIG_PATH) {
                    try_reload_daemon(&client);
                }
            }
        },
        Commands::Save {
            name,
            specs,
            display,
            config,
        } => {
            let write_path = default_write_config_path(config);
            let live_status = client.status().ok();
            let live_disp = match live_status.as_ref() {
                Some(st) => resolve_live_display(&st.displays, display.as_deref())?,
                None => None,
            };
            let monitors = if !specs.is_empty() {
                if specs.len() > MAX_VIRTUAL_OUTPUTS as usize {
                    anyhow::bail!(
                        "cannot save {} virtual monitors: Hermes-KMS supports at most {MAX_VIRTUAL_OUTPUTS} virtual monitors per card",
                        specs.len()
                    );
                }
                specs
                    .iter()
                    .enumerate()
                    .map(|(i, s)| parse_monitor_spec(s, i))
                    .collect::<Result<Vec<_>>>()?
            } else {
                let d = live_disp.ok_or_else(|| {
                    anyhow::anyhow!(
                        "no monitor specs provided and could not query live outputs from vmon-presenter; pass explicit WxH+X+Y specs or start vmon-presenter"
                    )
                })?;
                if d.outputs.is_empty() {
                    anyhow::bail!("display '{}' currently has no active virtual outputs", d.id);
                }
                d.outputs.iter().map(|o| o.rect.clone()).collect()
            };
            let msg = save_layout_in_config(
                &write_path,
                &name,
                monitors,
                display.as_deref(),
                live_disp,
            )?;
            println!("{msg}");
            if write_path == Path::new(systemd::SYSTEM_CONFIG_PATH) {
                try_reload_daemon(&client);
            } else if !systemd::is_root() {
                println!(
                    "Note: run 'vmonctl system sync-config' to sync to {}.",
                    systemd::SYSTEM_CONFIG_PATH
                );
            }
        }
        Commands::Delete {
            name,
            display,
            config,
        } => {
            let write_path = default_write_config_path(config);
            let live_status = client.status().ok();
            let live_disp = match live_status.as_ref() {
                Some(st) => resolve_live_display(&st.displays, display.as_deref())?,
                None => None,
            };
            let msg = delete_layout_in_config(
                &write_path,
                &name,
                display.as_deref(),
                live_disp,
            )?;
            println!("{msg}");
            if write_path == Path::new(systemd::SYSTEM_CONFIG_PATH) {
                try_reload_daemon(&client);
            } else if !systemd::is_root() {
                println!(
                    "Note: run 'vmonctl system sync-config' to sync to {}.",
                    systemd::SYSTEM_CONFIG_PATH
                );
            }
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
                let isolated_cards = systemd::read_isolated_cards_from_udev_rules();
                if !isolated_cards.is_empty() {
                    println!("Isolated GPU(s):    {}", isolated_cards.join(", "));
                } else {
                    let fallback_cfg = VmonConfig::user_config_path()
                        .filter(|p| p.exists())
                        .or_else(|| {
                            let sys = PathBuf::from(systemd::SYSTEM_CONFIG_PATH);
                            sys.exists().then_some(sys)
                        });
                    let cards = systemd::detect_physical_card_names(fallback_cfg.as_deref());
                    if !cards.is_empty() {
                        println!(
                            "Target GPU(s):      {} (no udev isolation rule active)",
                            cards.join(", ")
                        );
                    }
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

    #[test]
    fn cli_parity_subcommands_parse_correctly() {
        assert!(matches!(
            Cli::try_parse_from(["vmonctl", "gpus"]).unwrap().command,
            Commands::Gpus
        ));
        assert!(matches!(
            Cli::try_parse_from(["vmonctl", "display", "mode", "card1", "DP-1", "passthrough"])
                .unwrap()
                .command,
            Commands::Display {
                action: DisplayCommand::Mode {
                    mode: DisplayMode::Passthrough,
                    ..
                }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["vmonctl", "display", "unmanage", "/dev/dri/card0"])
                .unwrap()
                .command,
            Commands::Display {
                action: DisplayCommand::Unmanage { .. }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "vmonctl",
                "save",
                "coding",
                "left=880x1440+0+0",
                "right=2560x1440+880+0",
                "-d",
                "card1:DP-1",
            ])
            .unwrap()
            .command,
            Commands::Save { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["vmonctl", "delete", "coding", "-d", "DP-1"])
                .unwrap()
                .command,
            Commands::Delete { .. }
        ));
    }

    #[test]
    fn display_mode_unmanage_save_and_delete_config_helpers_work() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "vmonctl-test-{}-{nanos}.toml",
            std::process::id()
        ));
        std::fs::write(&path, include_str!("../../../config/default.toml")).unwrap();

        // Opting in a second GPU materializes the auto primary display instead of overwriting it.
        set_display_mode_in_config(
            &path,
            "card0",
            "eDP-1",
            true,
            Some(("/dev/dri/card1", "HDMI-A-2")),
        )
        .unwrap();
        let cfg = VmonConfig::from_file(&path).unwrap();
        assert_eq!(cfg.displays.len(), 2);
        assert_eq!(cfg.displays[0].card, "/dev/dri/card1");
        assert_eq!(cfg.displays[1].card, "/dev/dri/card0");
        assert!(cfg.displays[1].passthrough);

        // Multi-display live lookup resolves primary display when selector is omitted.
        let live_primary = DisplayStatus {
            id: "card1:HDMI-A-2".into(),
            physical_card: "/dev/dri/card1".into(),
            physical_connector: "HDMI-A-2".into(),
            physical_width: 3440,
            physical_height: 1440,
            physical_refresh_hz: 100,
            passthrough: false,
            cpu_fallback_active: false,
            hermes_card: "/dev/dri/card2".into(),
            hermes_render_node: "/dev/dri/renderD129".into(),
            active_layout: "fullscreen".into(),
            max_outputs: 4,
            presents_total: 0,
            outputs: vec![],
        };
        assert_eq!(
            match_user_display_index(&cfg, None, Some(&live_primary)),
            Some(0)
        );

        // Save a new layout onto the primary display, then delete it.
        save_layout_in_config(
            &path,
            "custom-split",
            vec![
                parse_monitor_spec("left=1720x1440+0+0", 0).unwrap(),
                parse_monitor_spec("right=1720x1440+1720+0", 1).unwrap(),
            ],
            None,
            Some(&live_primary),
        )
        .unwrap();
        let cfg2 = VmonConfig::from_file(&path).unwrap();
        assert!(cfg2.displays[0].layouts.contains_key("custom-split"));

        delete_layout_in_config(&path, "custom-split", Some("card1:HDMI-A-2"), None).unwrap();
        let cfg3 = VmonConfig::from_file(&path).unwrap();
        assert!(!cfg3.displays[0].layouts.contains_key("custom-split"));

        // Unmanage second card succeeds; unmanaging the last remaining card is refused.
        unmanage_card_in_config(&path, "/dev/dri/card0").unwrap();
        assert!(unmanage_card_in_config(&path, "card1").is_err());

        // Invalid card specs are rejected.
        assert!(set_display_mode_in_config(&path, "card1\", evil", "DP-1", false, None).is_err());

        let _ = std::fs::remove_file(&path);
    }
}
