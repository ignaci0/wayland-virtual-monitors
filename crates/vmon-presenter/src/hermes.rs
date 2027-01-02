use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};

use vmon_core::config::{
    is_valid_configfs_group, is_valid_monitor_name, is_valid_output_prefix, LayoutProfile,
    VirtualDriverConfig, VirtualMonitorRect,
};
use vmon_core::hermes_uapi::*;

const CONFIGFS_ROOT: &str = "/sys/kernel/config/hermes-kms";

#[derive(Debug)]
pub struct CapturedFrame {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    #[allow(dead_code)]
    pub plane_count: u32,
    pub pitch: [u32; 4],
    pub offset: [u32; 4],
    pub dma_buf_fds: Vec<OwnedFd>,
    pub sync_file_fd: Option<OwnedFd>,
    pub colorspace: u32,
    pub hdr_valid: bool,
    pub hdr_metadata: [u8; 32],
}

#[derive(Debug)]
pub struct CapturedCursor {
    pub sequence: u64,
    #[allow(dead_code)]
    pub image_sequence: u64,
    pub visible: bool,
    pub crtc_x: i32,
    pub crtc_y: i32,
    pub crtc_w: u32,
    pub crtc_h: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    pub pitch: [u32; 4],
    pub offset: [u32; 4],
    pub dma_buf_fd: Option<OwnedFd>,
    pub sync_file_fd: Option<OwnedFd>,
}

#[derive(Debug, Default)]
pub struct OutputSlotState {
    pub latest_frame: Option<Arc<CapturedFrame>>,
    pub latest_cursor: Option<Arc<CapturedCursor>>,
}

pub struct VirtualOutputSlot {
    pub index: u32,
    pub rect: VirtualMonitorRect,
    pub state: Arc<Mutex<OutputSlotState>>,
    pub frame_count: Arc<AtomicU64>,
    pub cursor_visible: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _owner_fd: File,
}

impl VirtualOutputSlot {
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        // Closing/disabling output wakes WAIT_UPDATE immediately.
        let mut set_out = DrmHermesKmsSetOutput {
            enabled: 0,
            ..Default::default()
        };
        let _ = unsafe {
            libc::ioctl(
                self._owner_fd.as_raw_fd(),
                DRM_IOCTL_HERMES_KMS_SET_OUTPUT,
                &mut set_out,
            )
        };
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ConfigfsCleanup {
    path: PathBuf,
    created_by_us: bool,
    enabled_by_us: bool,
}

pub struct HermesBackend {
    pub card_node: String,
    pub render_node: String,
    pub caps: DrmHermesKmsCaps,
    configfs_cleanup: Option<ConfigfsCleanup>,
    driver_cfg: VirtualDriverConfig,
    pub slots: Vec<VirtualOutputSlot>,
    dirty_signal: Arc<(Mutex<bool>, Condvar)>,
}

impl HermesBackend {
    pub fn init(
        driver_cfg: &VirtualDriverConfig,
        physical_size_mm: Option<(u32, u32)>,
        dirty_signal: Arc<(Mutex<bool>, Condvar)>,
    ) -> Result<Self> {
        let (card_node, render_node, configfs_cleanup) =
            ensure_hermes_device(driver_cfg, physical_size_mm)?;
        info!(
            card = %card_node,
            render_node = %render_node,
            "connected to Hermes-KMS virtual display device"
        );
        let caps = match verify_hermes_render_node(&render_node, driver_cfg.max_outputs) {
            Ok(caps) => caps,
            Err(err) => {
                if let Some(cleanup) = configfs_cleanup {
                    if cleanup.enabled_by_us {
                        let _ = fs::write(cleanup.path.join("enabled"), "0\n");
                    }
                    if cleanup.created_by_us {
                        let _ = fs::remove_dir(&cleanup.path);
                    }
                }
                return Err(err);
            }
        };

        Ok(Self {
            card_node,
            render_node,
            caps,
            configfs_cleanup,
            driver_cfg: driver_cfg.clone(),
            slots: Vec::new(),
            dirty_signal,
        })
    }

