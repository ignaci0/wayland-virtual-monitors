use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use drm::control::{
    atomic::AtomicModeReq, connector, crtc, framebuffer, property, AtomicCommitFlags,
    Device as ControlDevice, Event, FbCmd2Flags, Mode, PageFlipFlags,
};
use drm::Device as DrmDevice;
use gbm::{AsRaw, BufferObject, BufferObjectFlags, Device as GbmDevice, Format, Surface as GbmSurface};
use tracing::{debug, info, warn};

use vmon_core::config::{DisplayConfig, VirtualMonitorRect};
use vmon_core::hermes_uapi::{HERMES_KMS_COLORSPACE_BT2020_RGB, HERMES_KMS_COLORSPACE_DEFAULT};

use crate::gles::GlesCompositor;
use crate::hermes::{CapturedCursor, CapturedFrame, VirtualOutputSlot};

/// Lightweight snapshot of active virtual output buffers taken while holding the display mutex,
/// so presentation (sync waits, GLES blits, page-flip waits) never blocks IPC requests.
pub struct SlotSnapshot {
    pub rect: VirtualMonitorRect,
    pub frame: Option<Arc<CapturedFrame>>,
    pub cursor: Option<Arc<CapturedCursor>>,
}

pub fn snapshot_slots(slots: &[VirtualOutputSlot]) -> Vec<SlotSnapshot> {
    let mut snaps = Vec::with_capacity(slots.len());
    for slot in slots {
        if let Ok(guard) = slot.state.lock() {
            snaps.push(SlotSnapshot {
                rect: slot.rect.clone(),
                frame: guard.latest_frame.as_ref().map(Arc::clone),
                cursor: guard.latest_cursor.as_ref().map(Arc::clone),
            });
        }
    }
    snaps
}

pub struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl DrmDevice for Card {}
impl ControlDevice for Card {}

#[derive(Debug, Clone)]
pub struct PhysicalInfo {
    pub card_path: String,
    pub connector_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub width_mm: u32,
    pub height_mm: u32,
}

#[derive(Debug, Clone)]
pub struct ConnectedConnector {
    pub name: String,
    #[allow(dead_code)]
    pub width_mm: u32,
    #[allow(dead_code)]
    pub height_mm: u32,
}

struct FlipWaiter {
    seq: AtomicU64,
    lock: Mutex<()>,
    cvar: Condvar,
}

impl FlipWaiter {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            lock: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    fn signal(&self) {
        self.seq.fetch_add(1, Ordering::Release);
        let _guard = self.lock.lock();
        self.cvar.notify_all();
    }

    fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    fn wait_since(&self, before_seq: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock.lock().unwrap();
        while self.seq.load(Ordering::Acquire) == before_seq {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next_guard, _) = self.cvar.wait_timeout(guard, remaining).unwrap();
            guard = next_guard;
        }
        true
    }
}

/// Shared physical GPU device owning DRM master **once** per `/dev/dri/cardN` and
/// demultiplexing `Event::PageFlip` events per CRTC so multiple displays on the same GPU
/// never steal each other's flip completions.
pub struct GpuDevice {
    pub card_path: String,
    pub card: Arc<Card>,
    modeset_lock: Mutex<()>,
    used_crtcs: Mutex<HashSet<crtc::Handle>>,
    flip_waiters: Arc<Mutex<HashMap<crtc::Handle, Arc<FlipWaiter>>>>,
    flip_running: Arc<AtomicBool>,
    flip_thread: Mutex<Option<JoinHandle<()>>>,
}

