mod gles;
mod hermes;
mod physical;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{debug, error, info, warn};

use vmon_core::config::{
    card_basename, is_clean_single_line, DisplayConfig, LayoutProfile, VirtualMonitorRect,
    VmonConfig, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::ipc::{
    read_message, write_message, DisplayStatus, IpcRequest, IpcResponse, LayoutSummary,
    OutputStatus,
};
use vmon_core::layout::split_monitor_in_list;

use crate::hermes::HermesBackend;
use crate::physical::{
    canonical_card_path, resolve_auto_card_path, GpuDevice, PhysicalInfo, PhysicalOutput,
    PhysicalOutputReservation,
};

#[derive(Debug, Parser)]
#[command(
    name = "vmon-presenter",
    about = "DE/WM-agnostic Wayland virtual monitor KMS presenter daemon"
)]
struct Args {
    /// Path to vmon TOML configuration file
    #[arg(short, long, default_value = "/etc/vmon/config.toml")]
    config: PathBuf,

    /// Optional initial layout override (applies to the primary/only display)
    #[arg(short, long)]
    layout: Option<String>,

    /// Probe physical displays and validate config without taking DRM master
    #[arg(long)]
    dry_run: bool,
}

struct DisplayRuntime {
    id: String,
    config: DisplayConfig,
    live_configfs_group: String,
    passthrough: bool,
    auto_passthrough: bool,
    active_layout: String,
    phys_info: PhysicalInfo,
    hermes: Arc<Mutex<HermesBackend>>,
    running: Arc<AtomicBool>,
    dirty_signal: Arc<(Mutex<bool>, Condvar)>,
    presents_total: Arc<AtomicU64>,
    cpu_fallback_active: Arc<AtomicBool>,
    present_thread: Option<JoinHandle<()>>,
}

impl DisplayRuntime {
    fn status(&self) -> DisplayStatus {
        let (hermes_card, hermes_render_node, max_outputs, outputs) =
            if let Ok(hermes) = self.hermes.lock() {
                let outs = hermes
                    .slots
                    .iter()
                    .map(|s| OutputStatus {
                        index: s.index,
                        name: s.rect.name.clone(),
                        rect: s.rect.clone(),
                        active_frames: s.frame_count.load(Ordering::Relaxed),
                        cursor_visible: s.cursor_visible.load(Ordering::Relaxed),
                    })
                    .collect();
                (
                    hermes.card_node.clone(),
                    hermes.render_node.clone(),
                    effective_max_outputs(&hermes, &self.config),
                    outs,
                )
            } else {
                (String::new(), String::new(), 0, Vec::new())
            };

        DisplayStatus {
            id: self.id.clone(),
            physical_card: self.phys_info.card_path.clone(),
            physical_connector: self.phys_info.connector_name.clone(),
            physical_width: self.phys_info.width,
            physical_height: self.phys_info.height,
            physical_refresh_hz: self.phys_info.refresh_hz,
            active_layout: self.active_layout.clone(),
            hermes_card,
            hermes_render_node,
            presents_total: self.presents_total.load(Ordering::Relaxed),
            max_outputs,
            passthrough: self.passthrough,
            cpu_fallback_active: self.cpu_fallback_active.load(Ordering::Relaxed),
            outputs,
        }
    }

    fn stop(mut self) {
        self.running.store(false, Ordering::SeqCst);
        let (lock, cvar) = &*self.dirty_signal;
        if let Ok(mut d) = lock.lock() {
            *d = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.present_thread.take() {
            let _ = handle.join();
        }
        // `hermes` drops here, stopping capture workers & removing its configfs card.
    }
}

struct DaemonState {
    config_path: PathBuf,
    config: VmonConfig,
    gpus: HashMap<String, Arc<GpuDevice>>,
    displays: BTreeMap<String, DisplayRuntime>,
    display_order: Vec<String>,
}

impl DaemonState {
    fn find_display_key(&self, selector: Option<&str>) -> Result<String> {
        let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
            return self
                .display_order
                .first()
                .cloned()
                .context("no active physical displays");
        };
        if self.displays.contains_key(sel) {
            return Ok(sel.to_string());
        }
        for key in &self.display_order {
            let Some(disp) = self.displays.get(key) else {
                continue;
            };
            if format!("{}:{}", disp.phys_info.card_path, disp.phys_info.connector_name) == sel {
                return Ok(key.clone());
            }
            if let Some(base) = card_basename(&disp.phys_info.card_path) {
                if format!("{base}:{}", disp.phys_info.connector_name) == sel {
                    return Ok(key.clone());
                }
            }
        }
        let conn_matches: Vec<&String> = self
            .display_order
            .iter()
            .filter(|k| {
                self.displays
                    .get(*k)
                    .map(|d| d.phys_info.connector_name == sel)
                    .unwrap_or(false)
            })
            .collect();
        match conn_matches.len() {
            1 => Ok(conn_matches[0].clone()),
            0 => bail!("unknown active display '{sel}'"),
            _ => bail!("ambiguous connector '{sel}'; qualify with card name (e.g. 'card1:{sel}')"),
        }
    }

    fn active_card_connectors(&self, card_path: &str) -> HashSet<String> {
        self.displays
            .values()
            .filter(|d| d.phys_info.card_path == card_path)
            .map(|d| d.phys_info.connector_name.clone())
            .collect()
    }
}

fn effective_max_outputs(hermes: &HermesBackend, cfg: &DisplayConfig) -> u32 {
    hermes
        .caps
        .output_count
        .min(cfg.virtual_driver.max_outputs)
        .min(MAX_VIRTUAL_OUTPUTS)
}

fn unique_runtime_id(existing: &BTreeMap<String, DisplayRuntime>, preferred: String) -> String {
    if !existing.contains_key(&preferred) {
        return preferred;
    }
    for n in 2..1000u32 {
        let cand = format!("{preferred}-{n}");
        if !existing.contains_key(&cand) {
            return cand;
        }
    }
    preferred
}