    fn validate_monitor_caps(&self, mon: &VirtualMonitorRect, refresh: u32) -> Result<()> {
        if self.caps.min_width > 0 && mon.width < self.caps.min_width {
            bail!(
                "monitor '{}' width {} is below Hermes-KMS min_width {}",
                mon.name,
                mon.width,
                self.caps.min_width
            );
        }
        if self.caps.max_width > 0 && mon.width > self.caps.max_width {
            bail!(
                "monitor '{}' width {} exceeds Hermes-KMS max_width {}",
                mon.name,
                mon.width,
                self.caps.max_width
            );
        }
        if self.caps.min_height > 0 && mon.height < self.caps.min_height {
            bail!(
                "monitor '{}' height {} is below Hermes-KMS min_height {}",
                mon.name,
                mon.height,
                self.caps.min_height
            );
        }
        if self.caps.max_height > 0 && mon.height > self.caps.max_height {
            bail!(
                "monitor '{}' height {} exceeds Hermes-KMS max_height {}",
                mon.name,
                mon.height,
                self.caps.max_height
            );
        }
        if self.caps.max_refresh_hz > 0 && refresh > self.caps.max_refresh_hz {
            bail!(
                "monitor '{}' refresh_hz {} exceeds Hermes-KMS max_refresh_hz {}",
                mon.name,
                refresh,
                self.caps.max_refresh_hz
            );
        }
        Ok(())
    }

