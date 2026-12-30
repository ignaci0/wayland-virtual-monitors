mod gles;
mod hermes;
mod physical;

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{error, info, warn};

use vmon_core::config::{
    is_clean_single_line, LayoutProfile, VirtualMonitorRect, VmonConfig, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::ipc::{
    read_message, write_message, IpcRequest, IpcResponse, LayoutSummary, OutputStatus,
};
use vmon_core::layout::split_monitor_in_list;

use crate::hermes::HermesBackend;
use crate::physical::PhysicalDisplay;

#[derive(Debug, Parser)]
#[command(
    name = "vmon-presenter",
    about = "DE/WM-agnostic Wayland virtual monitor KMS presenter daemon"
)]
struct Args {
    /// Path to vmon TOML configuration file
    #[arg(short, long, default_value = "/etc/vmon/config.toml")]
    config: PathBuf,

    /// Optional initial layout override
    #[arg(short, long)]
    layout: Option<String>,

    /// Probe physical display and validate config without taking DRM master
    #[arg(long)]
    dry_run: bool,
}

struct RuntimeState {
    config_path: PathBuf,
    config: VmonConfig,
    active_layout: String,
    hermes: HermesBackend,
    phys_info: physical::PhysicalInfo,
    presents_total: Arc<AtomicU64>,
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
    let initial_layout = args
        .layout
        .unwrap_or_else(|| config.default_layout.clone());

    if !config.layouts.contains_key(&initial_layout) {
        anyhow::bail!("unknown layout '{initial_layout}'");
    }

    if args.dry_run {
        let info = PhysicalDisplay::probe_only(&config.physical)?;
        info!(
            card = %info.card_path,
            connector = %info.connector_name,
            mode = format!("{}x{}@{}Hz", info.width, info.height, info.refresh_hz),
            layout = %initial_layout,
            "dry-run succeeded"
        );
        return Ok(());
    }

    let running = Arc::new(AtomicBool::new(true));
    let dirty_signal = Arc::new((Mutex::new(true), Condvar::new()));

    {
        let running_sig = Arc::clone(&running);
        let dirty_sig = Arc::clone(&dirty_signal);
        ctrlc::set_handler(move || {
            running_sig.store(false, Ordering::SeqCst);
            let (lock, cvar) = &*dirty_sig;
            if let Ok(mut d) = lock.lock() {
                *d = true;
                cvar.notify_all();
            }
        })
        .context("install signal handler")?;
    }

    let mut physical = PhysicalDisplay::open(&config.physical, config.virtual_driver.hdr_enable)?;
    let phys_info = physical.info.clone();

    let mut hermes = HermesBackend::init(&config.virtual_driver, Arc::clone(&dirty_signal))?;
    let layout_profile = config.layouts[&initial_layout].resolved(phys_info.width, phys_info.height);
    hermes.apply_layout(&layout_profile, phys_info.refresh_hz)?;

    let presents_total = Arc::new(AtomicU64::new(0));
    let shared = Arc::new(Mutex::new(RuntimeState {
        config_path: args.config.clone(),
        config: config.clone(),
        active_layout: initial_layout.clone(),
        hermes,
        phys_info,
        presents_total: Arc::clone(&presents_total),
    }));

    let ipc_socket_path = PathBuf::from(&config.socket_path);
    let ipc_thread = spawn_ipc_server(
        ipc_socket_path.clone(),
        Arc::clone(&shared),
        Arc::clone(&running),
        Arc::clone(&dirty_signal),
    )?;

    info!(
        layout = %initial_layout,
        socket = %ipc_socket_path.display(),
        "vmon-presenter running"
    );