#[allow(clippy::too_many_arguments)]
fn spawn_display_runtime(
    id: String,
    cfg: DisplayConfig,
    cfg_idx: usize,
    gpu: Arc<GpuDevice>,
    initial_layout_name: &str,
    passthrough: bool,
    auto_passthrough: bool,
    global_running: Arc<AtomicBool>,
) -> Result<DisplayRuntime> {
    let reservation = PhysicalOutputReservation::reserve(gpu, &cfg)?;
    let phys_info = reservation.info.clone();

    let driver_cfg = cfg.resolved_driver_config(cfg_idx);
    let live_configfs_group = driver_cfg.configfs_group.clone();
    let phys_mm = (phys_info.width_mm > 0 && phys_info.height_mm > 0)
        .then_some((phys_info.width_mm, phys_info.height_mm));

    let dirty_signal = Arc::new((Mutex::new(true), Condvar::new()));
    let mut hermes = HermesBackend::init(&driver_cfg, phys_mm, Arc::clone(&dirty_signal))?;

    let fullscreen_fallback = LayoutProfile {
        description: "1:1 fullscreen".to_string(),
        monitors: vec![VirtualMonitorRect {
            name: "main".to_string(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            refresh_hz: 0,
        }],
    };
    let (mut active_layout_name, raw_profile) = if passthrough {
        ("fullscreen".to_string(), fullscreen_fallback.clone())
    } else {
        (
            initial_layout_name.to_string(),
            cfg.layouts
                .get(initial_layout_name)
                .cloned()
                .with_context(|| {
                    format!("display '{id}' has unknown layout '{initial_layout_name}'")
                })?,
        )
    };
    let mut layout_profile = raw_profile.resolved(phys_info.width, phys_info.height);
    if let Err(err) = cfg.validate_layout(
        &active_layout_name,
        &layout_profile,
        phys_info.width,
        phys_info.height,
    ) {
        warn!(
            display = %id,
            layout = %active_layout_name,
            mode = format!("{}x{}", phys_info.width, phys_info.height),
            "initial layout invalid for probed physical resolution ({err}); falling back to fullscreen"
        );
        active_layout_name = "fullscreen".to_string();
        layout_profile = fullscreen_fallback.resolved(phys_info.width, phys_info.height);
    }
    hermes.apply_layout(&layout_profile, phys_info.refresh_hz)?;

    let hermes = Arc::new(Mutex::new(hermes));
    let running = Arc::new(AtomicBool::new(true));
    let presents_total = Arc::new(AtomicU64::new(0));
    let cpu_fallback_active = Arc::new(AtomicBool::new(false));

    let hermes_t = Arc::clone(&hermes);
    let running_t = Arc::clone(&running);
    let global_t = Arc::clone(&global_running);
    let dirty_t = Arc::clone(&dirty_signal);
    let presents_t = Arc::clone(&presents_total);
    let fallback_t = Arc::clone(&cpu_fallback_active);
    let thread_id = id.clone();

    // Channel so spawn errors during thread-local GBM/EGL init are reported synchronously.
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();

    let present_thread = thread::Builder::new()
        .name(format!("vmon-pres-{}", thread_id.replace(':', "-")))
        .spawn(move || {
            let mut output = match reservation.into_output(fallback_t) {
                Ok(out) => {
                    let _ = init_tx.send(Ok(()));
                    out
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };

            while global_t.load(Ordering::Relaxed) && running_t.load(Ordering::Relaxed) {
                {
                    let (lock, cvar) = &*dirty_t;
                    let mut dirty = lock.lock().unwrap();
                    while !*dirty
                        && global_t.load(Ordering::Relaxed)
                        && running_t.load(Ordering::Relaxed)
                    {
                        let (guard, _) =
                            cvar.wait_timeout(dirty, Duration::from_millis(50)).unwrap();
                        dirty = guard;
                    }
                    *dirty = false;
                }

                if !global_t.load(Ordering::Relaxed) || !running_t.load(Ordering::Relaxed) {
                    break;
                }

                let snaps = if let Ok(guard) = hermes_t.lock() {
                    Some(physical::snapshot_slots(&guard.slots))
                } else {
                    None
                };
                if let Some(snaps) = snaps {
                    if let Err(err) = output.present_snapshots(&snaps) {
                        warn!(display = %thread_id, "present failed: {err:#}");
                        // Retry automatically after a short backoff so static screens (e.g. lock
                        // screens after suspend/resume or DPMS wake) recover without waiting for
                        // new compositor frames.
                        thread::sleep(Duration::from_millis(100));
                        let (lock, cvar) = &*dirty_t;
                        if let Ok(mut d) = lock.lock() {
                            *d = true;
                            cvar.notify_one();
                        }
                    } else {
                        presents_t.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
        .with_context(|| format!("spawn present thread for display '{id}'"))?;

    match init_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = present_thread.join();
            return Err(err).with_context(|| format!("initialize graphics for display '{id}'"));
        }
        Err(_) => {
            let _ = present_thread.join();
            bail!("present thread for display '{id}' exited unexpectedly during init");
        }
    }

    info!(
        display = %id,
        card = %phys_info.card_path,
        connector = %phys_info.connector_name,
        mode = format!("{}x{}@{}Hz", phys_info.width, phys_info.height, phys_info.refresh_hz),
        layout = %active_layout_name,
        passthrough,
        "physical display active"
    );

    Ok(DisplayRuntime {
        id,
        config: cfg,
        live_configfs_group,
        passthrough,
        auto_passthrough,
        active_layout: active_layout_name,
        phys_info,
        hermes,
        running,
        dirty_signal,
        presents_total,
        cpu_fallback_active,
        present_thread: Some(present_thread),
    })
}

fn find_matching_configured_display(
    config: &VmonConfig,
    card_path: &str,
    connector_name: &str,
) -> Option<(usize, DisplayConfig)> {
    let base = card_basename(card_path);
    for (idx, disp) in config.displays.iter().enumerate() {
        let card_matches = disp.card == "auto"
            || canonical_card_path(&disp.card) == card_path
            || (base.is_some() && card_basename(&disp.card) == base);
        let conn_matches = disp.connector == connector_name;
        if card_matches && conn_matches {
            return Some((idx, disp.clone()));
        }
    }
    None
}

fn reconcile_hotplug(
    shared: &Arc<Mutex<DaemonState>>,
    topology_lock: &Arc<Mutex<()>>,
    global_running: &Arc<AtomicBool>,
) {
    let Ok(_topo_guard) = topology_lock.lock() else {
        return;
    };
    reconcile_hotplug_locked(shared, global_running);
}

fn reconcile_hotplug_locked(shared: &Arc<Mutex<DaemonState>>, global_running: &Arc<AtomicBool>) {
    // Gather open GPUs and configured displays without holding the lock across DRM probes.
    let (mut gpus, config) = {
        let Ok(state) = shared.lock() else {
            return;
        };
        let gpus: Vec<(String, Arc<GpuDevice>)> =
            state.gpus.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect();
        (gpus, state.config.clone())
    };

    // Also try opening any configured GPU card that was not open at startup (e.g. eGPU/dock or
    // secondary card that had no connected monitors when the daemon launched).
    for disp_cfg in &config.displays {
        let Ok(card_path) = resolve_auto_card_path(disp_cfg) else {
            continue;
        };
        if gpus.iter().any(|(p, _)| p == &card_path) {
            continue;
        }
        match GpuDevice::open(&card_path) {
            Ok(dev) => {
                if let Ok(mut state) = shared.lock() {
                    state.gpus.insert(card_path.clone(), Arc::clone(&dev));
                }
                gpus.push((card_path, dev));
            }
            Err(err) => {
                debug!(card = %card_path, "configured GPU still unavailable during hotplug scan: {err:#}");
            }
        }
    }

    let mut to_stop: Vec<DisplayRuntime> = Vec::new();

    for (card_path, gpu) in gpus {
        if !global_running.load(Ordering::Relaxed) {
            break;
        }
        let connected = gpu.list_connected_connectors();
        let connected_names: HashSet<String> =
            connected.iter().map(|c| c.name.clone()).collect();

        // 1. Detect disconnected active displays on this card.
        {
            let Ok(mut state) = shared.lock() else {
                continue;
            };
            let disconnected_keys: Vec<String> = state
                .displays
                .iter()
                .filter(|(_, d)| {
                    d.phys_info.card_path == card_path
                        && !connected_names.contains(&d.phys_info.connector_name)
                })
                .map(|(k, _)| k.clone())
                .collect();

            for key in disconnected_keys {
                if let Some(disp) = state.displays.remove(&key) {
                    state.display_order.retain(|k| k != &key);
                    info!(
                        display = %key,
                        card = %card_path,
                        connector = %disp.phys_info.connector_name,
                        "physical display disconnected; tearing down virtual outputs"
                    );
                    to_stop.push(disp);
                }
            }
        }

        // Stop torn-down displays outside the daemon mutex so IPC stays responsive.
        for disp in to_stop.drain(..) {
            disp.stop();
        }

        // 2. Detect newly connected displays on this card.
        let active_conns = {
            let Ok(state) = shared.lock() else {
                continue;
            };
            state.active_card_connectors(&card_path)
        };

        for conn in connected {
            if active_conns.contains(&conn.name) {
                continue;
            }
            let (cfg_idx, disp_cfg, passthrough, auto_pt, preferred_id) =
                if let Some((idx, mut matched)) =
                    find_matching_configured_display(&config, &card_path, &conn.name)
                {
                    let id = matched.effective_id(idx);
                    matched.card = card_path.clone();
                    let is_pt = matched.passthrough;
                    (idx, matched, is_pt, false, id)
                } else if config.auto_passthrough_siblings {
                    let pt = DisplayConfig::passthrough_for(&card_path, &conn.name);
                    let id = pt.effective_id(0);
                    (0, pt, true, true, id)
                } else {
                    continue;
                };

            let id = {
                let Ok(state) = shared.lock() else {
                    continue;
                };
                unique_runtime_id(&state.displays, preferred_id)
            };
            let initial_layout = disp_cfg.default_layout.clone();
            match spawn_display_runtime(
                id.clone(),
                disp_cfg,
                cfg_idx,
                Arc::clone(&gpu),
                &initial_layout,
                passthrough,
                auto_pt,
                Arc::clone(global_running),
            ) {
                Ok(runtime) => {
                    if let Ok(mut state) = shared.lock() {
                        state.display_order.push(id.clone());
                        state.displays.insert(id, runtime);
                    }
                }
                Err(err) => {
                    warn!(
                        card = %card_path,
                        connector = %conn.name,
                        "hotplug activation failed: {err:#}"
                    );
                }
            }
        }
    }
}

fn is_drm_hotplug_uevent(msg: &str) -> bool {
    if !msg.contains("SUBSYSTEM=drm") {
        return false;
    }
    msg.contains("HOTPLUG=1")
        || msg.contains("ACTION=add")
        || msg.contains("ACTION=remove")
        || msg.contains("ACTION=change")
}

fn spawn_hotplug_monitor(
    shared: Arc<Mutex<DaemonState>>,
    topology_lock: Arc<Mutex<()>>,
    running: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("vmon-hotplug".to_string())
        .spawn(move || {
            // Try binding a kernel uevent netlink socket for instant laptop dock/HDMI/DP detection;
            // fall back to lightweight periodic scanning if unavailable.
            let nl_fd = open_uevent_netlink_socket();
            let mut buf = [0u8; 4096];
            const PERIODIC_INTERVAL: Duration = Duration::from_millis(1500);
            let mut next_periodic = Instant::now() + PERIODIC_INTERVAL;

            while running.load(Ordering::Relaxed) {
                let should_scan = if let Some(fd) = nl_fd {
                    let remaining = next_periodic
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .clamp(1, 1500) as libc::c_int;
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, remaining) };
                    let mut drm_event = false;
                    if rc > 0 {
                        // Drain all queued uevents so hotplug bursts coalesce into one scan
                        // and non-DRM uevents never starve the periodic rescan timer.
                        loop {
                            let n = unsafe {
                                libc::recv(
                                    fd,
                                    buf.as_mut_ptr() as *mut libc::c_void,
                                    buf.len(),
                                    libc::MSG_DONTWAIT,
                                )
                            };
                            if n > 0 {
                                let msg = String::from_utf8_lossy(&buf[..n as usize]);
                                if is_drm_hotplug_uevent(&msg) {
                                    drm_event = true;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    let periodic_due = Instant::now() >= next_periodic;
                    if drm_event || periodic_due {
                        next_periodic = Instant::now() + PERIODIC_INTERVAL;
                        true
                    } else {
                        false
                    }
                } else {
                    thread::sleep(Duration::from_millis(1000));
                    true
                };

                if !running.load(Ordering::Relaxed) {
                    break;
                }
                if should_scan {
                    debug!("reconciling physical display hotplug state");
                    reconcile_hotplug(&shared, &topology_lock, &running);
                }
            }

            if let Some(fd) = nl_fd {
                unsafe {
                    libc::close(fd);
                }
            }
        })
        .expect("spawn hotplug monitor thread")
}

fn open_uevent_netlink_socket() -> Option<i32> {
    const NETLINK_KOBJECT_UEVENT: libc::c_int = 15;
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return None;
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    // Leave nl_pid = 0 so the kernel assigns a unique port ID without colliding with other
    // netlink sockets opened in this process.
    addr.nl_pid = 0;
    addr.nl_groups = 1; // kernel uevent multicast group
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(fd)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let config = VmonConfig::from_file(&args.config)?;

    if args.dry_run {
        for (idx, disp) in config.displays.iter().enumerate() {
            let id = disp.effective_id(idx);
            let layout = if idx == 0 {
                args.layout.as_deref().unwrap_or(&disp.default_layout)
            } else {
                &disp.default_layout
            };
            if !disp.layouts.contains_key(layout) {
                bail!("display '{id}' has unknown layout '{layout}'");
            }
            let info = PhysicalOutput::probe_only(disp)?;
            info!(
                display = %id,
                card = %info.card_path,
                connector = %info.connector_name,
                mode = format!("{}x{}@{}Hz", info.width, info.height, info.refresh_hz),
                mm = format!("{}x{}mm", info.width_mm, info.height_mm),
                layout = %layout,
                "dry-run succeeded"
            );
        }
        return Ok(());
    }

    let running = Arc::new(AtomicBool::new(true));
    {
        let running_sig = Arc::clone(&running);
        ctrlc::set_handler(move || {
            running_sig.store(false, Ordering::SeqCst);
        })
        .context("install signal handler")?;
    }

    let mut gpus: HashMap<String, Arc<GpuDevice>> = HashMap::new();
    let mut displays: BTreeMap<String, DisplayRuntime> = BTreeMap::new();
    let mut display_order: Vec<String> = Vec::new();

    // 1. Open each unique GPU card once and activate configured displays.
    for (idx, disp_cfg) in config.displays.iter().enumerate() {
        let preferred_id = disp_cfg.effective_id(idx);
        let initial_layout = if idx == 0 {
            args.layout.as_deref().unwrap_or(&disp_cfg.default_layout)
        } else {
            &disp_cfg.default_layout
        };
        if !disp_cfg.layouts.contains_key(initial_layout) {
            bail!("display '{preferred_id}' has unknown layout '{initial_layout}'");
        }

        let card_path = match resolve_auto_card_path(disp_cfg) {
            Ok(p) => p,
            Err(err) => {
                warn!(display = %preferred_id, "could not resolve DRM card: {err:#}");
                continue;
            }
        };

        let gpu = if let Some(existing) = gpus.get(&card_path) {
            Arc::clone(existing)
        } else {
            match GpuDevice::open(&card_path) {
                Ok(dev) => {
                    gpus.insert(card_path.clone(), Arc::clone(&dev));
                    dev
                }
                Err(err) => {
                    warn!(card = %card_path, "failed to open GPU device: {err:#}");
                    continue;
                }
            }
        };

        let id = unique_runtime_id(&displays, preferred_id);
        let is_pt = disp_cfg.passthrough;
        match spawn_display_runtime(
            id.clone(),
            disp_cfg.clone(),
            idx,
            gpu,
            initial_layout,
            is_pt,
            false,
            Arc::clone(&running),
        ) {
            Ok(runtime) => {
                display_order.push(id.clone());
                displays.insert(id, runtime);
            }
            Err(err) => {
                warn!(
                    display = %id,
                    card = %card_path,
                    connector = %disp_cfg.connector,
                    "configured display unavailable at startup (will retry on hotplug): {err:#}"
                );
            }
        }
    }

    // 2. Auto-expose any unconfigured connected sibling monitors on isolated cards as 1:1 passthrough.
    if config.auto_passthrough_siblings {
        let gpu_list: Vec<(String, Arc<GpuDevice>)> =
            gpus.iter().map(|(k, v)| (k.clone(), Arc::clone(v))).collect();
        for (card_path, gpu) in gpu_list {
            let active_conns: HashSet<String> = displays
                .values()
                .filter(|d| d.phys_info.card_path == card_path)
                .map(|d| d.phys_info.connector_name.clone())
                .collect();

            for conn in gpu.list_connected_connectors() {
                if active_conns.contains(&conn.name) {
                    continue;
                }
                let pt_cfg = DisplayConfig::passthrough_for(&card_path, &conn.name);
                let id = unique_runtime_id(&displays, pt_cfg.effective_id(0));
                match spawn_display_runtime(
                    id.clone(),
                    pt_cfg,
                    0,
                    Arc::clone(&gpu),
                    "fullscreen",
                    true,
                    true,
                    Arc::clone(&running),
                ) {
                    Ok(runtime) => {
                        info!(
                            display = %id,
                            card = %card_path,
                            connector = %conn.name,
                            "auto-exposed sibling monitor as 1:1 passthrough"
                        );
                        display_order.push(id.clone());
                        displays.insert(id, runtime);
                    }
                    Err(err) => {
                        warn!(
                            card = %card_path,
                            connector = %conn.name,
                            "failed to auto-expose sibling monitor: {err:#}"
                        );
                    }
                }
            }
        }
    }

    if displays.is_empty() {
        bail!("no physical displays could be activated on any configured DRM card");
    }

    let shared = Arc::new(Mutex::new(DaemonState {
        config_path: args.config.clone(),
        config: config.clone(),
        gpus,
        displays,
        display_order,
    }));
    let topology_lock = Arc::new(Mutex::new(()));

    let ipc_socket_path = PathBuf::from(&config.socket_path);
    let ipc_thread = spawn_ipc_server(
        ipc_socket_path.clone(),
        Arc::clone(&shared),
        Arc::clone(&topology_lock),
        Arc::clone(&running),
    )?;
    let hotplug_thread = spawn_hotplug_monitor(
        Arc::clone(&shared),
        Arc::clone(&topology_lock),
        Arc::clone(&running),
    );

    info!(
        socket = %ipc_socket_path.display(),
        "vmon-presenter running"
    );
    sd_notify("READY=1\nSTATUS=vmon-presenter active\n");

    while running.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
    }

    info!("shutting down vmon-presenter cleanly");
    sd_notify("STOPPING=1\n");
    let _ = fs::remove_file(&ipc_socket_path);
    let _ = ipc_thread.join();
    let _ = hotplug_thread.join();

    // Stop all display runtimes cleanly (joins present threads -> restores CRTCs -> removes configfs cards).
    let to_stop: Vec<DisplayRuntime> = {
        let mut state = shared.lock().unwrap();
        state.display_order.clear();
        let keys: Vec<String> = state.displays.keys().cloned().collect();
        keys.into_iter()
            .filter_map(|k| state.displays.remove(&k))
            .collect()
    };
    for disp in to_stop {
        disp.stop();
    }

    Ok(())
}

fn sd_notify(payload: &str) {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if !socket_path.is_empty() && !sd_notify_socket(&socket_path, payload) {
        warn!(socket = %socket_path, "failed to send sd_notify payload");
    }
}

fn sd_notify_socket(socket_path: &str, payload: &str) -> bool {
    let Ok(sock) = UnixDatagram::unbound() else {
        return false;
    };
    let send_res = if let Some(abstract_name) = socket_path.strip_prefix('@') {
        match SocketAddr::from_abstract_name(abstract_name.as_bytes()) {
            Ok(addr) => sock.send_to_addr(payload.as_bytes(), &addr),
            Err(_) => return false,
        }
    } else {
        sock.send_to(payload.as_bytes(), socket_path)
    };
    send_res.is_ok()
}

const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IPC_CLIENTS: usize = 8;

fn is_peer_authorized(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return false;
    }
    let self_uid = unsafe { libc::geteuid() };
    if cred.uid == 0 || cred.uid == self_uid {
        return true;
    }
    if let Some(vmon_gid) = lookup_group_gid("vmon") {
        if peer_in_group(cred.pid, cred.gid, vmon_gid) {
            return true;
        }
    }
    if let Some(seat_uid) = active_seat0_uid() {
        if cred.uid == seat_uid {
            return true;
        }
    }
    false
}

fn peer_in_group(pid: libc::pid_t, primary_gid: u32, target_gid: u32) -> bool {
    if primary_gid == target_gid {
        return true;
    }
    if pid <= 0 {
        return false;
    }
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    parse_proc_status_groups(&status).contains(&target_gid)
}

fn parse_proc_status_groups(status: &str) -> Vec<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Groups:"))
        .map(|rest| {
            rest.split_whitespace()
                .filter_map(|tok| tok.parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn lookup_group_gid(group_name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(group_name).ok()?;
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    let mut buf = vec![0u8; 4096];
    loop {
        let rc = unsafe {
            libc::getgrnam_r(
                cname.as_ptr(),
                &mut grp,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 65536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        return Some(grp.gr_gid);
    }
}

fn active_seat0_uid() -> Option<u32> {
    let seat = fs::read_to_string("/run/systemd/seats/seat0").ok()?;
    let session_id = seat
        .lines()
        .find_map(|l| l.strip_prefix("ACTIVE="))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))?;
    let session = fs::read_to_string(format!("/run/systemd/sessions/{session_id}")).ok()?;
    session
        .lines()
        .find_map(|l| l.strip_prefix("UID="))
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn spawn_ipc_server(
    socket_path: PathBuf,
    shared: Arc<Mutex<DaemonState>>,
    topology_lock: Arc<Mutex<()>>,
    running: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create socket dir {}", parent.display()))?;
        }
    }
    if Path::new(&socket_path).exists() {
        if UnixStream::connect(&socket_path).is_ok() {
            bail!(
                "another vmon-presenter instance is already listening on {}",
                socket_path.display()
            );
        }
        fs::remove_file(&socket_path)
            .with_context(|| format!("remove stale IPC socket {}", socket_path.display()))?;
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind IPC socket {}", socket_path.display()))?;
    listener
        .set_nonblocking(true)
        .context("set IPC socket non-blocking")?;

    // Keep the socket connectable by local users so `SO_PEERCRED` (root, self, `vmon` primary
    // or supplementary group, or active `seat0` user) enforces authorization consistently.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666));
    }

    let active_clients = Arc::new(AtomicUsize::new(0));
    let handle = thread::Builder::new()
        .name("vmon-ipc".to_string())
        .spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
                        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

                        if !is_peer_authorized(&stream) {
                            warn!("rejected unauthorized IPC client via SO_PEERCRED");
                            let _ = write_message(
                                &mut stream,
                                &IpcResponse::Error {
                                    message: "unauthorized IPC peer".to_string(),
                                },
                            );
                            continue;
                        }

                        let prev = active_clients.fetch_add(1, Ordering::AcqRel);
                        if prev >= MAX_IPC_CLIENTS {
                            active_clients.fetch_sub(1, Ordering::AcqRel);
                            let _ = write_message(
                                &mut stream,
                                &IpcResponse::Error {
                                    message: "too many concurrent IPC clients".to_string(),
                                },
                            );
                            continue;
                        }

                        let shared_c = Arc::clone(&shared);
                        let topo_c = Arc::clone(&topology_lock);
                        let running_c = Arc::clone(&running);
                        let active_c = Arc::clone(&active_clients);
                        let spawn_res = thread::Builder::new()
                            .name("vmon-ipc-conn".to_string())
                            .spawn(move || {
                                let resp = match read_message::<_, IpcRequest>(&mut stream) {
                                    Ok(req) => {
                                        handle_ipc_request(req, &shared_c, &topo_c, &running_c)
                                    }
                                    Err(err) => IpcResponse::Error {
                                        message: format!("bad request: {err}"),
                                    },
                                };
                                if let Err(err) = write_message(&mut stream, &resp) {
                                    error!("failed writing IPC response: {err}");
                                }
                                active_c.fetch_sub(1, Ordering::AcqRel);
                            });
                        if spawn_res.is_err() {
                            active_clients.fetch_sub(1, Ordering::AcqRel);
                            warn!("failed to spawn IPC client worker thread");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(err) => {
                        warn!("IPC accept error: {err}");
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })
        .context("spawn IPC server thread")?;

    Ok(handle)
}

fn display_needs_hot_restart(
    old_cfg: &DisplayConfig,
    live_configfs_group: &str,
    live_output_count: u32,
    old_passthrough: bool,
    new_cfg: &DisplayConfig,
    new_cfg_idx: usize,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if new_cfg.effective_configfs_group(new_cfg_idx) != live_configfs_group {
        reasons.push("configfs_group");
    }
    if new_cfg.virtual_driver.max_outputs > live_output_count {
        reasons.push("max_outputs");
    }
    if new_cfg.virtual_driver.hdr_enable != old_cfg.virtual_driver.hdr_enable {
        reasons.push("hdr_enable");
    }
    if new_cfg.virtual_driver.monitor_name != old_cfg.virtual_driver.monitor_name {
        reasons.push("monitor_name");
    }
    if new_cfg.virtual_driver.output_prefix != old_cfg.virtual_driver.output_prefix {
        reasons.push("output_prefix");
    }
    if new_cfg.virtual_driver.auto_physical_mm != old_cfg.virtual_driver.auto_physical_mm {
        reasons.push("auto_physical_mm");
    }
    if new_cfg.width != old_cfg.width
        || new_cfg.height != old_cfg.height
        || new_cfg.refresh_hz != old_cfg.refresh_hz
    {
        reasons.push("mode");
    }
    if new_cfg.passthrough != old_passthrough {
        reasons.push("passthrough");
    }
    reasons
}

fn match_reload_display_key(
    display_order: &[String],
    displays: &[(String, String, String)], // (key, card_path, connector_name)
    new_disp: &DisplayConfig,
    new_idx: usize,
    claimed: &HashSet<String>,
) -> Option<String> {
    let eff_id = new_disp.effective_id(new_idx);
    // 1. Exact ID match in display_order
    for key in display_order {
        if claimed.contains(key) {
            continue;
        }
        if key == &eff_id {
            return Some(key.clone());
        }
    }
    // 2. Exact (card, connector) match
    if new_disp.card != "auto" && new_disp.connector != "auto" {
        let target_canon = canonical_card_path(&new_disp.card);
        let target_base = card_basename(&new_disp.card);
        for key in display_order {
            if claimed.contains(key) {
                continue;
            }
            if let Some((_, card_path, conn_name)) = displays.iter().find(|(k, _, _)| k == key) {
                let card_match = target_canon == *card_path
                    || (target_base.is_some() && target_base == card_basename(card_path));
                if card_match && new_disp.connector == *conn_name {
                    return Some(key.clone());
                }
            }
        }
    }
    // 3. Wildcard "auto" fallback in deterministic display_order
    for key in display_order {
        if claimed.contains(key) {
            continue;
        }
        if let Some((_, card_path, conn_name)) = displays.iter().find(|(k, _, _)| k == key) {
            let card_match = new_disp.card == "auto"
                || canonical_card_path(&new_disp.card) == *card_path
                || (card_basename(&new_disp.card).is_some()
                    && card_basename(&new_disp.card) == card_basename(card_path));
            let conn_match = new_disp.connector == "auto" || new_disp.connector == *conn_name;
            if card_match && conn_match {
                return Some(key.clone());
            }
        }
    }
    None
}

fn handle_reload_config(
    shared: &Arc<Mutex<DaemonState>>,
    topology_lock: &Arc<Mutex<()>>,
    running: &Arc<AtomicBool>,
) -> IpcResponse {
    // Serialize topology changes with `vmon-hotplug` and any concurrent reload requests while
    // keeping `DaemonState` unlocked across slow DRM/EGL teardown & respawn.
    let Ok(_topo_guard) = topology_lock.lock() else {
        return IpcResponse::Error {
            message: "topology lock poisoned".to_string(),
        };
    };

    let config_path = {
        let Ok(state) = shared.lock() else {
            return IpcResponse::Error {
                message: "internal lock poisoned".to_string(),
            };
        };
        state.config_path.clone()
    };

    let new_cfg = match VmonConfig::from_file(&config_path) {
        Ok(c) => c,
        Err(err) => {
            return IpcResponse::Error {
                message: format!("failed to reload config: {err}"),
            };
        }
    };

    struct PendingRestart {
        old_key: String,
        new_key: String,
        runtime: DisplayRuntime,
        gpu: Arc<GpuDevice>,
        cfg_idx: usize,
        new_disp: DisplayConfig,
        initial_layout: String,
        reasons: Vec<&'static str>,
    }

    let mut restart_notes = Vec::new();
    let mut updated = 0usize;
    let mut pending_restarts: Vec<PendingRestart> = Vec::new();
    let mut to_remove: Vec<DisplayRuntime> = Vec::new();

    {
        let Ok(mut state) = shared.lock() else {
            return IpcResponse::Error {
                message: "internal lock poisoned".to_string(),
            };
        };
        if new_cfg.socket_path != state.config.socket_path {
            restart_notes.push("socket_path".to_string());
        }

        let snapshot_meta: Vec<(String, String, String)> = state
            .display_order
            .iter()
            .filter_map(|k| {
                state.displays.get(k).map(|d| {
                    (
                        k.clone(),
                        d.phys_info.card_path.clone(),
                        d.phys_info.connector_name.clone(),
                    )
                })
            })
            .collect();
        let display_order_snapshot = state.display_order.clone();
        let mut claimed = HashSet::new();

        for (idx, new_disp) in new_cfg.displays.iter().enumerate() {
            let Some(old_key) = match_reload_display_key(
                &display_order_snapshot,
                &snapshot_meta,
                new_disp,
                idx,
                &claimed,
            ) else {
                continue;
            };
            claimed.insert(old_key.clone());
            let desired_id = new_disp.effective_id(idx);

            let needs = state.displays.get(&old_key).map(|disp| {
                let live_outputs = disp.hermes.lock().unwrap().caps.output_count;
                display_needs_hot_restart(
                    &disp.config,
                    &disp.live_configfs_group,
                    live_outputs,
                    disp.passthrough,
                    new_disp,
                    idx,
                )
            });

            if let Some(reasons) = needs {
                if reasons.is_empty() {
                    if let Some(mut disp) = state.displays.remove(&old_key) {
                        let final_key = if desired_id != old_key
                            && !state.displays.contains_key(&desired_id)
                        {
                            for k in &mut state.display_order {
                                if k == &old_key {
                                    *k = desired_id.clone();
                                }
                            }
                            disp.id = desired_id.clone();
                            desired_id
                        } else {
                            old_key
                        };
                        disp.config.id = new_disp.id.clone();
                        disp.config.default_layout = new_disp.default_layout.clone();
                        disp.config.layout_order = new_disp.layout_order.clone();
                        disp.config.layouts = new_disp.layouts.clone();
                        disp.config.virtual_driver.max_outputs =
                            new_disp.virtual_driver.max_outputs;
                        disp.auto_passthrough = false;
                        state.displays.insert(final_key, disp);
                        updated += 1;
                    }
                } else if let Some(old_rt) = state.displays.remove(&old_key) {
                    if let Some(gpu) = state.gpus.get(&old_rt.phys_info.card_path).cloned() {
                        let mut pinned = new_disp.clone();
                        pinned.card = old_rt.phys_info.card_path.clone();
                        pinned.connector = old_rt.phys_info.connector_name.clone();
                        let initial_layout = if pinned.passthrough {
                            "fullscreen".to_string()
                        } else if pinned.layouts.contains_key(&old_rt.active_layout) {
                            old_rt.active_layout.clone()
                        } else {
                            pinned.default_layout.clone()
                        };
                        let new_key = if desired_id != old_key
                            && !state.displays.contains_key(&desired_id)
                        {
                            for k in &mut state.display_order {
                                if k == &old_key {
                                    *k = desired_id.clone();
                                }
                            }
                            desired_id
                        } else {
                            old_key.clone()
                        };
                        pending_restarts.push(PendingRestart {
                            old_key,
                            new_key,
                            runtime: old_rt,
                            gpu,
                            cfg_idx: idx,
                            new_disp: pinned,
                            initial_layout,
                            reasons,
                        });
                    } else {
                        // Unexpected: GPU missing from map; restore runtime and warn.
                        restart_notes.push(format!("{old_key}:{}", reasons.join("+")));
                        state.displays.insert(old_key, old_rt);
                    }
                }
            }
        }

        // Reconcile active displays that are no longer claimed by `new_cfg.displays`:
        // - If `auto_passthrough_siblings` is disabled, tear down all unclaimed displays.
        // - If an unclaimed display was previously explicitly configured (not an auto-passthrough
        //   sibling), stop it so `reconcile_hotplug_locked` re-exposes it cleanly as 1:1 passthrough.
        let unclaimed_keys: Vec<String> = state
            .display_order
            .iter()
            .filter(|k| !claimed.contains(*k))
            .cloned()
            .collect();
        for key in unclaimed_keys {
            let should_stop = state
                .displays
                .get(&key)
                .map(|d| !new_cfg.auto_passthrough_siblings || !d.auto_passthrough)
                .unwrap_or(false);
            if should_stop {
                if let Some(disp) = state.displays.remove(&key) {
                    state.display_order.retain(|k| k != &key);
                    to_remove.push(disp);
                }
            }
        }

        state.config = new_cfg;
    }

    let removed = to_remove.len();
    for disp in to_remove {
        info!(
            display = %disp.id,
            "stopping removed/unconfigured display during reload"
        );
        disp.stop();
    }

    // Hot-restart affected displays outside the daemon mutex so untouched displays and IPC stay responsive.
    let mut restarted = 0usize;
    let mut restart_errors = Vec::new();
    for item in pending_restarts {
        info!(
            display = %item.new_key,
            old_display = %item.old_key,
            reasons = %item.reasons.join(","),
            "hot-restarting display runtime for updated configuration"
        );
        item.runtime.stop();
        let is_pt = item.new_disp.passthrough;
        match spawn_display_runtime(
            item.new_key.clone(),
            item.new_disp,
            item.cfg_idx,
            item.gpu,
            &item.initial_layout,
            is_pt,
            false,
            Arc::clone(running),
        ) {
            Ok(new_rt) => {
                if let Ok(mut state) = shared.lock() {
                    if !state.display_order.contains(&item.new_key) {
                        state.display_order.push(item.new_key.clone());
                    }
                    state.displays.insert(item.new_key, new_rt);
                }
                restarted += 1;
            }
            Err(err) => {
                warn!(
                    display = %item.new_key,
                    "hot-restart failed during reload (hotplug will retry): {err:#}"
                );
                if let Ok(mut state) = shared.lock() {
                    state.display_order.retain(|k| k != &item.new_key);
                }
                restart_errors.push(format!("{}: {err:#}", item.new_key));
            }
        }
    }

    // Trigger hotplug reconciliation for any newly configured GPUs/connectors or downgraded siblings.
    reconcile_hotplug_locked(shared, running);

    if !restart_errors.is_empty() {
        return IpcResponse::Error {
            message: format!(
                "reloaded {}, updated {updated}, restarted {restarted}, removed {removed}, but failed hot-restarting: {}",
                config_path.display(),
                restart_errors.join("; ")
            ),
        };
    }

    let mut summary = format!(
        "reloaded {} ({updated} updated, {restarted} hot-restarted{})",
        config_path.display(),
        if removed > 0 {
            format!(", {removed} removed")
        } else {
            String::new()
        }
    );
    if !restart_notes.is_empty() {
        let note = restart_notes.join(", ");
        warn!("config reloaded; daemon restart required for: {note}");
        summary.push_str(&format!("; restart required for: {note}"));
    }
    IpcResponse::Ok { message: summary }
}

fn handle_ipc_request(
    req: IpcRequest,
    shared: &Arc<Mutex<DaemonState>>,
    topology_lock: &Arc<Mutex<()>>,
    running: &Arc<AtomicBool>,
) -> IpcResponse {
    if matches!(req, IpcRequest::ReloadConfig) {
        return handle_reload_config(shared, topology_lock, running);
    }
    let Ok(mut state) = shared.lock() else {
        return IpcResponse::Error {
            message: "internal lock poisoned".to_string(),
        };
    };

    match req {
        IpcRequest::Status => {
            let displays: Vec<DisplayStatus> = state
                .display_order
                .iter()
                .filter_map(|k| state.displays.get(k).map(DisplayRuntime::status))
                .collect();
            if let Some(primary) = displays.first().cloned() {
                IpcResponse::Status {
                    physical_card: primary.physical_card,
                    physical_connector: primary.physical_connector,
                    physical_width: primary.physical_width,
                    physical_height: primary.physical_height,
                    physical_refresh_hz: primary.physical_refresh_hz,
                    active_layout: primary.active_layout,
                    hermes_card: primary.hermes_card,
                    hermes_render_node: primary.hermes_render_node,
                    presents_total: primary.presents_total,
                    max_outputs: primary.max_outputs,
                    outputs: primary.outputs,
                    displays,
                }
            } else {
                // Keep daemon visibly online even while all physical displays are temporarily
                // disconnected (e.g. monitor sleep, cable swap, or KVM switch).
                IpcResponse::Status {
                    physical_card: String::new(),
                    physical_connector: String::new(),
                    physical_width: 0,
                    physical_height: 0,
                    physical_refresh_hz: 0,
                    active_layout: String::new(),
                    hermes_card: String::new(),
                    hermes_render_node: String::new(),
                    presents_total: 0,
                    max_outputs: 0,
                    outputs: Vec::new(),
                    displays,
                }
            }
        }
        IpcRequest::ListLayouts { display } => {
            let key = match state.find_display_key(display.as_deref()) {
                Ok(k) => k,
                Err(e) => {
                    return IpcResponse::Error {
                        message: e.to_string(),
                    }
                }
            };
            let Some(disp) = state.displays.get(&key) else {
                return IpcResponse::Error {
                    message: format!("display '{key}' not found"),
                };
            };
            let (pw, ph) = (disp.phys_info.width, disp.phys_info.height);
            let layouts = disp
                .config
                .ordered_layout_names()
                .into_iter()
                .filter_map(|name| {
                    let prof = disp.config.layouts.get(&name)?;
                    let resolved = prof.resolved(pw, ph);
                    Some(LayoutSummary {
                        active: name == disp.active_layout,
                        name,
                        description: resolved.description,
                        monitor_count: resolved.monitors.len(),
                        monitors: resolved.monitors,
                    })
                })
                .collect();
            IpcResponse::Layouts {
                display: Some(key),
                active_layout: disp.active_layout.clone(),
                layouts,
            }
        }
        IpcRequest::SetLayout { name, display } => {
            let key = match state.find_display_key(display.as_deref()) {
                Ok(k) => k,
                Err(e) => {
                    return IpcResponse::Error {
                        message: e.to_string(),
                    }
                }
            };
            let Some(disp) = state.displays.get_mut(&key) else {
                return IpcResponse::Error {
                    message: format!("display '{key}' not found"),
                };
            };
            let Some(raw_profile) = disp.config.layouts.get(&name).cloned() else {
                return IpcResponse::Error {
                    message: format!("display '{key}' has unknown layout '{name}'"),
                };
            };
            let profile = raw_profile.resolved(disp.phys_info.width, disp.phys_info.height);
            let mut hermes = disp.hermes.lock().unwrap();
            let max_outputs = effective_max_outputs(&hermes, &disp.config) as usize;
            if profile.monitors.len() > max_outputs {
                return IpcResponse::Error {
                    message: format!(
                        "layout '{name}' defines {} monitors, exceeding live max_outputs ({max_outputs}) on '{key}'",
                        profile.monitors.len()
                    ),
                };
            }
            if let Err(err) = disp.config.validate_layout(
                &name,
                &profile,
                disp.phys_info.width,
                disp.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            match hermes.apply_layout(&profile, disp.phys_info.refresh_hz) {
                Ok(()) => {
                    drop(hermes);
                    disp.active_layout = name.clone();
                    disp.passthrough = false;
                    IpcResponse::Ok {
                        message: format!("switched display '{key}' to layout '{name}'"),
                    }
                }
                Err(err) => {
                    warn!(display = %key, "failed to apply layout '{name}': {err:#}");
                    IpcResponse::Error {
                        message: format!("failed to apply layout '{name}' on '{key}': {err:#}"),
                    }
                }
            }
        }
        IpcRequest::ApplyCustom {
            monitors,
            name,
            display,
        } => {
            let key = match state.find_display_key(display.as_deref()) {
                Ok(k) => k,
                Err(e) => {
                    return IpcResponse::Error {
                        message: e.to_string(),
                    }
                }
            };
            let Some(disp) = state.displays.get_mut(&key) else {
                return IpcResponse::Error {
                    message: format!("display '{key}' not found"),
                };
            };
            let requested_label = name
                .as_deref()
                .map(str::trim)
                .filter(|s| is_clean_single_line(s));
            let active_label = requested_label.unwrap_or("custom").to_string();
            let raw_profile = LayoutProfile {
                description: if requested_label.is_some() {
                    format!("user profile '{active_label}'")
                } else {
                    "ad-hoc custom layout".to_string()
                },
                monitors,
            };
            let profile = raw_profile.resolved(disp.phys_info.width, disp.phys_info.height);
            let mut hermes = disp.hermes.lock().unwrap();
            let max_outputs = effective_max_outputs(&hermes, &disp.config) as usize;
            if profile.monitors.len() > max_outputs {
                return IpcResponse::Error {
                    message: format!(
                        "custom layout defines {} monitors, exceeding live max_outputs ({max_outputs}) on '{key}'",
                        profile.monitors.len()
                    ),
                };
            }
            if let Err(err) = disp.config.validate_layout(
                &active_label,
                &profile,
                disp.phys_info.width,
                disp.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            match hermes.apply_layout(&profile, disp.phys_info.refresh_hz) {
                Ok(()) => {
                    drop(hermes);
                    disp.active_layout = active_label.clone();
                    disp.passthrough = false;
                    IpcResponse::Ok {
                        message: format!(
                            "applied layout '{active_label}' on '{key}' with {} virtual monitors",
                            profile.monitors.len()
                        ),
                    }
                }
                Err(err) => {
                    warn!(display = %key, "failed to apply custom layout: {err:#}");
                    IpcResponse::Error {
                        message: format!("failed to apply custom layout on '{key}': {err:#}"),
                    }
                }
            }
        }
        IpcRequest::SplitMonitor {
            target,
            direction,
            ratio,
            display,
        } => {
            let key = match state.find_display_key(display.as_deref()) {
                Ok(k) => k,
                Err(e) => {
                    return IpcResponse::Error {
                        message: e.to_string(),
                    }
                }
            };
            let Some(disp) = state.displays.get_mut(&key) else {
                return IpcResponse::Error {
                    message: format!("display '{key}' not found"),
                };
            };
            let mut hermes = disp.hermes.lock().unwrap();
            let current: Vec<VirtualMonitorRect> =
                hermes.slots.iter().map(|s| s.rect.clone()).collect();
            let max_outputs = effective_max_outputs(&hermes, &disp.config) as usize;
            let (orig_name, monitors) = match split_monitor_in_list(
                &current,
                &target,
                direction,
                ratio.unwrap_or(0.5),
                max_outputs,
            ) {
                Ok(res) => res,
                Err(err) => {
                    return IpcResponse::Error {
                        message: err.to_string(),
                    };
                }
            };
            let profile = LayoutProfile {
                description: format!("split '{orig_name}' {:?}", direction),
                monitors,
            };
            if let Err(err) = disp.config.validate_layout(
                "custom",
                &profile,
                disp.phys_info.width,
                disp.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            match hermes.apply_layout(&profile, disp.phys_info.refresh_hz) {
                Ok(()) => {
                    drop(hermes);
                    disp.active_layout = "custom".to_string();
                    disp.passthrough = false;
                    IpcResponse::Ok {
                        message: format!(
                            "split '{orig_name}' on '{key}' into {} virtual monitors total",
                            profile.monitors.len()
                        ),
                    }
                }
                Err(err) => IpcResponse::Error {
                    message: format!("failed to split monitor '{orig_name}' on '{key}': {err:#}"),
                },
            }
        }
        IpcRequest::ReloadConfig => unreachable!("handled above before locking DaemonState"),
        IpcRequest::Shutdown => {
            running.store(false, Ordering::SeqCst);
            IpcResponse::Ok {
                message: "shutting down".to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_state() -> Arc<Mutex<DaemonState>> {
        let cfg = VmonConfig {
            socket_path: vmon_core::config::DEFAULT_SOCKET_PATH.to_string(),
            auto_passthrough_siblings: true,
            displays: vec![DisplayConfig::passthrough_for("/dev/dri/card1", "DP-1")],
        };
        Arc::new(Mutex::new(DaemonState {
            config_path: PathBuf::from("/etc/vmon/config.toml"),
            config: cfg,
            gpus: HashMap::new(),
            displays: BTreeMap::new(),
            display_order: Vec::new(),
        }))
    }

    #[test]
    fn status_succeeds_with_empty_displays_when_temporarily_disconnected() {
        let shared = empty_state();
        let topo = Arc::new(Mutex::new(()));
        let running = Arc::new(AtomicBool::new(true));
        let resp = handle_ipc_request(IpcRequest::Status, &shared, &topo, &running);
        match resp {
            IpcResponse::Status { displays, .. } => assert!(displays.is_empty()),
            other => panic!("expected Status with empty displays, got {other:?}"),
        }
    }

    #[test]
    fn shutdown_flips_running_flag() {
        let shared = empty_state();
        let topo = Arc::new(Mutex::new(()));
        let running = Arc::new(AtomicBool::new(true));
        let resp = handle_ipc_request(IpcRequest::Shutdown, &shared, &topo, &running);
        assert!(matches!(resp, IpcResponse::Ok { .. }));
        assert!(!running.load(Ordering::SeqCst));
    }

    #[test]
    fn display_needs_hot_restart_detects_hardware_configfs_and_passthrough_changes() {
        let old_cfg = DisplayConfig::passthrough_for("/dev/dri/card1", "DP-1");
        let live_group = old_cfg.effective_configfs_group(0);
        let mut new_cfg = old_cfg.clone();
        // Layout-only change needs no hot-restart.
        new_cfg.default_layout = "fullscreen".to_string();
        assert!(display_needs_hot_restart(&old_cfg, &live_group, 1, true, &new_cfg, 0).is_empty());

        // Toggling passthrough -> split, raising max_outputs, changing HDR & configfs_group.
        new_cfg.passthrough = false;
        new_cfg.virtual_driver.max_outputs = 4;
        new_cfg.virtual_driver.hdr_enable = false;
        new_cfg.virtual_driver.configfs_group = "vmon-custom-group".to_string();
        let reasons = display_needs_hot_restart(&old_cfg, &live_group, 1, true, &new_cfg, 0);
        assert!(reasons.contains(&"configfs_group"));
        assert!(reasons.contains(&"max_outputs"));
        assert!(reasons.contains(&"hdr_enable"));
        assert!(reasons.contains(&"passthrough"));
    }

    #[test]
    fn parses_supplementary_groups_and_drm_hotplug_uevents() {
        let sample = "Name:\tvmonctl\nUid:\t1000\t1000\nGroups:\t10 100 985 1000 \n";
        assert_eq!(parse_proc_status_groups(sample), vec![10, 100, 985, 1000]);

        assert!(is_drm_hotplug_uevent("ACTION=change\0SUBSYSTEM=drm\0HOTPLUG=1\0"));
        assert!(is_drm_hotplug_uevent("ACTION=add\0SUBSYSTEM=drm\0DEVNAME=dri/card2\0"));
        assert!(is_drm_hotplug_uevent("ACTION=remove\0SUBSYSTEM=drm\0DEVNAME=dri/card2\0"));
        assert!(!is_drm_hotplug_uevent("ACTION=change\0SUBSYSTEM=power_supply\0"));
    }

    #[test]
    fn sd_notify_socket_delivers_readiness_datagram() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sock_path = std::env::temp_dir().join(format!(
            "vmon-sd-notify-{}-{nanos}.sock",
            std::process::id()
        ));
        let rx = UnixDatagram::bind(&sock_path).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

        assert!(sd_notify_socket(sock_path.to_str().unwrap(), "READY=1\n"));
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1\n");

        let _ = fs::remove_file(&sock_path);
    }

    #[test]
    fn match_reload_display_key_is_deterministic_and_avoids_double_matching() {
        let order = vec!["card1:DP-1".to_string(), "card0:eDP-1".to_string()];
        let meta = vec![
            ("card1:DP-1".to_string(), "/dev/dri/card1".to_string(), "DP-1".to_string()),
            ("card0:eDP-1".to_string(), "/dev/dri/card0".to_string(), "eDP-1".to_string()),
        ];
        let mut claimed = HashSet::new();
        let mut auto_disp = DisplayConfig::passthrough_for("auto", "auto");
        auto_disp.id = Some("primary".to_string());
        let first = match_reload_display_key(&order, &meta, &auto_disp, 0, &claimed).unwrap();
        assert_eq!(first, "card1:DP-1");
        claimed.insert(first);

        let second_disp = DisplayConfig::passthrough_for("/dev/dri/card0", "eDP-1");
        let second = match_reload_display_key(&order, &meta, &second_disp, 1, &claimed).unwrap();
        assert_eq!(second, "card0:eDP-1");
    }
}