    /// Apply a layout in-place so the compositor NEVER sees 0 connected monitors during
    /// a layout switch, and an error on a new output never tears down existing live outputs.
    pub fn apply_layout(&mut self, layout: &LayoutProfile, physical_refresh_hz: u32) -> Result<()> {
        let new_len = layout.monitors.len();
        if new_len > self.caps.output_count as usize {
            bail!(
                "layout requests {new_len} outputs, exceeding Hermes-KMS output_count ({})",
                self.caps.output_count
            );
        }

        let mut set_flags = 0u32;
        if !self.driver_cfg.hdr_enable {
            set_flags |= HERMES_KMS_SET_OUTPUT_SDR_ONLY;
        }

        // 0. Pre-validate every monitor against device capabilities before mutating any slot.
        let planned_refreshes: Vec<u32> = layout
            .monitors
            .iter()
            .map(|mon| {
                if mon.refresh_hz > 0 {
                    mon.refresh_hz
                } else {
                    physical_refresh_hz.max(60)
                }
            })
            .collect();
        for (mon, &refresh) in layout.monitors.iter().zip(planned_refreshes.iter()) {
            self.validate_monitor_caps(mon, refresh)?;
        }

        let initial_len = self.slots.len();
        let mut updated_prev: Vec<(usize, VirtualMonitorRect)> = Vec::new();

        // 1. Update existing outputs in-place or create new ones for indices >= current len.
        let apply_res: Result<()> = (|| {
            for (idx, (mon, &refresh)) in layout
                .monitors
                .iter()
                .zip(planned_refreshes.iter())
                .enumerate()
            {
                let output_index = idx as u32;

                if let Some(existing) = self.slots.get_mut(idx) {
                    // Resize/update existing virtual output in-place without disconnecting it.
                    let prev_rect = existing.rect.clone();
                    let mut set_out = DrmHermesKmsSetOutput {
                        enabled: 1,
                        width: mon.width,
                        height: mon.height,
                        refresh_hz: refresh,
                        flags: set_flags,
                        ..Default::default()
                    };
                    ioctl_checked(
                        existing._owner_fd.as_raw_fd(),
                        DRM_IOCTL_HERMES_KMS_SET_OUTPUT,
                        &mut set_out,
                        "SET_OUTPUT (in-place)",
                    )?;
                    updated_prev.push((idx, prev_rect));
                    existing.rect = mon.clone();
                    info!(
                        output_index,
                        name = %mon.name,
                        width = mon.width,
                        height = mon.height,
                        refresh_hz = refresh,
                        x = mon.x,
                        y = mon.y,
                        "updated virtual output in-place"
                    );
                    continue;
                }

                // Create and enable a new virtual output slot.
                let owner_fd = OpenOptions::new()
                    .read(true)
                    .open(&self.render_node)
                    .with_context(|| format!("open Hermes render node {}", self.render_node))?;

                let mut sel = DrmHermesKmsSelectOutput {
                    output_index,
                    ..Default::default()
                };
                ioctl_checked(
                    owner_fd.as_raw_fd(),
                    DRM_IOCTL_HERMES_KMS_SELECT_OUTPUT,
                    &mut sel,
                    "SELECT_OUTPUT",
                )?;

                let mut set_out = DrmHermesKmsSetOutput {
                    enabled: 1,
                    width: mon.width,
                    height: mon.height,
                    refresh_hz: refresh,
                    flags: set_flags,
                    ..Default::default()
                };
                ioctl_checked(
                    owner_fd.as_raw_fd(),
                    DRM_IOCTL_HERMES_KMS_SET_OUTPUT,
                    &mut set_out,
                    "SET_OUTPUT",
                )?;

                let mut token_req = DrmHermesKmsSessionAccess {
                    operation: HERMES_KMS_SESSION_ACCESS_GET_TOKEN,
                    ..Default::default()
                };
                ioctl_checked(
                    owner_fd.as_raw_fd(),
                    DRM_IOCTL_HERMES_KMS_SESSION_ACCESS,
                    &mut token_req,
                    "SESSION_ACCESS(GET_TOKEN)",
                )?;

                let capture_fd = OpenOptions::new()
                    .read(true)
                    .open(&self.render_node)
                    .with_context(|| format!("open capture fd on {}", self.render_node))?;

                let mut bind_req = DrmHermesKmsSessionAccess {
                    token: token_req.token,
                    session_id: token_req.session_id,
                    operation: HERMES_KMS_SESSION_ACCESS_BIND,
                    output_index,
                    ..Default::default()
                };
                ioctl_checked(
                    capture_fd.as_raw_fd(),
                    DRM_IOCTL_HERMES_KMS_SESSION_ACCESS,
                    &mut bind_req,
                    "SESSION_ACCESS(BIND)",
                )?;

                info!(
                    output_index,
                    name = %mon.name,
                    width = mon.width,
                    height = mon.height,
                    refresh_hz = refresh,
                    x = mon.x,
                    y = mon.y,
                    "enabled virtual output"
                );

                let state = Arc::new(Mutex::new(OutputSlotState::default()));
                let frame_count = Arc::new(AtomicU64::new(0));
                let cursor_visible = Arc::new(AtomicBool::new(false));
                let stop_flag = Arc::new(AtomicBool::new(false));

                let worker = spawn_capture_worker(
                    output_index,
                    mon.name.clone(),
                    capture_fd,
                    Arc::clone(&state),
                    Arc::clone(&frame_count),
                    Arc::clone(&cursor_visible),
                    Arc::clone(&stop_flag),
                    Arc::clone(&self.dirty_signal),
                );

                self.slots.push(VirtualOutputSlot {
                    index: output_index,
                    rect: mon.clone(),
                    state,
                    frame_count,
                    cursor_visible,
                    stop_flag,
                    worker: Some(worker),
                    _owner_fd: owner_fd,
                });
            }
            Ok(())
        })();

        if let Err(err) = apply_res {
            // Roll back only newly added slots and restore previously modified existing slots.
            while self.slots.len() > initial_len {
                if let Some(added) = self.slots.pop() {
                    added.stop();
                }
            }
            for (idx, prev_rect) in updated_prev.into_iter().rev() {
                if let Some(existing) = self.slots.get_mut(idx) {
                    let prev_refresh = if prev_rect.refresh_hz > 0 {
                        prev_rect.refresh_hz
                    } else {
                        physical_refresh_hz.max(60)
                    };
                    let mut restore = DrmHermesKmsSetOutput {
                        enabled: 1,
                        width: prev_rect.width,
                        height: prev_rect.height,
                        refresh_hz: prev_refresh,
                        flags: set_flags,
                        ..Default::default()
                    };
                    let _ = ioctl_checked(
                        existing._owner_fd.as_raw_fd(),
                        DRM_IOCTL_HERMES_KMS_SET_OUTPUT,
                        &mut restore,
                        "SET_OUTPUT (rollback)",
                    );
                    existing.rect = prev_rect;
                }
            }
            return Err(err);
        }

        // 2. Only after all desired outputs are active, disable and remove any excess outputs.
        while self.slots.len() > new_len {
            if let Some(excess) = self.slots.pop() {
                excess.stop();
            }
        }

        notify_dirty(&self.dirty_signal);
        Ok(())
    }
}

impl Drop for HermesBackend {
    fn drop(&mut self) {
        for slot in self.slots.drain(..) {
            slot.stop();
        }
        if let Some(ref cleanup) = self.configfs_cleanup {
            if cleanup.enabled_by_us {
                let _ = fs::write(cleanup.path.join("enabled"), "0\n");
            }
            if cleanup.created_by_us {
                let _ = fs::remove_dir(&cleanup.path);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_capture_worker(
    output_index: u32,
    name: String,
    capture_fd: File,
    state: Arc<Mutex<OutputSlotState>>,
    frame_count: Arc<AtomicU64>,
    cursor_visible: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    dirty_signal: Arc<(Mutex<bool>, Condvar)>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("vmon-cap-{output_index}"))
        .spawn(move || {
            let fd = capture_fd.as_raw_fd();
            let mut last_frame_seq = 0u64;
            let mut last_cursor_seq = 0u64;

            while !stop_flag.load(Ordering::Relaxed) {
                let mut wait = DrmHermesKmsWaitUpdate {
                    after_frame_sequence: last_frame_seq,
                    after_cursor_sequence: last_cursor_seq,
                    timeout_ms: 100,
                    ..Default::default()
                };

                let rc = unsafe { libc::ioctl(fd, DRM_IOCTL_HERMES_KMS_WAIT_UPDATE, &mut wait) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(libc::ETIMEDOUT) | Some(libc::EINTR) => continue,
                        Some(libc::EACCES) | Some(libc::ENODEV) => {
                            debug!(output_index, name, "capture stream ended ({err})");
                            break;
                        }
                        _ => {
                            warn!(output_index, name, "WAIT_UPDATE failed: {err}");
                            thread::sleep(std::time::Duration::from_millis(50));
                            continue;
                        }
                    }
                }

                let mut updated = false;

                let mut failed_acquire = false;

                if (wait.flags & HERMES_KMS_WAIT_UPDATE_FRAME_READY) != 0 {
                    if let Some(frame) = acquire_frame(fd) {
                        last_frame_seq = frame.sequence;
                        frame_count.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut guard) = state.lock() {
                            let changed = guard.latest_frame.as_ref().is_none_or(|prev| {
                                prev.format != frame.format
                                    || prev.modifier != frame.modifier
                                    || prev.width != frame.width
                                    || prev.height != frame.height
                                    || prev.pitch[0] != frame.pitch[0]
                                    || prev.hdr_valid != frame.hdr_valid
                                    || prev.colorspace != frame.colorspace
                            });
                            if changed {
                                info!(
                                    output_index,
                                    name = %name,
                                    size = format!("{}x{}", frame.width, frame.height),
                                    format = format!("0x{:08x}", frame.format),
                                    modifier = format!("0x{:016x}", frame.modifier),
                                    pitch = frame.pitch[0],
                                    hdr = frame.hdr_valid,
                                    colorspace = frame.colorspace,
                                    "virtual output frame format updated"
                                );
                            }
                            guard.latest_frame = Some(Arc::new(frame));
                        }
                        updated = true;
                    } else {
                        if wait.frame_sequence > last_frame_seq {
                            last_frame_seq = wait.frame_sequence;
                        }
                        failed_acquire = true;
                    }
                }

                if (wait.flags & HERMES_KMS_WAIT_UPDATE_CURSOR_READY) != 0 {
                    if let Some(mut cursor) = acquire_cursor(fd) {
                        last_cursor_seq = cursor.sequence;
                        cursor_visible.store(cursor.visible, Ordering::Relaxed);
                        if let Ok(mut guard) = state.lock() {
                            if cursor.dma_buf_fd.is_none() {
                                if let Some(prev) = guard.latest_cursor.as_ref() {
                                    // Reuse previous cursor buffer fd via dup if available
                                    if let Some(ref prev_fd) = prev.dma_buf_fd {
                                        if let Ok(dup_fd) = prev_fd.try_clone() {
                                            cursor.dma_buf_fd = Some(dup_fd);
                                            cursor.width = prev.width;
                                            cursor.height = prev.height;
                                            cursor.format = prev.format;
                                            cursor.modifier = prev.modifier;
                                            cursor.pitch = prev.pitch;
                                            cursor.offset = prev.offset;
                                            if cursor.crtc_w == 0 {
                                                cursor.crtc_w = prev.crtc_w;
                                            }
                                            if cursor.crtc_h == 0 {
                                                cursor.crtc_h = prev.crtc_h;
                                            }
                                            if cursor.src_w == 0 {
                                                cursor.src_w = prev.src_w;
                                            }
                                            if cursor.src_h == 0 {
                                                cursor.src_h = prev.src_h;
                                            }
                                        }
                                    }
                                }
                            }
                            guard.latest_cursor = Some(Arc::new(cursor));
                        }
                        updated = true;
                    } else {
                        if wait.cursor_sequence > last_cursor_seq {
                            last_cursor_seq = wait.cursor_sequence;
                        }
                        failed_acquire = true;
                    }
                }

                if updated {
                    notify_dirty(&dirty_signal);
                } else if failed_acquire {
                    thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        })
        .expect("spawn capture thread")
}

fn acquire_frame(fd: i32) -> Option<CapturedFrame> {
    for _attempt in 0..3 {
        let mut req = DrmHermesKmsAcquireFrame2::default();
        req.frame.flags = HERMES_KMS_FRAME_REQUEST_DMABUF | HERMES_KMS_FRAME_REQUEST_SYNC_FILE;
        let rc = unsafe { libc::ioctl(fd, DRM_IOCTL_HERMES_KMS_ACQUIRE_FRAME2, &mut req) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESTALE) {
                continue;
            }
            return None;
        }

        let f = req.frame;
        // Take ownership of all kernel-installed fds immediately so early returns never leak fds.
        let mut owned_plane_fds: Vec<OwnedFd> = Vec::new();
        for &raw_fd in &f.dma_buf_fd {
            if raw_fd >= 0 {
                owned_plane_fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            }
        }
        let owned_sync_fd = if f.sync_file_fd >= 0 {
            Some(unsafe { OwnedFd::from_raw_fd(f.sync_file_fd) })
        } else {
            None
        };

        if (f.flags & HERMES_KMS_FRAME_DMABUF_VALID) == 0 || f.plane_count == 0 {
            return None;
        }

        let plane_limit = f.plane_count.min(4) as usize;
        owned_plane_fds.truncate(plane_limit);
        let dma_buf_fds = owned_plane_fds;
        let sync_file_fd = if (f.flags & HERMES_KMS_FRAME_SYNC_FILE_VALID) != 0 {
            owned_sync_fd
        } else {
            None
        };

        if dma_buf_fds.is_empty() {
            return None;
        }

        let c = req.color;
        let hdr_valid = (c.flags & HERMES_KMS_COLOR_HDR_VALID) != 0;
        let hdr_metadata: [u8; 32] = unsafe { std::mem::transmute(c.hdr) };

        return Some(CapturedFrame {
            sequence: f.sequence,
            width: f.width,
            height: f.height,
            format: f.format,
            modifier: f.modifier,
            plane_count: f.plane_count,
            pitch: f.pitch,
            offset: f.offset,
            dma_buf_fds,
            sync_file_fd,
            colorspace: c.colorspace,
            hdr_valid,
            hdr_metadata,
        });
    }
    None
}

fn acquire_cursor(fd: i32) -> Option<CapturedCursor> {
    let mut req = DrmHermesKmsAcquireCursor {
        flags: HERMES_KMS_CURSOR_REQUEST_DMABUF | HERMES_KMS_CURSOR_REQUEST_SYNC_FILE,
        ..Default::default()
    };
    let rc = unsafe { libc::ioctl(fd, DRM_IOCTL_HERMES_KMS_ACQUIRE_CURSOR, &mut req) };
    if rc < 0 {
        return None;
    }

    let visible = (req.flags & HERMES_KMS_CURSOR_VISIBLE) != 0;
    // Wrap any returned fds immediately so unexpected flag combinations never leak them.
    let mut owned_cursor_fds: Vec<OwnedFd> = Vec::new();
    for &raw_fd in &req.dma_buf_fd {
        if raw_fd >= 0 {
            owned_cursor_fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        }
    }
    let owned_sync_fd = if req.sync_file_fd >= 0 {
        Some(unsafe { OwnedFd::from_raw_fd(req.sync_file_fd) })
    } else {
        None
    };
    let dma_buf_fd = if (req.flags & HERMES_KMS_CURSOR_DMABUF_VALID) != 0 {
        owned_cursor_fds.into_iter().next()
    } else {
        None
    };
    let sync_file_fd = if (req.flags & HERMES_KMS_CURSOR_SYNC_FILE_VALID) != 0 {
        owned_sync_fd
    } else {
        None
    };

    Some(CapturedCursor {
        sequence: req.sequence,
        image_sequence: req.image_sequence,
        visible,
        crtc_x: if (req.flags & HERMES_KMS_CURSOR_GEOMETRY_VALID) != 0 {
            req.crtc_x
        } else {
            req.position_x
        },
        crtc_y: if (req.flags & HERMES_KMS_CURSOR_GEOMETRY_VALID) != 0 {
            req.crtc_y
        } else {
            req.position_y
        },
        crtc_w: if req.crtc_w > 0 { req.crtc_w } else { req.width },
        crtc_h: if req.crtc_h > 0 { req.crtc_h } else { req.height },
        src_x: req.src_x,
        src_y: req.src_y,
        src_w: if req.src_w > 0 { req.src_w } else { req.width << 16 },
        src_h: if req.src_h > 0 { req.src_h } else { req.height << 16 },
        width: req.width,
        height: req.height,
        format: req.format,
        modifier: req.modifier,
        pitch: req.pitch,
        offset: req.offset,
        dma_buf_fd,
        sync_file_fd,
    })
}

fn notify_dirty(signal: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cvar) = &**signal;
    if let Ok(mut dirty) = lock.lock() {
        *dirty = true;
        cvar.notify_one();
    }
}

fn ensure_hermes_device(
    cfg: &VirtualDriverConfig,
    physical_size_mm: Option<(u32, u32)>,
) -> Result<(String, String, Option<ConfigfsCleanup>)> {
    if !is_valid_configfs_group(&cfg.configfs_group) {
        bail!(
            "invalid configfs_group '{}': must be a single normal path component",
            cfg.configfs_group
        );
    }
    if !is_valid_monitor_name(&cfg.monitor_name) {
        bail!(
            "invalid monitor_name '{}': must be 1..=12 printable ASCII characters",
            cfg.monitor_name
        );
    }
    if !is_valid_output_prefix(&cfg.output_prefix) {
        bail!(
            "invalid output_prefix '{}': must be 1..=20 ASCII letters, digits, '-' or '_'",
            cfg.output_prefix
        );
    }

    let (want_w_mm, want_h_mm) = match physical_size_mm {
        Some((w, h)) if cfg.auto_physical_mm && w > 0 && h > 0 => (w.min(2550), h.min(2550)),
        _ => (0, 0),
    };

    let configfs_root = Path::new(CONFIGFS_ROOT);
    if configfs_root.exists() {
        let group_dir = configfs_root.join(&cfg.configfs_group);
        let created_by_us = if group_dir.exists() {
            let enabled = fs::read_to_string(group_dir.join("enabled")).unwrap_or_default();
            let cur_hdr = fs::read_to_string(group_dir.join("hdr_enable")).unwrap_or_default();
            let cur_out = fs::read_to_string(group_dir.join("outputs")).unwrap_or_default();
            let cur_min_w = fs::read_to_string(group_dir.join("min_width")).unwrap_or_default();
            let cur_min_h = fs::read_to_string(group_dir.join("min_height")).unwrap_or_default();
            let cur_w_mm =
                fs::read_to_string(group_dir.join("physical_width_mm")).unwrap_or_default();
            let cur_h_mm =
                fs::read_to_string(group_dir.join("physical_height_mm")).unwrap_or_default();
            let cur_mon =
                fs::read_to_string(group_dir.join("monitor_name")).unwrap_or_default();
            let cur_pfx =
                fs::read_to_string(group_dir.join("output_prefix")).unwrap_or_default();
            let want_hdr = if cfg.hdr_enable { "1" } else { "0" };
            let want_out = cfg.max_outputs.to_string();
            if enabled.trim() == "1"
                && cur_hdr.trim() == want_hdr
                && cur_out.trim() == want_out
                && cur_min_w.trim() == "64"
                && cur_min_h.trim() == "64"
                && cur_w_mm.trim() == want_w_mm.to_string()
                && cur_h_mm.trim() == want_h_mm.to_string()
                && cur_mon.trim() == cfg.monitor_name
                && cur_pfx.trim() == cfg.output_prefix
            {
                let card = fs::read_to_string(group_dir.join("card"))?.trim().to_string();
                let render = fs::read_to_string(group_dir.join("render_node"))?
                    .trim()
                    .to_string();
                return Ok((format!("/dev/dri/{card}"), format!("/dev/dri/{render}"), None));
            }
            if enabled.trim() == "1" {
                info!(
                    group = %cfg.configfs_group,
                    "reconfiguring existing Hermes-KMS configfs group to apply updated attributes"
                );
                fs::write(group_dir.join("enabled"), "0\n")
                    .context("disable existing Hermes-KMS configfs card for reconfiguration")?;
            }
            false
        } else {
            fs::create_dir(&group_dir)
                .with_context(|| format!("create Hermes-KMS configfs group {}", group_dir.display()))?;
            true
        };

        struct GroupGuard {
            path: PathBuf,
            created_by_us: bool,
            enabled_by_us: bool,
            armed: bool,
        }
        impl Drop for GroupGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                if self.enabled_by_us {
                    let _ = fs::write(self.path.join("enabled"), "0\n");
                }
                if self.created_by_us {
                    let _ = fs::remove_dir(&self.path);
                }
            }
        }
        let mut guard = GroupGuard {
            path: group_dir.clone(),
            created_by_us,
            enabled_by_us: false,
            armed: true,
        };