    // Main present loop: wakes on virtual frame/cursor arrival and presents to physical ultrawide.
    while running.load(Ordering::Relaxed) {
        {
            let (lock, cvar) = &*dirty_signal;
            let mut dirty = lock.lock().unwrap();
            while !*dirty && running.load(Ordering::Relaxed) {
                let (guard, _) = cvar.wait_timeout(dirty, Duration::from_millis(50)).unwrap();
                dirty = guard;
            }
            *dirty = false;
        }

        if !running.load(Ordering::Relaxed) {
            break;
        }

        let snaps = if let Ok(guard) = shared.lock() {
            Some(physical::snapshot_slots(&guard.hermes.slots))
        } else {
            None
        };
        if let Some(snaps) = snaps {
            if let Err(err) = physical.present_snapshots(&snaps) {
                warn!("present failed: {err:#}");
            } else {
                presents_total.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    info!("shutting down vmon-presenter cleanly");
    let _ = fs::remove_file(&ipc_socket_path);
    let _ = ipc_thread.join();
    Ok(())
}

const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IPC_CLIENTS: usize = 8;

/// Check whether the peer connected to `stream` is authorized using `SO_PEERCRED`.
/// Allows root (uid 0), the daemon's own euid, members of the `vmon` group (if present),
/// and the active local `seat0` session owner recorded by systemd-logind.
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
        if cred.gid == vmon_gid {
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

fn lookup_group_gid(group_name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(group_name).ok()?;
    let gr = unsafe { libc::getgrnam(cname.as_ptr()) };
    if gr.is_null() {
        None
    } else {
        Some(unsafe { (*gr).gr_gid })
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
    shared: Arc<Mutex<RuntimeState>>,
    running: Arc<AtomicBool>,
    dirty_signal: Arc<(Mutex<bool>, Condvar)>,
) -> Result<thread::JoinHandle<()>> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create socket dir {}", parent.display()))?;
        }
    }
    if Path::new(&socket_path).exists() {
        // Avoid deleting a live sibling instance's socket; only unlink stale sockets.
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

    // If a dedicated `vmon` group exists, tighten socket to 0o660 owned by that group;
    // otherwise allow local connect and enforce strict SO_PEERCRED authorization per client.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(gid) = lookup_group_gid("vmon") {
            if let Ok(cpath) = std::ffi::CString::new(socket_path.to_string_lossy().as_bytes()) {
                let _ = unsafe { libc::chown(cpath.as_ptr(), u32::MAX, gid) };
            }
            let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o660));
        } else {
            let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666));
        }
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
                        let running_c = Arc::clone(&running);
                        let dirty_c = Arc::clone(&dirty_signal);
                        let active_c = Arc::clone(&active_clients);
                        let spawn_res = thread::Builder::new()
                            .name("vmon-ipc-conn".to_string())
                            .spawn(move || {
                                let resp = match read_message::<_, IpcRequest>(&mut stream) {
                                    Ok(req) => {
                                        handle_ipc_request(req, &shared_c, &running_c, &dirty_c)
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

fn effective_max_outputs(state: &RuntimeState) -> u32 {
    state
        .hermes
        .caps
        .output_count
        .min(state.config.virtual_driver.max_outputs)
        .min(MAX_VIRTUAL_OUTPUTS)
}

fn handle_ipc_request(
    req: IpcRequest,
    shared: &Arc<Mutex<RuntimeState>>,
    running: &Arc<AtomicBool>,
    dirty_signal: &Arc<(Mutex<bool>, Condvar)>,
) -> IpcResponse {
    let Ok(mut state) = shared.lock() else {
        return IpcResponse::Error {
            message: "internal lock poisoned".to_string(),
        };
    };

    match req {
        IpcRequest::Status => {
            let outputs = state
                .hermes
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

            IpcResponse::Status {
                physical_card: state.phys_info.card_path.clone(),
                physical_connector: state.phys_info.connector_name.clone(),
                physical_width: state.phys_info.width,
                physical_height: state.phys_info.height,
                physical_refresh_hz: state.phys_info.refresh_hz,
                active_layout: state.active_layout.clone(),
                hermes_card: state.hermes.card_node.clone(),
                hermes_render_node: state.hermes.render_node.clone(),
                presents_total: state.presents_total.load(Ordering::Relaxed),
                max_outputs: effective_max_outputs(&state),
                outputs,
            }
        }
        IpcRequest::ListLayouts => {
            let (pw, ph) = (state.phys_info.width, state.phys_info.height);
            let layouts = state
                .config
                .ordered_layout_names()
                .into_iter()
                .filter_map(|name| {
                    let prof = state.config.layouts.get(&name)?;
                    let resolved = prof.resolved(pw, ph);
                    Some(LayoutSummary {
                        active: name == state.active_layout,
                        name,
                        description: resolved.description,
                        monitor_count: resolved.monitors.len(),
                        monitors: resolved.monitors,
                    })
                })
                .collect();
            IpcResponse::Layouts {
                active_layout: state.active_layout.clone(),
                layouts,
            }
        }
        IpcRequest::SetLayout { name } => {
            let Some(raw_profile) = state.config.layouts.get(&name).cloned() else {
                return IpcResponse::Error {
                    message: format!("unknown layout '{name}'"),
                };
            };
            let profile = raw_profile.resolved(state.phys_info.width, state.phys_info.height);
            let max_outputs = effective_max_outputs(&state) as usize;
            if profile.monitors.len() > max_outputs {
                return IpcResponse::Error {
                    message: format!(
                        "layout '{name}' defines {} monitors, exceeding live max_outputs ({max_outputs})",
                        profile.monitors.len()
                    ),
                };
            }
            if let Err(err) = state.config.validate_layout(
                &name,
                &profile,
                state.phys_info.width,
                state.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            let refresh = state.phys_info.refresh_hz;
            match state.hermes.apply_layout(&profile, refresh) {
                Ok(()) => {
                    state.active_layout = name.clone();
                    IpcResponse::Ok {
                        message: format!("switched active layout to '{name}'"),
                    }
                }
                Err(err) => {
                    warn!("failed to apply layout '{name}': {err:#}");
                    IpcResponse::Error {
                        message: format!("failed to apply layout '{name}': {err:#}"),
                    }
                }
            }
        }
        IpcRequest::ApplyCustom { monitors, name } => {
            let requested_label = name
                .as_deref()
                .map(str::trim)
                .filter(|s| is_clean_single_line(s));
            let active_label = requested_label.unwrap_or("custom").to_string();
            let profile = LayoutProfile {
                description: if requested_label.is_some() {
                    format!("user profile '{active_label}'")
                } else {
                    "ad-hoc custom layout".to_string()
                },
                monitors,
            };
            let max_outputs = effective_max_outputs(&state) as usize;
            if profile.monitors.len() > max_outputs {
                return IpcResponse::Error {
                    message: format!(
                        "custom layout defines {} monitors, exceeding live max_outputs ({max_outputs})",
                        profile.monitors.len()
                    ),
                };
            }
            if let Err(err) = state.config.validate_layout(
                &active_label,
                &profile,
                state.phys_info.width,
                state.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            let refresh = state.phys_info.refresh_hz;
            match state.hermes.apply_layout(&profile, refresh) {
                Ok(()) => {
                    state.active_layout = active_label.clone();
                    let msg = if requested_label.is_some() {
                        format!(
                            "applied layout '{active_label}' with {} virtual monitors",
                            profile.monitors.len()
                        )
                    } else {
                        format!(
                            "applied custom layout with {} virtual monitors",
                            profile.monitors.len()
                        )
                    };
                    IpcResponse::Ok { message: msg }
                }
                Err(err) => {
                    warn!("failed to apply custom layout: {err:#}");
                    IpcResponse::Error {
                        message: format!("failed to apply custom layout: {err:#}"),
                    }
                }
            }
        }
        IpcRequest::SplitMonitor {
            target,
            direction,
            ratio,
        } => {
            let current: Vec<VirtualMonitorRect> = state
                .hermes
                .slots
                .iter()
                .map(|s| s.rect.clone())
                .collect();
            let max_outputs = effective_max_outputs(&state) as usize;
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
            if let Err(err) = state.config.validate_layout(
                "custom",
                &profile,
                state.phys_info.width,
                state.phys_info.height,
            ) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }

            let refresh = state.phys_info.refresh_hz;
            match state.hermes.apply_layout(&profile, refresh) {
                Ok(()) => {
                    state.active_layout = "custom".to_string();
                    IpcResponse::Ok {
                        message: format!(
                            "split '{orig_name}' into {} virtual monitors total",
                            profile.monitors.len()
                        ),
                    }
                }
                Err(err) => IpcResponse::Error {
                    message: format!("failed to split monitor '{orig_name}': {err:#}"),
                },
            }
        }
        IpcRequest::ReloadConfig => match VmonConfig::from_file(&state.config_path) {
            Ok(new_cfg) => {
                let live_outputs = state.hermes.caps.output_count;
                if new_cfg.virtual_driver.max_outputs > live_outputs {
                    return IpcResponse::Error {
                        message: format!(
                            "cannot reload: virtual_driver.max_outputs ({}) exceeds live Hermes-KMS output_count ({live_outputs}); restart vmon-presenter",
                            new_cfg.virtual_driver.max_outputs
                        ),
                    };
                }
                let mut restart_fields = Vec::new();
                if new_cfg.socket_path != state.config.socket_path {
                    restart_fields.push("socket_path");
                }
                if new_cfg.physical.card != state.config.physical.card
                    || new_cfg.physical.connector != state.config.physical.connector
                    || new_cfg.physical.width != state.config.physical.width
                    || new_cfg.physical.height != state.config.physical.height
                    || new_cfg.physical.refresh_hz != state.config.physical.refresh_hz
                {
                    restart_fields.push("physical.*");
                }
                if new_cfg.virtual_driver.hdr_enable != state.config.virtual_driver.hdr_enable {
                    restart_fields.push("virtual_driver.hdr_enable");
                }
                if new_cfg.virtual_driver.configfs_group
                    != state.config.virtual_driver.configfs_group
                {
                    restart_fields.push("virtual_driver.configfs_group");
                }
                if new_cfg.virtual_driver.max_outputs != state.config.virtual_driver.max_outputs {
                    restart_fields.push("virtual_driver.max_outputs");
                }
                if new_cfg.virtual_driver.monitor_name != state.config.virtual_driver.monitor_name {
                    restart_fields.push("virtual_driver.monitor_name");
                }
                if new_cfg.virtual_driver.output_prefix != state.config.virtual_driver.output_prefix
                {
                    restart_fields.push("virtual_driver.output_prefix");
                }

                let count = new_cfg.layouts.len();
                state.config = new_cfg;
                let msg = if restart_fields.is_empty() {
                    format!(
                        "reloaded {} ({count} layouts available)",
                        state.config_path.display()
                    )
                } else {
                    let note = restart_fields.join(", ");
                    warn!("config reloaded; restart required for: {note}");
                    format!(
                        "reloaded {} ({count} layouts available; restart required to apply: {note})",
                        state.config_path.display()
                    )
                };
                IpcResponse::Ok { message: msg }
            }
            Err(err) => IpcResponse::Error {
                message: format!("failed to reload config: {err}"),
            },
        },
        IpcRequest::Shutdown => {
            running.store(false, Ordering::SeqCst);
            let (lock, cvar) = &**dirty_signal;
            if let Ok(mut d) = lock.lock() {
                *d = true;
                cvar.notify_all();
            }
            IpcResponse::Ok {
                message: "shutting down".to_string(),
            }
        }
    }
}
