mod gles;
mod hermes;
mod physical;

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{error, info, warn};

use vmon_core::config::{LayoutProfile, VirtualMonitorRect, VmonConfig};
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

        if let Ok(guard) = shared.lock() {
            if let Err(err) = physical.present(&guard.hermes.slots) {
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

fn spawn_ipc_server(
    socket_path: PathBuf,
    shared: Arc<Mutex<RuntimeState>>,
    running: Arc<AtomicBool>,
    dirty_signal: Arc<(Mutex<bool>, Condvar)>,
) -> Result<thread::JoinHandle<()>> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create socket dir {}", parent.display()))?;
    }
    if Path::new(&socket_path).exists() {
        let _ = fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("bind IPC socket {}", socket_path.display()))?;
    listener
        .set_nonblocking(true)
        .context("set IPC socket non-blocking")?;

    // Allow local desktop users to control layout switching via vmonctl.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666));
    }

    let handle = thread::Builder::new()
        .name("vmon-ipc".to_string())
        .spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let resp = match read_message::<_, IpcRequest>(&mut stream) {
                            Ok(req) => handle_ipc_request(req, &shared, &running, &dirty_signal),
                            Err(err) => IpcResponse::Error {
                                message: format!("bad request: {err}"),
                            },
                        };
                        if let Err(err) = write_message(&mut stream, &resp) {
                            error!("failed writing IPC response: {err}");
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
        IpcRequest::ApplyCustom { monitors } => {
            let profile = LayoutProfile {
                description: "ad-hoc custom layout".to_string(),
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
                            "applied custom layout with {} virtual monitors",
                            profile.monitors.len()
                        ),
                    }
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
            let (orig_name, monitors) =
                match split_monitor_in_list(&current, &target, direction, ratio.unwrap_or(0.5)) {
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
                let count = new_cfg.layouts.len();
                state.config = new_cfg;
                IpcResponse::Ok {
                    message: format!(
                        "reloaded {} ({count} layouts available)",
                        state.config_path.display()
                    ),
                }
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
