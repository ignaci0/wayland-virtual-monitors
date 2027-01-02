//! Rust UAPI bindings for Hermes-KMS v0.5.0 (UAPI v15).
//! Subset matching `third_party/Hermes-KMS/include/uapi/drm/hermes_kms_drm.h`.

use std::mem::size_of;

pub const HERMES_KMS_UAPI_VERSION: u32 = 15;
pub const HERMES_KMS_NAME_LEN: usize = 32;

// Capability flags
pub const HERMES_KMS_CAP_VIRTUAL_OUTPUT: u64 = 1 << 0;
pub const HERMES_KMS_CAP_OUTPUT_CONTROL: u64 = 1 << 1;
pub const HERMES_KMS_CAP_FRAME_ACQUIRE: u64 = 1 << 5;
pub const HERMES_KMS_CAP_DMABUF_EXPORT: u64 = 1 << 6;
pub const HERMES_KMS_CAP_FRAME_WAIT: u64 = 1 << 9;
pub const HERMES_KMS_CAP_MULTI_OUTPUT: u64 = 1 << 11;
pub const HERMES_KMS_CAP_SESSION_TOKEN: u64 = 1 << 14;
pub const HERMES_KMS_CAP_CURSOR_CAPTURE: u64 = 1 << 15;
pub const HERMES_KMS_CAP_DYNAMIC_DEVICES: u64 = 1 << 16;
pub const HERMES_KMS_CAP_FRAME_COLOR: u64 = 1 << 18;
pub const HERMES_KMS_CAP_SDR_ONLY_OUTPUT: u64 = 1 << 19;
pub const HERMES_KMS_CAP_SYNC_FILE: u64 = 1 << 35;

// Status flags
pub const HERMES_KMS_STATUS_OUTPUT_ENABLED: u64 = 1 << 0;
pub const HERMES_KMS_STATUS_CONNECTED: u64 = 1 << 1;
pub const HERMES_KMS_STATUS_SCANOUT_ACTIVE: u64 = 1 << 2;
pub const HERMES_KMS_STATUS_FRAME_VALID: u64 = 1 << 3;
pub const HERMES_KMS_STATUS_DMABUF_EXPORT_READY: u64 = 1 << 4;
pub const HERMES_KMS_STATUS_SESSION_OWNED: u64 = 1 << 5;

// Frame acquire flags
pub const HERMES_KMS_FRAME_REQUEST_DMABUF: u64 = 1 << 0;
pub const HERMES_KMS_FRAME_METADATA_VALID: u64 = 1 << 1;
pub const HERMES_KMS_FRAME_DMABUF_VALID: u64 = 1 << 2;
pub const HERMES_KMS_FRAME_SYNC_FILE_VALID: u64 = 1 << 3;
pub const HERMES_KMS_FRAME_COPY_FALLBACK_REQUIRED: u64 = 1 << 4;
pub const HERMES_KMS_FRAME_REQUEST_SYNC_FILE: u64 = 1 << 5;
pub const HERMES_KMS_FRAME_DAMAGE_VALID: u64 = 1 << 6;

// Wait update flags
pub const HERMES_KMS_WAIT_UPDATE_FRAME_READY: u64 = 1 << 0;
pub const HERMES_KMS_WAIT_UPDATE_CURSOR_READY: u64 = 1 << 1;

// Cursor flags
pub const HERMES_KMS_CURSOR_REQUEST_DMABUF: u64 = 1 << 0;
pub const HERMES_KMS_CURSOR_REQUEST_SYNC_FILE: u64 = 1 << 1;
pub const HERMES_KMS_CURSOR_METADATA_VALID: u64 = 1 << 2;
pub const HERMES_KMS_CURSOR_VISIBLE: u64 = 1 << 3;
pub const HERMES_KMS_CURSOR_POSITION_VALID: u64 = 1 << 4;
pub const HERMES_KMS_CURSOR_HOTSPOT_VALID: u64 = 1 << 5;
pub const HERMES_KMS_CURSOR_BUFFER_VALID: u64 = 1 << 6;
pub const HERMES_KMS_CURSOR_DMABUF_VALID: u64 = 1 << 7;
pub const HERMES_KMS_CURSOR_SYNC_FILE_VALID: u64 = 1 << 8;
pub const HERMES_KMS_CURSOR_GEOMETRY_VALID: u64 = 1 << 9;

// SET_OUTPUT request flags
pub const HERMES_KMS_SET_OUTPUT_SDR_ONLY: u32 = 1 << 0;

// Frame color flags & values
pub const HERMES_KMS_COLORSPACE_DEFAULT: u32 = 0;
pub const HERMES_KMS_COLORSPACE_BT2020_RGB: u32 = 9;
pub const HERMES_KMS_COLOR_VALID: u32 = 1 << 0;
pub const HERMES_KMS_COLOR_HDR_VALID: u32 = 1 << 1;

