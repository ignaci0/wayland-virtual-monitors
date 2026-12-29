use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use anyhow::{bail, Context, Result};
use drm::control::{
    atomic::AtomicModeReq, connector, crtc, framebuffer, property, AtomicCommitFlags,
    Device as ControlDevice, Event, FbCmd2Flags, Mode, PageFlipFlags,
};
use drm::Device as DrmDevice;
use gbm::{AsRaw, BufferObject, BufferObjectFlags, Device as GbmDevice, Format, Surface as GbmSurface};
use tracing::{debug, info, warn};

use vmon_core::config::PhysicalConfig;
use vmon_core::hermes_uapi::{HERMES_KMS_COLORSPACE_BT2020_RGB, HERMES_KMS_COLORSPACE_DEFAULT};

use crate::gles::GlesCompositor;
use crate::hermes::VirtualOutputSlot;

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
}

pub struct PhysicalDisplay {
    pub info: PhysicalInfo,
    card: Card,
    connector_handle: connector::Handle,
    crtc_handle: crtc::Handle,
    mode: Mode,
    saved_crtc: Option<crtc::Info>,
    _gbm: GbmDevice<Card>,
    surface: GbmSurface<()>,
    compositor: GlesCompositor,
    fb_cache: HashMap<u32, framebuffer::Handle>,
    current_bo: Option<BufferObject<()>>,
    initialized_crtc: bool,
    ten_bit: bool,
    colorspace_prop: Option<property::Handle>,
    hdr_metadata_prop: Option<property::Handle>,
    physical_is_hdr: bool,
    active_hdr_metadata: Option<[u8; 32]>,
    hdr_blob_id: Option<u64>,
}

impl PhysicalDisplay {
    pub fn probe_only(cfg: &PhysicalConfig) -> Result<PhysicalInfo> {
        let (card_path, card) = open_physical_card(&cfg.card)?;
        let (_conn, conn_name, _crtc, mode) = select_connector_and_mode(&card, cfg)?;
        Ok(PhysicalInfo {
            card_path,
            connector_name: conn_name,
            width: mode.size().0 as u32,
            height: mode.size().1 as u32,
            refresh_hz: mode.vrefresh(),
        })
    }

    pub fn open(cfg: &PhysicalConfig, hdr_enable: bool) -> Result<Self> {
        let (card_path, card) = open_physical_card(&cfg.card)?;
        let (connector_handle, connector_name, crtc_handle, mode) =
            select_connector_and_mode(&card, cfg)?;

        let width = mode.size().0 as u32;
        let height = mode.size().1 as u32;
        let refresh_hz = mode.vrefresh();

        info!(
            card = %card_path,
            connector = %connector_name,
            width,
            height,
            refresh_hz,
            hdr_enable,
            "selected physical ultrawide display"
        );

        card.acquire_master_lock().with_context(|| {
            format!(
                "failed to acquire DRM master on {card_path} (another display server or kmscon owns it; isolate {card_path} from seat0 via udev before starting)"
            )
        })?;

        // Reset any leftover HDR / BT.2020 / Gamma LUT state on the physical connector & CRTC
        // so SDR sRGB frames aren't displayed with blown-out contrast/saturation.
        let (colorspace_prop, hdr_metadata_prop) =
            reset_sdr_color_pipeline(&card, connector_handle, crtc_handle);

        let saved_crtc = card.get_crtc(crtc_handle).ok();

        // Duplicate fd for GBM so Card retains direct DRM control handle.
        let gbm_file = card.0.try_clone().context("clone DRM fd for GBM")?;
        let gbm = GbmDevice::new(Card(gbm_file)).context("create GBM device on physical card")?;

        // Try 10-bit XRGB2101010 when HDR is enabled; fall back gracefully to 8-bit XRGB8888.
        let (surface, compositor, ten_bit) = if hdr_enable {
            match try_create_surface_and_gles(&gbm, width, height, Format::Xrgb2101010, true) {
                Ok((surf, comp)) => {
                    info!("initialized 10-bit XRGB2101010 (XR30) HDR-capable scanout surface");
                    (surf, comp, true)
                }
                Err(err) => {
                    warn!("10-bit XR30 surface unavailable ({err:#}), falling back to 8-bit XRGB8888");
                    let (surf, comp) =
                        try_create_surface_and_gles(&gbm, width, height, Format::Xrgb8888, false)?;
                    (surf, comp, false)
                }
            }
        } else {
            let (surf, comp) =
                try_create_surface_and_gles(&gbm, width, height, Format::Xrgb8888, false)?;
            (surf, comp, false)
        };

        Ok(Self {
            info: PhysicalInfo {
                card_path,
                connector_name,
                width,
                height,
                refresh_hz,
            },
            card,
            connector_handle,
            crtc_handle,
            mode,
            saved_crtc,
            _gbm: gbm,
            surface,
            compositor,
            fb_cache: HashMap::new(),
            current_bo: None,
            initialized_crtc: false,
            ten_bit,
            colorspace_prop,
            hdr_metadata_prop,
            physical_is_hdr: false,
            active_hdr_metadata: None,
            hdr_blob_id: None,
        })
    }