        fs::write(group_dir.join("role"), "host\n").context("write configfs role")?;
        fs::write(group_dir.join("outputs"), format!("{}\n", cfg.max_outputs))
            .context("write configfs outputs")?;
        let _ = fs::write(group_dir.join("min_width"), "64\n");
        let _ = fs::write(group_dir.join("min_height"), "64\n");
        // Use auto-allocated EDID serials to avoid FNV-1a hash collisions across multiple cards.
        let _ = fs::write(group_dir.join("serial_base"), "0\n");
        let _ = fs::write(group_dir.join("physical_width_mm"), format!("{want_w_mm}\n"));
        let _ = fs::write(group_dir.join("physical_height_mm"), format!("{want_h_mm}\n"));
        fs::write(group_dir.join("monitor_name"), format!("{}\n", cfg.monitor_name))
            .context("write configfs monitor_name")?;
        fs::write(group_dir.join("output_prefix"), format!("{}\n", cfg.output_prefix))
            .context("write configfs output_prefix")?;
        fs::write(
            group_dir.join("hdr_enable"),
            if cfg.hdr_enable { "1\n" } else { "0\n" },
        )
        .context("write configfs hdr_enable")?;
        let _ = fs::write(
            group_dir.join("color_depth"),
            if cfg.hdr_enable { "10\n" } else { "8\n" },
        );
        fs::write(group_dir.join("initial_enabled"), "0\n")
            .context("write configfs initial_enabled")?;
        fs::write(group_dir.join("enabled"), "1\n").context("enable Hermes-KMS configfs card")?;
        guard.enabled_by_us = true;