// Session access operations
pub const HERMES_KMS_SESSION_ACCESS_GET_TOKEN: u32 = 1;
pub const HERMES_KMS_SESSION_ACCESS_BIND: u32 = 2;
pub const HERMES_KMS_SESSION_ACCESS_UNBIND: u32 = 3;

// DRM ioctl encoding helpers (Linux x86_64/arm64 generic _IOC)
const DRM_IOCTL_BASE: u32 = b'd' as u32;
const DRM_COMMAND_BASE: u32 = 0x40;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u32, nr: u32, size: usize) -> libc::c_ulong {
    (((dir) << IOC_DIRSHIFT)
        | ((ty) << IOC_TYPESHIFT)
        | ((nr) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

const fn drm_ior<T>(cmd: u32) -> libc::c_ulong {
    ioc(IOC_READ, DRM_IOCTL_BASE, DRM_COMMAND_BASE + cmd, size_of::<T>())
}

const fn drm_iowr<T>(cmd: u32) -> libc::c_ulong {
    ioc(
        IOC_READ | IOC_WRITE,
        DRM_IOCTL_BASE,
        DRM_COMMAND_BASE + cmd,
        size_of::<T>(),
    )
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmHermesKmsVersion {
    pub uapi_version: u32,
    pub driver_major: u32,
    pub driver_minor: u32,
    pub driver_patch: u32,
    pub driver_name: [u8; HERMES_KMS_NAME_LEN],
}

impl Default for DrmHermesKmsVersion {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHermesKmsCaps {
    pub flags: u64,
    pub min_width: u32,
    pub min_height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub preferred_width: u32,
    pub preferred_height: u32,
    pub max_refresh_hz: u32,
    pub output_count: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmHermesKmsSelectOutput {
    pub output_index: u32,
    pub flags: u32,
    pub selected_output_index: u32,
    pub output_count: u32,
    pub output_name: [u8; HERMES_KMS_NAME_LEN],
    pub reserved: [u32; 8],
}

impl Default for DrmHermesKmsSelectOutput {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHermesKmsSetOutput {
    pub enabled: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub flags: u32,
    pub result_flags: u32,
    pub session_id: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmHermesKmsAcquireFrame {
    pub flags: u64,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub modifier: u64,
    pub framebuffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub plane_count: u32,
    pub pitch: [u32; 4],
    pub offset: [u32; 4],
    pub dma_buf_fd: [i32; 4],
    pub sync_file_fd: i32,
    pub reserved0: u32,
    pub damage_x1: u32,
    pub damage_y1: u32,
    pub damage_x2: u32,
    pub damage_y2: u32,
    pub reserved: [u64; 6],
}

impl Default for DrmHermesKmsAcquireFrame {
    fn default() -> Self {
        let mut s: Self = unsafe { std::mem::zeroed() };
        s.dma_buf_fd = [-1; 4];
        s.sync_file_fd = -1;
        s
    }
}

/// Matches Linux `struct hdr_metadata_infoframe` (26 bytes) inside `struct hdr_output_metadata` (32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HdrOutputMetadata {
    pub metadata_type: u32,
    pub raw_infoframe: [u8; 28],
}

impl Default for HdrOutputMetadata {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmHermesKmsFrameColor {
    pub flags: u32,
    pub colorspace: u32,
    pub hdr: HdrOutputMetadata,
    pub reserved: [u32; 2],
}

impl Default for DrmHermesKmsFrameColor {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHermesKmsAcquireFrame2 {
    pub frame: DrmHermesKmsAcquireFrame,
    pub color: DrmHermesKmsFrameColor,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHermesKmsWaitUpdate {
    pub flags: u64,
    pub after_frame_sequence: u64,
    pub after_cursor_sequence: u64,
    pub frame_sequence: u64,
    pub cursor_sequence: u64,
    pub frame_timestamp_ns: u64,
    pub cursor_timestamp_ns: u64,
    pub status_flags: u64,
    pub timeout_ms: u32,
    pub reserved0: u32,
    pub reserved: [u64; 5],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DrmHermesKmsAcquireCursor {
    pub flags: u64,
    pub sequence: u64,
    pub image_sequence: u64,
    pub timestamp_ns: u64,
    pub modifier: u64,
    pub session_id: u64,
    pub position_x: i32,
    pub position_y: i32,
    pub crtc_x: i32,
    pub crtc_y: i32,
    pub crtc_w: u32,
    pub crtc_h: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub framebuffer_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub plane_count: u32,
    pub pitch: [u32; 4],
    pub offset: [u32; 4],
    pub dma_buf_fd: [i32; 4],
    pub sync_file_fd: i32,
    pub reserved0: u32,
    pub reserved_alignment: u32,
    pub reserved: [u64; 6],
}

impl Default for DrmHermesKmsAcquireCursor {
    fn default() -> Self {
        let mut s: Self = unsafe { std::mem::zeroed() };
        s.dma_buf_fd = [-1; 4];
        s.sync_file_fd = -1;
        s
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DrmHermesKmsSessionAccess {
    pub token: [u64; 2],
    pub session_id: u64,
    pub operation: u32,
    pub output_index: u32,
    pub flags: u32,
    pub result_flags: u32,
    pub reserved: [u64; 4],
}

pub const DRM_IOCTL_HERMES_KMS_GET_VERSION: libc::c_ulong = drm_ior::<DrmHermesKmsVersion>(0x00);
pub const DRM_IOCTL_HERMES_KMS_GET_CAPS: libc::c_ulong = drm_ior::<DrmHermesKmsCaps>(0x01);
pub const DRM_IOCTL_HERMES_KMS_SET_OUTPUT: libc::c_ulong = drm_iowr::<DrmHermesKmsSetOutput>(0x03);
pub const DRM_IOCTL_HERMES_KMS_ACQUIRE_FRAME: libc::c_ulong =
    drm_iowr::<DrmHermesKmsAcquireFrame>(0x04);
pub const DRM_IOCTL_HERMES_KMS_SELECT_OUTPUT: libc::c_ulong =
    drm_iowr::<DrmHermesKmsSelectOutput>(0x08);
pub const DRM_IOCTL_HERMES_KMS_SESSION_ACCESS: libc::c_ulong =
    drm_iowr::<DrmHermesKmsSessionAccess>(0x09);
pub const DRM_IOCTL_HERMES_KMS_ACQUIRE_CURSOR: libc::c_ulong =
    drm_iowr::<DrmHermesKmsAcquireCursor>(0x0a);
pub const DRM_IOCTL_HERMES_KMS_WAIT_UPDATE: libc::c_ulong =
    drm_iowr::<DrmHermesKmsWaitUpdate>(0x0b);
pub const DRM_IOCTL_HERMES_KMS_ACQUIRE_FRAME2: libc::c_ulong =
    drm_iowr::<DrmHermesKmsAcquireFrame2>(0x0c);

/// DRM_IOCTL_VERSION for identifying driver name ("hermes-kms") safely before issuing private ioctls.
#[repr(C)]
pub struct DrmVersion {
    pub version_major: libc::c_int,
    pub version_minor: libc::c_int,
    pub version_patchlevel: libc::c_int,
    pub name_len: libc::size_t,
    pub name: *mut libc::c_char,
    pub date_len: libc::size_t,
    pub date: *mut libc::c_char,
    pub desc_len: libc::size_t,
    pub desc: *mut libc::c_char,
}

impl Default for DrmVersion {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

pub const DRM_IOCTL_VERSION: libc::c_ulong =
    ioc(IOC_READ | IOC_WRITE, DRM_IOCTL_BASE, 0x00, size_of::<DrmVersion>());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uapi_struct_sizes_match_c_abi() {
        assert_eq!(size_of::<DrmHermesKmsVersion>(), 48);
        assert_eq!(size_of::<DrmHermesKmsCaps>(), 40);
        assert_eq!(size_of::<DrmHermesKmsSelectOutput>(), 80);
        assert_eq!(size_of::<DrmHermesKmsSetOutput>(), 32);
        assert_eq!(size_of::<DrmHermesKmsAcquireFrame>(), 176);
        assert_eq!(size_of::<HdrOutputMetadata>(), 32);
        assert_eq!(size_of::<DrmHermesKmsFrameColor>(), 48);
        assert_eq!(size_of::<DrmHermesKmsAcquireFrame2>(), 224);
        assert_eq!(size_of::<DrmHermesKmsWaitUpdate>(), 112);
        assert_eq!(size_of::<DrmHermesKmsAcquireCursor>(), 224);
        assert_eq!(size_of::<DrmHermesKmsSessionAccess>(), 72);
    }

    #[test]
    fn ioctl_numbers_match_linux_drm_abi() {
        assert_eq!(DRM_IOCTL_HERMES_KMS_GET_VERSION, 0x8030_6440);
        assert_eq!(DRM_IOCTL_HERMES_KMS_GET_CAPS, 0x8028_6441);
        assert_eq!(DRM_IOCTL_HERMES_KMS_SET_OUTPUT, 0xc020_6443);
        assert_eq!(DRM_IOCTL_HERMES_KMS_ACQUIRE_FRAME, 0xc0b0_6444);
        assert_eq!(DRM_IOCTL_HERMES_KMS_SELECT_OUTPUT, 0xc050_6448);
        assert_eq!(DRM_IOCTL_HERMES_KMS_SESSION_ACCESS, 0xc048_6449);
        assert_eq!(DRM_IOCTL_HERMES_KMS_ACQUIRE_CURSOR, 0xc0e0_644a);
        assert_eq!(DRM_IOCTL_HERMES_KMS_WAIT_UPDATE, 0xc070_644b);
        assert_eq!(DRM_IOCTL_HERMES_KMS_ACQUIRE_FRAME2, 0xc0e0_644c);
    }
}