    pub fn present(&mut self, slots: &[VirtualOutputSlot]) -> Result<()> {
        // Snapshot Arc handles to frames & cursors so their DMA-BUF fds stay alive
        // until AFTER glFinish() completes in end_frame_and_swap().
        let mut frame_snaps = Vec::with_capacity(slots.len());
        let mut cursor_snaps = Vec::with_capacity(slots.len());
        let mut desired_hdr: Option<(u32, [u8; 32])> = None;

        for slot in slots {
            if let Ok(guard) = slot.state.lock() {
                if let Some(ref frame) = guard.latest_frame {
                    if frame.hdr_valid && desired_hdr.is_none() {
                        desired_hdr = Some((frame.colorspace, frame.hdr_metadata));
                    }
                    frame_snaps.push((slot.rect.clone(), std::sync::Arc::clone(frame)));
                }
                if let Some(ref cursor) = guard.latest_cursor {
                    cursor_snaps.push((slot.rect.clone(), std::sync::Arc::clone(cursor)));
                }
            }
        }

        if self.ten_bit {
            self.sync_physical_hdr_state(desired_hdr);
        }

        let phys_hdr = self.physical_is_hdr;
        self.compositor.begin_frame();

        // 1. Blit every active virtual monitor into its configured physical region.
        for (rect, frame) in &frame_snaps {
            let convert_sdr_to_pq = phys_hdr && !frame.hdr_valid;
            self.compositor.blit_frame(
                frame,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                convert_sdr_to_pq,
            );
        }

        // 2. Overlay any visible hardware cursor plane on top.
        for (rect, cursor) in &cursor_snaps {
            // Cursor buffers are sRGB ARGB8888; convert to PQ when physical output is HDR.
            self.compositor
                .blit_cursor(cursor, rect.x, rect.y, phys_hdr);
        }

        self.compositor.end_frame_and_swap()?;
        drop(frame_snaps);
        drop(cursor_snaps);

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
                    .card
                    .add_planar_framebuffer(&next_bo, FbCmd2Flags::empty())
                    .or_else(|_| self.card.add_framebuffer(&next_bo, 24, 32))
                    .context("drmModeAddFB2 on GBM buffer")?;
                self.fb_cache.insert(handle, fb);
                fb
            }
        };

        if !self.initialized_crtc {
            self.card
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

        self.card
            .page_flip(self.crtc_handle, fb, PageFlipFlags::EVENT, None)
            .context("drmModePageFlip")?;

        // Wait for VSync flip completion before releasing previous front buffer.
        self.wait_page_flip()?;
        self.current_bo = Some(next_bo);
        Ok(())
    }

    fn sync_physical_hdr_state(&mut self, desired_hdr: Option<(u32, [u8; 32])>) {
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
                    match self.card.create_property_blob(&metadata) {
                        Ok(property::Value::Blob(blob_id)) => {
                            let mut req = AtomicModeReq::new();
                            if let Some(cs_prop) = self.colorspace_prop {
                                req.add_raw_property(self.connector_handle.into(), cs_prop, cs);
                            }
                            req.add_raw_property(self.connector_handle.into(), hdr_prop, blob_id);
                            if let Err(err) = self
                                .card
                                .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
                            {
                                warn!(
                                    "atomic_commit(ALLOW_MODESET) for HDR10 failed: {err}"
                                );
                                let _ = self.card.destroy_property_blob(blob_id);
                                return;
                            }
                            if let Some(old_blob) = self.hdr_blob_id.replace(blob_id) {
                                let _ = self.card.destroy_property_blob(old_blob);
                            }
                            self.physical_is_hdr = true;
                            self.active_hdr_metadata = Some(metadata);
                            info!("enabled physical HDR10 output via atomic modeset (BT2020_RGB + HDR_OUTPUT_METADATA)");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!("failed to create HDR_OUTPUT_METADATA blob: {err}");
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
                    .card
                    .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
                {
                    warn!("atomic_commit(ALLOW_MODESET) back to SDR failed: {err}");
                }
                if let Some(old_blob) = self.hdr_blob_id.take() {
                    let _ = self.card.destroy_property_blob(old_blob);
                }
                self.physical_is_hdr = false;
                self.active_hdr_metadata = None;
                info!("switched physical output back to SDR via atomic modeset");
            }
        }
    }

    fn wait_page_flip(&self) -> Result<()> {
        let fd = self.card.0.as_raw_fd();
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 200) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                bail!("poll on DRM fd failed: {err}");
            }
            if rc == 0 {
                debug!("page flip wait timed out");
                return Ok(());
            }
            for ev in self.card.receive_events().context("receive DRM events")? {
                if matches!(ev, Event::PageFlip(_)) {
                    return Ok(());
                }
            }
        }
    }
}