impl GpuDevice {
    pub fn open(card_path: &str) -> Result<Arc<Self>> {
        let canonical = canonical_card_path(card_path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&canonical)
            .with_context(|| format!("open physical DRM card {canonical}"))?;
        let card = Arc::new(Card(file));
        card.acquire_master_lock().with_context(|| {
            format!(
                "failed to acquire DRM master on {canonical} (another display server or kmscon owns it; isolate {canonical} from seat0 via udev before starting)"
            )
        })?;
        let _ = card.set_client_capability(drm::ClientCapability::Atomic, true);

        let flip_waiters: Arc<Mutex<HashMap<crtc::Handle, Arc<FlipWaiter>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let flip_running = Arc::new(AtomicBool::new(true));

        let card_for_thread = Arc::clone(&card);
        let waiters_for_thread = Arc::clone(&flip_waiters);
        let running_for_thread = Arc::clone(&flip_running);
        let label = std::path::Path::new(&canonical)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("card")
            .to_string();

        let flip_thread = thread::Builder::new()
            .name(format!("vmon-flip-{label}"))
            .spawn(move || {
                let fd = card_for_thread.0.as_raw_fd();
                while running_for_thread.load(Ordering::Relaxed) {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        warn!("DRM event poll error: {err}");
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    if rc == 0 {
                        continue;
                    }
                    match card_for_thread.receive_events() {
                        Ok(events) => {
                            for ev in events {
                                if let Event::PageFlip(pf) = ev {
                                    if let Ok(map) = waiters_for_thread.lock() {
                                        if let Some(waiter) = map.get(&pf.crtc) {
                                            waiter.signal();
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            warn!("receive DRM events failed: {err}");
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
            })
            .context("spawn per-card DRM page-flip dispatcher")?;

        info!(card = %canonical, "acquired DRM master and started flip dispatcher");

        Ok(Arc::new(Self {
            card_path: canonical,
            card,
            modeset_lock: Mutex::new(()),
            used_crtcs: Mutex::new(HashSet::new()),
            flip_waiters,
            flip_running,
            flip_thread: Mutex::new(Some(flip_thread)),
        }))
    }

    pub fn list_connected_connectors(&self) -> Vec<ConnectedConnector> {
        list_connected_connectors(&self.card)
    }

    fn register_crtc_waiter(&self, crtc_h: crtc::Handle) -> Arc<FlipWaiter> {
        let mut map = self.flip_waiters.lock().unwrap();
        map.entry(crtc_h)
            .or_insert_with(|| Arc::new(FlipWaiter::new()))
            .clone()
    }

    fn unregister_crtc(&self, crtc_h: crtc::Handle) {
        if let Ok(mut used) = self.used_crtcs.lock() {
            used.remove(&crtc_h);
        }
        if let Ok(mut map) = self.flip_waiters.lock() {
            map.remove(&crtc_h);
        }
    }
}

impl Drop for GpuDevice {
    fn drop(&mut self) {
        self.flip_running.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.flip_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Connector/CRTC reservation created on the coordinator/hotplug thread, moved into the
/// display's dedicated presentation thread before creating its thread-local GBM/EGL context.
pub struct PhysicalOutputReservation {
    pub info: PhysicalInfo,
    gpu: Arc<GpuDevice>,
    connector_handle: connector::Handle,
    crtc_handle: crtc::Handle,
    mode: Mode,
    saved_crtc: Option<crtc::Info>,
    colorspace_prop: Option<property::Handle>,
    hdr_metadata_prop: Option<property::Handle>,
    hdr_enable: bool,
    released: bool,
}

impl PhysicalOutputReservation {
    pub fn reserve(gpu: Arc<GpuDevice>, cfg: &DisplayConfig) -> Result<Self> {
        let (connector_handle, connector_name, crtc_handle, mode, width_mm, height_mm) = {
            let mut used = gpu.used_crtcs.lock().unwrap();
            let res = select_connector_and_mode(&gpu.card, cfg, &mut used)?;
            used.insert(res.2);
            res
        };

        let width = mode.size().0 as u32;
        let height = mode.size().1 as u32;
        let refresh_hz = mode.vrefresh();

        info!(
            card = %gpu.card_path,
            connector = %connector_name,
            width,
            height,
            refresh_hz,
            width_mm,
            height_mm,
            hdr_enable = cfg.virtual_driver.hdr_enable,
            "reserved physical display connector & CRTC"
        );

        let (colorspace_prop, hdr_metadata_prop) = {
            let _lock = gpu.modeset_lock.lock().unwrap();
            reset_sdr_color_pipeline(&gpu.card, connector_handle, crtc_handle)
        };
        let saved_crtc = gpu.card.get_crtc(crtc_handle).ok();

        Ok(Self {
            info: PhysicalInfo {
                card_path: gpu.card_path.clone(),
                connector_name,
                width,
                height,
                refresh_hz,
                width_mm,
                height_mm,
            },
            gpu,
            connector_handle,
            crtc_handle,
            mode,
            saved_crtc,
            colorspace_prop,
            hdr_metadata_prop,
            hdr_enable: cfg.virtual_driver.hdr_enable,
            released: false,
        })
    }

    /// Create the thread-local `GbmDevice`, `GbmSurface`, and `GlesCompositor` on the calling
    /// presentation thread.
    pub fn into_output(
        mut self,
        cpu_fallback_active: Arc<AtomicBool>,
    ) -> Result<PhysicalOutput> {
        let gbm_file = self
            .gpu
            .card
            .0
            .try_clone()
            .context("clone DRM fd for per-output GBM device")?;
        let gbm = GbmDevice::new(Card(gbm_file)).context("create GBM device on physical card")?;
        let (width, height) = (self.info.width, self.info.height);

        let (compositor, surface, ten_bit) = if self.hdr_enable {
            match try_create_surface_and_gles(
                &gbm,
                width,
                height,
                Format::Xrgb2101010,
                true,
                Arc::clone(&cpu_fallback_active),
            ) {
                Ok((comp, surf)) => {
                    info!(
                        connector = %self.info.connector_name,
                        "initialized 10-bit XRGB2101010 (XR30) HDR-capable scanout surface"
                    );
                    (comp, surf, true)
                }
                Err(err) => {
                    warn!(
                        connector = %self.info.connector_name,
                        "10-bit XR30 surface unavailable ({err:#}), falling back to 8-bit XRGB8888"
                    );
                    let (comp, surf) = try_create_surface_and_gles(
                        &gbm,
                        width,
                        height,
                        Format::Xrgb8888,
                        false,
                        Arc::clone(&cpu_fallback_active),
                    )?;
                    (comp, surf, false)
                }
            }
        } else {
            let (comp, surf) = try_create_surface_and_gles(
                &gbm,
                width,
                height,
                Format::Xrgb8888,
                false,
                Arc::clone(&cpu_fallback_active),
            )?;
            (comp, surf, false)
        };

        let flip_waiter = self.gpu.register_crtc_waiter(self.crtc_handle);
        // Only mark the CRTC reservation transferred once all fallible init succeeded;
        // otherwise Drop releases the reserved CRTC back to `gpu.used_crtcs`.
        self.released = true;

        Ok(PhysicalOutput {
            info: self.info.clone(),
            gpu: Arc::clone(&self.gpu),
            connector_handle: self.connector_handle,
            crtc_handle: self.crtc_handle,
            mode: self.mode,
            saved_crtc: self.saved_crtc.take(),
            current_bo: None,
            compositor,
            surface,
            _gbm: gbm,
            fb_cache: HashMap::new(),
            initialized_crtc: false,
            ten_bit,
            colorspace_prop: self.colorspace_prop,
            hdr_metadata_prop: self.hdr_metadata_prop,
            physical_is_hdr: false,
            active_hdr_metadata: None,
            hdr_blob_id: None,
            flip_waiter,
        })
    }
}

impl Drop for PhysicalOutputReservation {
    fn drop(&mut self) {
        if !self.released {
            self.gpu.unregister_crtc(self.crtc_handle);
        }
    }
}

pub struct PhysicalOutput {
    pub info: PhysicalInfo,
    gpu: Arc<GpuDevice>,
    connector_handle: connector::Handle,
    crtc_handle: crtc::Handle,
    mode: Mode,
    saved_crtc: Option<crtc::Info>,
    // Drop order is critical: Rust drops fields in declaration order after Drop::drop().
    // `current_bo` must be released before `surface`, `compositor` (EGL/GLES) must tear down
    // before `surface` and `_gbm`, and `surface` must be destroyed before `_gbm`.
    current_bo: Option<BufferObject<()>>,
    compositor: GlesCompositor,
    surface: GbmSurface<()>,
    _gbm: GbmDevice<Card>,
    fb_cache: HashMap<u32, framebuffer::Handle>,
    initialized_crtc: bool,
    ten_bit: bool,
    colorspace_prop: Option<property::Handle>,
    hdr_metadata_prop: Option<property::Handle>,
    physical_is_hdr: bool,
    active_hdr_metadata: Option<[u8; 32]>,
    hdr_blob_id: Option<u64>,
    flip_waiter: Arc<FlipWaiter>,
}

impl PhysicalOutput {
    pub fn probe_only(cfg: &DisplayConfig) -> Result<PhysicalInfo> {
        let (card_path, card) = open_physical_card_for_probe(cfg)?;
        let mut used = HashSet::new();
        let (_conn, conn_name, _crtc, mode, width_mm, height_mm) =
            select_connector_and_mode(&card, cfg, &mut used)?;
        Ok(PhysicalInfo {
            card_path,
            connector_name: conn_name,
            width: mode.size().0 as u32,
            height: mode.size().1 as u32,
            refresh_hz: mode.vrefresh(),
            width_mm,
            height_mm,
        })
    }

    pub fn present_snapshots(&mut self, snaps: &[SlotSnapshot]) -> Result<()> {
        let mut desired_hdr: Option<(u32, [u8; 32])> = None;
        for snap in snaps {
            if let Some(ref frame) = snap.frame {
                if frame.hdr_valid && desired_hdr.is_none() {
                    desired_hdr = Some((frame.colorspace, frame.hdr_metadata));
                }
            }
        }

        if self.ten_bit {
            self.sync_physical_hdr_state(desired_hdr);
        }

        let phys_hdr = self.physical_is_hdr;
        self.compositor.begin_frame()?;

        for snap in snaps {
            if let Some(ref frame) = snap.frame {
                let convert_sdr_to_pq = phys_hdr && !frame.hdr_valid;
                self.compositor.blit_frame(
                    frame,
                    snap.rect.x,
                    snap.rect.y,
                    snap.rect.width,
                    snap.rect.height,
                    convert_sdr_to_pq,
                );
            }
        }

        for snap in snaps {
            if let Some(ref cursor) = snap.cursor {
                self.compositor
                    .blit_cursor(cursor, snap.rect.x, snap.rect.y, phys_hdr);
            }
        }

        self.compositor.end_frame_and_swap()?;

        let next_bo = unsafe {
            self.surface
                .lock_front_buffer()
                .context("lock front GBM buffer")?
        };
        let handle = unsafe { next_bo.handle().u32_ };
        let fb = match self.fb_cache.get(&handle).copied() {
            Some(fb) => fb,
            None => {
                let fb = self
                    .gpu
                    .card
                    .add_planar_framebuffer(&next_bo, FbCmd2Flags::empty())
                    .or_else(|_| self.gpu.card.add_framebuffer(&next_bo, 24, 32))
                    .context("drmModeAddFB2 on GBM buffer")?;
                self.fb_cache.insert(handle, fb);
                fb
            }
        };

        if !self.initialized_crtc {
            let _lock = self.gpu.modeset_lock.lock().unwrap();
            self.gpu
                .card
                .set_crtc(
                    self.crtc_handle,
                    Some(fb),
                    (0, 0),
                    &[self.connector_handle],
                    Some(self.mode),
                )
                .context("initial drmModeSetCrtc")?;
            self.initialized_crtc = true;
            self.current_bo = Some(next_bo);
            return Ok(());
        }

        let before_seq = self.flip_waiter.current_seq();
        if let Err(err) =
            self.gpu
                .card
                .page_flip(self.crtc_handle, fb, PageFlipFlags::EVENT, None)
        {
            // Recover automatically on next frame after suspend/resume (S3/s0ix) or DPMS wake
            // by re-initializing the CRTC via `set_crtc` and re-syncing HDR properties.
            self.initialized_crtc = false;
            self.physical_is_hdr = false;
            self.active_hdr_metadata = None;
            return Err(err).context("drmModePageFlip (will re-initialize CRTC on next frame)");
        }

        if !self.flip_waiter.wait_since(before_seq, Duration::from_secs(1)) {
            // Keep `next_bo` pinned in `current_bo` because the kernel may still scan it out
            // if the flip completes late, and force a clean `set_crtc` on the next frame.
            self.current_bo = Some(next_bo);
            self.initialized_crtc = false;
            self.physical_is_hdr = false;
            self.active_hdr_metadata = None;
            bail!(
                "timed out waiting for DRM page flip completion on {} ({})",
                self.info.card_path,
                self.info.connector_name
            );
        }
        self.current_bo = Some(next_bo);
        Ok(())
    }

    fn sync_physical_hdr_state(&mut self, desired_hdr: Option<(u32, [u8; 32])>) {
        let _lock = self.gpu.modeset_lock.lock().unwrap();
        match desired_hdr {
            Some((colorspace, metadata)) => {
                if self.physical_is_hdr && self.active_hdr_metadata == Some(metadata) {
                    return;
                }
                let cs = if colorspace == HERMES_KMS_COLORSPACE_BT2020_RGB {
                    HERMES_KMS_COLORSPACE_BT2020_RGB as u64
                } else {
                    HERMES_KMS_COLORSPACE_BT2020_RGB as u64
                };
                if let Some(hdr_prop) = self.hdr_metadata_prop {
                    match self.gpu.card.create_property_blob(&metadata) {
                        Ok(property::Value::Blob(blob_id)) => {
                            let mut req = AtomicModeReq::new();
                            if let Some(cs_prop) = self.colorspace_prop {
                                req.add_raw_property(self.connector_handle.into(), cs_prop, cs);
                            }
                            req.add_raw_property(self.connector_handle.into(), hdr_prop, blob_id);
                            if let Err(err) = self
                                .gpu
                                .card
                                .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
                            {
                                warn!(
                                    connector = %self.info.connector_name,
                                    "atomic_commit(ALLOW_MODESET) for HDR10 failed: {err}"
                                );
                                let _ = self.gpu.card.destroy_property_blob(blob_id);
                                return;
                            }
                            if let Some(old_blob) = self.hdr_blob_id.replace(blob_id) {
                                let _ = self.gpu.card.destroy_property_blob(old_blob);
                            }
                            self.physical_is_hdr = true;
                            self.active_hdr_metadata = Some(metadata);
                            info!(
                                connector = %self.info.connector_name,
                                "enabled physical HDR10 output via atomic modeset (BT2020_RGB + HDR_OUTPUT_METADATA)"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(
                                connector = %self.info.connector_name,
                                "failed to create HDR_OUTPUT_METADATA blob: {err}"
                            );
                        }
                    }
                }
            }
            None => {
                if !self.physical_is_hdr {
                    return;
                }
                let mut req = AtomicModeReq::new();
                if let Some(cs_prop) = self.colorspace_prop {
                    req.add_raw_property(
                        self.connector_handle.into(),
                        cs_prop,
                        HERMES_KMS_COLORSPACE_DEFAULT as u64,
                    );
                }
                if let Some(hdr_prop) = self.hdr_metadata_prop {
                    req.add_raw_property(self.connector_handle.into(), hdr_prop, 0);
                }
                if let Err(err) = self
                    .gpu
                    .card
                    .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
                {
                    warn!(
                        connector = %self.info.connector_name,
                        "atomic_commit(ALLOW_MODESET) back to SDR failed: {err}"
                    );
                    // Keep `physical_is_hdr = true` so subsequent SDR frames keep converting to PQ
                    // and the next frame retries transitioning back to SDR.
                    return;
                }
                if let Some(old_blob) = self.hdr_blob_id.take() {
                    let _ = self.gpu.card.destroy_property_blob(old_blob);
                }
                self.physical_is_hdr = false;
                self.active_hdr_metadata = None;
                info!(
                    connector = %self.info.connector_name,
                    "switched physical output back to SDR via atomic modeset"
                );
            }
        }
    }
}

impl Drop for PhysicalOutput {
    fn drop(&mut self) {
        {
            let _lock = self.gpu.modeset_lock.lock().unwrap();
            if let Some(old_blob) = self.hdr_blob_id.take() {
                let _ = self.gpu.card.destroy_property_blob(old_blob);
            }
            if let Some(ref saved) = self.saved_crtc {
                let _ = self.gpu.card.set_crtc(
                    self.crtc_handle,
                    saved.framebuffer(),
                    saved.position(),
                    &[self.connector_handle],
                    saved.mode(),
                );
            }
            for (_, fb) in self.fb_cache.drain() {
                let _ = self.gpu.card.destroy_framebuffer(fb);
            }
        }
        self.gpu.unregister_crtc(self.crtc_handle);
    }
}

pub fn canonical_card_path(path: &str) -> String {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| path.to_string())
}

pub fn resolve_auto_card_path(cfg: &DisplayConfig) -> Result<String> {
    if cfg.card != "auto" {
        return Ok(canonical_card_path(&cfg.card));
    }
    for idx in 0..16 {
        let path = format!("/dev/dri/card{idx}");
        if !std::path::Path::new(&path).exists() {
            continue;
        }
        if crate::hermes::is_hermes_drm_node(&path) {
            continue;
        }
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        let card = Card(file);
        let Ok(res) = card.resource_handles() else {
            continue;
        };
        for &conn_h in res.connectors() {
            if let Ok(conn) = card.get_connector(conn_h, false) {
                if conn.state() != connector::State::Connected {
                    continue;
                }
                if matches!(conn.interface(), connector::Interface::Writeback) {
                    continue;
                }
                if cfg.connector != "auto" {
                    let name = format!("{}-{}", conn.interface().as_str(), conn.interface_id());
                    if name != cfg.connector {
                        continue;
                    }
                }
                return Ok(canonical_card_path(&path));
            }
        }
    }
    bail!(
        "no physical DRM card with a connected monitor matching '{}' found under /dev/dri/card*",
        cfg.connector
    )
}

fn open_physical_card_for_probe(cfg: &DisplayConfig) -> Result<(String, Card)> {
    let path = resolve_auto_card_path(cfg)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open physical DRM card {path}"))?;
    Ok((path, Card(file)))
}

pub fn list_connected_connectors(card: &Card) -> Vec<ConnectedConnector> {
    let Ok(res) = card.resource_handles() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &conn_h in res.connectors() {
        if let Ok(conn) = card.get_connector(conn_h, true) {
            if conn.state() != connector::State::Connected {
                continue;
            }
            if matches!(conn.interface(), connector::Interface::Writeback) {
                continue;
            }
            let name = format!("{}-{}", conn.interface().as_str(), conn.interface_id());
            let (width_mm, height_mm) = conn.size().unwrap_or((0, 0));
            out.push(ConnectedConnector {
                name,
                width_mm,
                height_mm,
            });
        }
    }
    out
}

fn select_connector_and_mode(
    card: &Card,
    cfg: &DisplayConfig,
    reserved_crtcs: &mut HashSet<crtc::Handle>,
) -> Result<(connector::Handle, String, crtc::Handle, Mode, u32, u32)> {
    let res = card.resource_handles().context("drmModeGetResources")?;
    let mut used_crtcs: HashSet<crtc::Handle> = reserved_crtcs.clone();
    for &c_h in res.connectors() {
        if let Ok(c) = card.get_connector(c_h, false) {
            if let Some(enc_h) = c.current_encoder() {
                if let Ok(enc) = card.get_encoder(enc_h) {
                    if let Some(crtc_h) = enc.crtc() {
                        used_crtcs.insert(crtc_h);
                    }
                }
            }
        }
    }

    let mut last_mode_err: Option<anyhow::Error> = None;
    for &conn_h in res.connectors() {
        let Ok(conn) = card.get_connector(conn_h, true) else {
            continue;
        };
        if conn.state() != connector::State::Connected {
            continue;
        }
        if matches!(conn.interface(), connector::Interface::Writeback) {
            continue;
        }
        let name = format!("{}-{}", conn.interface().as_str(), conn.interface_id());
        if cfg.connector != "auto" && cfg.connector != name {
            continue;
        }

        let mode = match choose_mode(conn.modes(), cfg.width, cfg.height, cfg.refresh_hz) {
            Ok(m) => m,
            Err(err) => {
                if cfg.connector == "auto" {
                    debug!(connector = %name, "skipping connector: {err}");
                    last_mode_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        };

        // Pick a CRTC that is NOT already reserved by another DisplayOutput in our daemon.
        let crtc_h = pick_crtc_for_connector(card, &res, &conn, reserved_crtcs, &used_crtcs)
            .with_context(|| format!("no available CRTC for physical connector {name}"))?;
        let (width_mm, height_mm) = conn.size().unwrap_or((0, 0));

        return Ok((conn_h, name, crtc_h, mode, width_mm, height_mm));
    }

    if let Some(err) = last_mode_err {
        bail!(
            "no connected physical connector matching '{}' had a usable mode (last error: {err})",
            cfg.connector
        );
    }
    bail!(
        "no connected physical connector matching '{}' found",
        cfg.connector
    )
}

fn pick_crtc_for_connector(
    card: &Card,
    res: &drm::control::ResourceHandles,
    conn: &connector::Info,
    reserved_crtcs: &HashSet<crtc::Handle>,
    used_crtcs: &HashSet<crtc::Handle>,
) -> Option<crtc::Handle> {
    // 1. Prefer current CRTC if not already reserved by another active output in this daemon.
    if let Some(enc_h) = conn.current_encoder() {
        if let Ok(enc) = card.get_encoder(enc_h) {
            if let Some(crtc_h) = enc.crtc() {
                if !reserved_crtcs.contains(&crtc_h) {
                    return Some(crtc_h);
                }
            }
        }
    }

    // 2. Prefer a compatible CRTC that is completely unused, else compatible & not reserved by us.
    let mut first_unreserved_compat = None;
    for &enc_h in conn.encoders() {
        let Ok(enc) = card.get_encoder(enc_h) else {
            continue;
        };
        let compat = enc.possible_crtcs();
        for candidate in res.filter_crtcs(compat) {
            if !used_crtcs.contains(&candidate) {
                return Some(candidate);
            }
            if !reserved_crtcs.contains(&candidate) && first_unreserved_compat.is_none() {
                first_unreserved_compat = Some(candidate);
            }
        }
    }
    if first_unreserved_compat.is_some() {
        return first_unreserved_compat;
    }

    // 3. Fallback: any CRTC not reserved by us.
    res.crtcs()
        .iter()
        .copied()
        .find(|c| !used_crtcs.contains(c))
        .or_else(|| res.crtcs().iter().copied().find(|c| !reserved_crtcs.contains(c)))
}

fn pick_refresh_index(refreshes: &[u32], req_hz: u32) -> usize {
    if req_hz > 0 {
        if let Some(exact) = refreshes.iter().position(|&hz| hz == req_hz) {
            return exact;
        }
        // Prefer the highest advertised refresh rate <= requested (e.g. 60 requested -> 59Hz for 59.94Hz).
        if let Some((idx, _)) = refreshes
            .iter()
            .enumerate()
            .filter(|&(_, &hz)| hz <= req_hz)
            .max_by_key(|&(_, &hz)| hz)
        {
            return idx;
        }
        // Otherwise pick the closest rate above requested.
        if let Some((idx, _)) = refreshes.iter().enumerate().min_by_key(|&(_, &hz)| hz) {
            return idx;
        }
    }
    refreshes
        .iter()
        .enumerate()
        .max_by_key(|&(_, &hz)| hz)
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn choose_mode(modes: &[Mode], req_w: u32, req_h: u32, req_hz: u32) -> Result<Mode> {
    if modes.is_empty() {
        bail!("physical connector reported zero display modes");
    }

    let (target_w, target_h) = if req_w > 0 && req_h > 0 {
        (req_w as u16, req_h as u16)
    } else {
        let pref = modes
            .iter()
            .find(|m| m.mode_type().contains(drm::control::ModeTypeFlags::PREFERRED))
            .unwrap_or(&modes[0]);
        pref.size()
    };

    let matching: Vec<&Mode> = modes
        .iter()
        .filter(|m| m.size() == (target_w, target_h))
        .collect();

    if matching.is_empty() {
        bail!("requested resolution {target_w}x{target_h} not advertised by physical connector");
    }

    let refreshes: Vec<u32> = matching.iter().map(|m| m.vrefresh()).collect();
    let best_idx = pick_refresh_index(&refreshes, req_hz);
    Ok(*matching[best_idx])
}

fn try_create_surface_and_gles(
    gbm: &GbmDevice<Card>,
    width: u32,
    height: u32,
    format: Format,
    ten_bit: bool,
    cpu_fallback_active: Arc<AtomicBool>,
) -> Result<(GlesCompositor, GbmSurface<()>)> {
    let surface = gbm
        .create_surface::<()>(
            width,
            height,
            format,
            BufferObjectFlags::SCANOUT | BufferObjectFlags::RENDERING,
        )
        .with_context(|| format!("create GBM scanout surface ({format:?})"))?;

    let compositor = unsafe {
        GlesCompositor::new(
            gbm.as_raw() as *mut c_void,
            surface.as_raw() as *mut c_void,
            width,
            height,
            ten_bit,
            cpu_fallback_active,
        )?
    };
    // Return `compositor` first so tuple unwinding drops it before `surface`.
    Ok((compositor, surface))
}

fn reset_sdr_color_pipeline(
    card: &Card,
    conn: connector::Handle,
    crtc_h: crtc::Handle,
) -> (Option<property::Handle>, Option<property::Handle>) {
    let mut colorspace_prop = None;
    let mut hdr_metadata_prop = None;

    if let Ok(props) = card.get_properties(conn) {
        for (&prop_h, _) in props.iter() {
            if let Ok(info) = card.get_property(prop_h) {
                let name = info.name().to_string_lossy();
                if name.as_ref() == "Colorspace" {
                    colorspace_prop = Some(prop_h);
                    if let Err(err) = card.set_property(conn, prop_h, 0) {
                        debug!("could not reset connector property {name}: {err}");
                    } else {
                        info!("reset physical connector property {name} = 0 (SDR)");
                    }
                } else if name.as_ref() == "HDR_OUTPUT_METADATA" {
                    hdr_metadata_prop = Some(prop_h);
                    if let Err(err) = card.set_property(conn, prop_h, 0) {
                        debug!("could not reset connector property {name}: {err}");
                    } else {
                        info!("reset physical connector property {name} = 0 (SDR)");
                    }
                }
            }
        }
    }

    if let Ok(props) = card.get_properties(crtc_h) {
        for (&prop_h, _) in props.iter() {
            if let Ok(info) = card.get_property(prop_h) {
                let name = info.name().to_string_lossy();
                if matches!(name.as_ref(), "GAMMA_LUT" | "DEGAMMA_LUT" | "CTM") {
                    if let Err(err) = card.set_property(crtc_h, prop_h, 0) {
                        debug!("could not reset CRTC property {name}: {err}");
                    } else {
                        info!("reset physical CRTC property {name} = 0 (linear identity)");
                    }
                }
            }
        }
    }

    (colorspace_prop, hdr_metadata_prop)
}

#[cfg(test)]
mod tests {
    use super::pick_refresh_index;

    #[test]
    fn pick_refresh_prefers_exact_then_closest_not_exceeding_requested() {
        let rates = [144, 120, 59, 50];
        assert_eq!(rates[pick_refresh_index(&rates, 0)], 144);
        assert_eq!(rates[pick_refresh_index(&rates, 120)], 120);
        // 60Hz requested when connector advertises 59.94Hz (integer 59) picks 59, not 144.
        assert_eq!(rates[pick_refresh_index(&rates, 60)], 59);
        // Below all available rates picks the lowest rate above requested.
        assert_eq!(rates[pick_refresh_index(&rates, 30)], 50);
    }
}