        let card = fs::read_to_string(group_dir.join("card"))?.trim().to_string();
        let render = fs::read_to_string(group_dir.join("render_node"))?
            .trim()
            .to_string();
        guard.armed = false;
        return Ok((
            format!("/dev/dri/{card}"),
            format!("/dev/dri/{render}"),
            Some(ConfigfsCleanup {
                path: group_dir,
                created_by_us,
                enabled_by_us: true,
            }),
        ));
    }

    // Fallback: scan /dev/dri/renderD* for a static hermes-kms card
    for entry in fs::read_dir("/dev/dri").context("read /dev/dri")? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("renderD") {
            continue;
        }
        let path = format!("/dev/dri/{name}");
        if is_hermes_drm_node(&path) {
            return Ok(("(static hermes-kms)".to_string(), path, None));
        }
    }

    bail!(
        "No Hermes-KMS device found. Load the kernel module first (e.g. `sudo modprobe hermes_kms devices=0 session_devices=0` with configfs mounted at /sys/kernel/config)."
    )
}

pub fn is_hermes_drm_node(path: &str) -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(path) else {
        return false;
    };
    let mut name_buf = [0u8; 64];
    let mut ver = DrmVersion {
        name_len: name_buf.len() - 1,
        name: name_buf.as_mut_ptr() as *mut libc::c_char,
        ..Default::default()
    };
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), DRM_IOCTL_VERSION, &mut ver) };
    if rc < 0 {
        return false;
    }
    let cstr = unsafe { CStr::from_ptr(name_buf.as_ptr() as *const libc::c_char) };
    cstr.to_str().ok() == Some("hermes-kms")
}