impl Drop for PhysicalDisplay {
    fn drop(&mut self) {
        if let Some(old_blob) = self.hdr_blob_id.take() {
            let _ = self.card.destroy_property_blob(old_blob);
        }
        if let Some(ref saved) = self.saved_crtc {
            let _ = self.card.set_crtc(
                self.crtc_handle,
                saved.framebuffer(),
                saved.position(),
                &[self.connector_handle],
                saved.mode(),
            );
        }
        for (_, fb) in self.fb_cache.drain() {
            let _ = self.card.destroy_framebuffer(fb);
        }
    }
}

fn open_physical_card(card_cfg: &str) -> Result<(String, Card)> {
    if card_cfg != "auto" {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(card_cfg)
            .with_context(|| format!("open physical DRM card {card_cfg}"))?;
        return Ok((card_cfg.to_string(), Card(file)));
    }

    for idx in 0..16 {
        let path = format!("/dev/dri/card{idx}");
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        let card = Card(file);
        let Ok(res) = card.resource_handles() else {
            continue;
        };
        for &conn_h in res.connectors() {
            if let Ok(conn) = card.get_connector(conn_h, false) {
                if conn.state() == connector::State::Connected {
                    return Ok((path, card));
                }
            }
        }
    }
    bail!("no physical DRM card with a connected monitor found under /dev/dri/card*")
}

fn select_connector_and_mode(
    card: &Card,
    cfg: &PhysicalConfig,
) -> Result<(connector::Handle, String, crtc::Handle, Mode)> {
    let res = card.resource_handles().context("drmModeGetResources")?;
    for &conn_h in res.connectors() {
        let Ok(conn) = card.get_connector(conn_h, true) else {
            continue;
        };
        if conn.state() != connector::State::Connected {
            continue;
        }
        let name = format!("{}-{}", conn.interface().as_str(), conn.interface_id());
        if cfg.connector != "auto" && cfg.connector != name {
            continue;
        }

        let mode = choose_mode(conn.modes(), cfg.width, cfg.height, cfg.refresh_hz)?;
        let crtc_h = conn
            .current_encoder()
            .and_then(|enc_h| card.get_encoder(enc_h).ok())
            .and_then(|enc| enc.crtc())
            .or_else(|| res.crtcs().first().copied())
            .context("no available CRTC for physical connector")?;

        return Ok((conn_h, name, crtc_h, mode));
    }

    bail!(
        "no connected physical connector matching '{}' found",
        cfg.connector
    )
}

fn choose_mode(modes: &[Mode], req_w: u32, req_h: u32, req_hz: u32) -> Result<Mode> {
    if modes.is_empty() {
        bail!("physical connector reported zero display modes");
    }

    // Filter by requested resolution if provided, otherwise use the preferred (or first) mode's resolution.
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

    if req_hz > 0 {
        if let Some(exact) = matching.iter().find(|m| m.vrefresh() == req_hz) {
            return Ok(**exact);
        }
    }

    // Pick highest refresh rate for the target resolution (e.g., 100Hz on HDMI, 140Hz on DP).
    let best = matching
        .into_iter()
        .max_by_key(|m| m.vrefresh())
        .expect("matching is non-empty");
    Ok(*best)
}

fn try_create_surface_and_gles(
    gbm: &GbmDevice<Card>,
    width: u32,
    height: u32,
    format: Format,
    ten_bit: bool,
) -> Result<(GbmSurface<()>, GlesCompositor)> {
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
        )?
    };
    Ok((surface, compositor))
}

fn reset_sdr_color_pipeline(
    card: &Card,
    conn: connector::Handle,
    crtc_h: crtc::Handle,
) -> (Option<property::Handle>, Option<property::Handle>) {
    let _ = card.set_client_capability(drm::ClientCapability::Atomic, true);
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