fn verify_hermes_render_node(render_node: &str, needed_outputs: u32) -> Result<DrmHermesKmsCaps> {
    if !is_hermes_drm_node(render_node) {
        bail!("{render_node} is not a hermes-kms DRM node");
    }
    let file = OpenOptions::new()
        .read(true)
        .open(render_node)
        .with_context(|| format!("open {render_node}"))?;

    let mut ver = DrmHermesKmsVersion::default();
    ioctl_checked(
        file.as_raw_fd(),
        DRM_IOCTL_HERMES_KMS_GET_VERSION,
        &mut ver,
        "GET_VERSION",
    )?;
    if ver.uapi_version < 14 {
        bail!(
            "Hermes-KMS UAPI v{} is too old (need >= 14)",
            ver.uapi_version
        );
    }

    let mut caps = DrmHermesKmsCaps::default();
    ioctl_checked(
        file.as_raw_fd(),
        DRM_IOCTL_HERMES_KMS_GET_CAPS,
        &mut caps,
        "GET_CAPS",
    )?;
    if caps.output_count < needed_outputs {
        bail!(
            "Hermes-KMS card exposes {} outputs, but config requires up to {}",
            caps.output_count,
            needed_outputs
        );
    }

    let driver_name = CString::new(
        ver.driver_name
            .iter()
            .copied()
            .take_while(|&b| b != 0)
            .collect::<Vec<_>>(),
    )
    .ok()
    .and_then(|s| s.into_string().ok())
    .unwrap_or_default();

    info!(
        driver_name,
        uapi = ver.uapi_version,
        driver_version = format!("{}.{}.{}", ver.driver_major, ver.driver_minor, ver.driver_patch),
        outputs = caps.output_count,
        min_size = format!("{}x{}", caps.min_width, caps.min_height),
        max_size = format!("{}x{}", caps.max_width, caps.max_height),
        max_refresh_hz = caps.max_refresh_hz,
        "verified Hermes-KMS capabilities"
    );
    Ok(caps)
}

fn ioctl_checked<T>(fd: i32, req: libc::c_ulong, arg: &mut T, name: &str) -> Result<()> {
    let rc = unsafe { libc::ioctl(fd, req, arg as *mut T) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        bail!("Hermes-KMS ioctl {name} failed: {err}");
    }
    Ok(())
}
