use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_SOCKET_PATH: &str = "/run/vmon/presenter.sock";
/// Hard per-card virtual output limit enforced by Hermes-KMS (`HERMES_KMS_MAX_OUTPUTS`).
pub const MAX_VIRTUAL_OUTPUTS: u32 = 8;

/// Hermes-KMS configfs `monitor_name` length limit (`docs/configfs.md`).
pub const MAX_MONITOR_NAME_LEN: usize = 12;
/// Hermes-KMS configfs `output_prefix` length limit (`docs/configfs.md`).
pub const MAX_OUTPUT_PREFIX_LEN: usize = 20;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config TOML: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

/// Top-level configuration. Legacy single-display `[physical]` / top-level `[layouts.*]`
/// sections are ignored on parse and cleaned out on save; at least one `[[displays]]` entry
/// is required.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmonConfig {
    #[serde(default = "default_socket_path")]
    pub socket_path: String,
    /// Automatically expose any unconfigured connected monitor on an isolated DRM card as a
    /// 1:1 fullscreen passthrough virtual output so no screen on that GPU stays blank.
    #[serde(default = "default_true")]
    pub auto_passthrough_siblings: bool,
    #[serde(default)]
    pub displays: Vec<DisplayConfig>,
}

fn default_socket_path() -> String {
    DEFAULT_SOCKET_PATH.to_string()
}

fn default_true() -> bool {
    true
}

fn default_auto() -> String {
    "auto".to_string()
}

fn default_fullscreen_name() -> String {
    "fullscreen".to_string()
}

fn default_max_outputs() -> u32 {
    4
}

fn default_monitor_name() -> String {
    "VirtualMon".to_string()
}

fn default_output_prefix() -> String {
    "VMON-".to_string()
}

fn default_fullscreen_layouts() -> BTreeMap<String, LayoutProfile> {
    let mut map = BTreeMap::new();
    map.insert(
        "fullscreen".to_string(),
        LayoutProfile {
            description: "Single full-screen virtual monitor matching the physical display"
                .to_string(),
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
    map
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayConfig {
    /// Optional friendly label. When omitted, defaults to the connector name (or
    /// `cardN:connector` / `display-N` when disambiguation is needed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Path like "/dev/dri/card1" or "auto".
    #[serde(default = "default_auto")]
    pub card: String,
    /// Connector name like "HDMI-A-2" / "DP-1" / "eDP-1", or "auto".
    #[serde(default = "default_auto")]
    pub connector: String,
    /// Desired width (0 = preferred mode).
    #[serde(default)]
    pub width: u32,
    /// Desired height (0 = preferred mode).
    #[serde(default)]
    pub height: u32,
    /// Desired refresh rate in Hz (0 = highest available for chosen mode).
    #[serde(default)]
    pub refresh_hz: u32,
    /// When `true`, lock this connector to 1:1 fullscreen passthrough on an isolated card
    /// (single virtual output matching native resolution/Hz/HDR).
    #[serde(default)]
    pub passthrough: bool,
    #[serde(default = "default_fullscreen_name")]
    pub default_layout: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_order: Vec<String>,
    #[serde(default)]
    pub virtual_driver: VirtualDriverConfig,
    /// Layouts strictly scoped to this physical connector.
    #[serde(default = "default_fullscreen_layouts")]
    pub layouts: BTreeMap<String, LayoutProfile>,
}

impl DisplayConfig {
    /// Create a 1:1 fullscreen passthrough configuration for a discovered/hotplugged connector.
    pub fn passthrough_for(card_path: &str, connector_name: &str) -> Self {
        let card_base = card_basename(card_path).unwrap_or("card");
        let id = format!("{card_base}:{connector_name}");
        let configfs_group = derive_configfs_group(&id);
        let monitor_name = sanitize_monitor_name(connector_name);
        let output_prefix = sanitize_output_prefix(connector_name);
        Self {
            id: Some(id),
            card: card_path.to_string(),
            connector: connector_name.to_string(),
            width: 0,
            height: 0,
            refresh_hz: 0,
            passthrough: true,
            default_layout: "fullscreen".to_string(),
            layout_order: vec!["fullscreen".to_string()],
            virtual_driver: VirtualDriverConfig {
                configfs_group,
                max_outputs: 1,
                monitor_name,
                output_prefix,
                hdr_enable: true,
                auto_physical_mm: true,
            },
            layouts: default_fullscreen_layouts(),
        }
    }

    /// Return the stable identifier for this configured display entry.
    pub fn effective_id(&self, idx: usize) -> String {
        if let Some(ref id) = self.id {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if self.connector != "auto" && !self.connector.trim().is_empty() {
            if self.card != "auto" {
                if let Some(base) = card_basename(&self.card) {
                    return format!("{base}:{}", self.connector);
                }
            }
            return self.connector.clone();
        }
        format!("display-{idx}")
    }

    /// Return the Hermes-KMS configfs group name for this display.
    pub fn effective_configfs_group(&self, idx: usize) -> String {
        let explicit = self.virtual_driver.configfs_group.trim();
        if !explicit.is_empty() {
            return explicit.to_string();
        }
        derive_configfs_group(&self.effective_id(idx))
    }

    /// Return a `VirtualDriverConfig` with `configfs_group` resolved.
    pub fn resolved_driver_config(&self, idx: usize) -> VirtualDriverConfig {
        let mut drv = self.virtual_driver.clone();
        drv.configfs_group = self.effective_configfs_group(idx);
        drv
    }

    /// Return layout names in `layout_order`, followed by any remaining layouts alphabetically.
    pub fn ordered_layout_names(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.layouts.len());
        let mut seen = HashSet::new();
        for name in &self.layout_order {
            if self.layouts.contains_key(name) && seen.insert(name.as_str()) {
                out.push(name.clone());
            }
        }
        for name in self.layouts.keys() {
            if seen.insert(name.as_str()) {
                out.push(name.clone());
            }
        }
        out
    }

    /// Validate a single layout profile against this display's dimensions and `max_outputs`.
    pub fn validate_layout(
        &self,
        layout_name: &str,
        profile: &LayoutProfile,
        phys_w: u32,
        phys_h: u32,
    ) -> Result<(), ConfigError> {
        let display_label = self
            .id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(self.connector.as_str());
        if profile.monitors.is_empty() {
            return Err(ConfigError::Validation(format!(
                "display '{display_label}' layout '{layout_name}' must define at least one virtual monitor"
            )));
        }

        if profile.monitors.len() > self.virtual_driver.max_outputs as usize {
            return Err(ConfigError::Validation(format!(
                "display '{display_label}' layout '{layout_name}' defines {} monitors, exceeding virtual_driver.max_outputs ({})",
                profile.monitors.len(),
                self.virtual_driver.max_outputs
            )));
        }

        let resolve_rect = |m: &VirtualMonitorRect| -> VirtualMonitorRect {
            let mut r = m.clone();
            if r.width == 0 && phys_w > 0 {
                r.width = phys_w.saturating_sub(r.x);
            }
            if r.height == 0 && phys_h > 0 {
                r.height = phys_h.saturating_sub(r.y);
            }
            r
        };
        let resolved_mons: Vec<VirtualMonitorRect> =
            profile.monitors.iter().map(resolve_rect).collect();

        let mut seen_names = HashSet::new();
        for (i, (mon, eff)) in profile.monitors.iter().zip(resolved_mons.iter()).enumerate() {
            if mon.name.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor #{i} has an empty name"
                )));
            }
            if !seen_names.insert(mon.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' has duplicate monitor name '{}'",
                    mon.name
                )));
            }
            if mon.refresh_hz > MAX_REFRESH_HZ {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' refresh_hz {} exceeds {MAX_REFRESH_HZ}",
                    mon.name, mon.refresh_hz
                )));
            }
            if (mon.width != 0 && mon.width < 64) || (mon.height != 0 && mon.height < 64) {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' dimensions {}x{} must be at least 64x64 (or 0 for full screen)",
                    mon.name, mon.width, mon.height
                )));
            }
            if profile.monitors.len() > 1
                && ((mon.width == 0 && phys_w == 0) || (mon.height == 0 && phys_h == 0))
            {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' cannot use 0 dimensions in a multi-monitor layout without explicit physical dimensions",
                    mon.name
                )));
            }
            if (phys_w > 0 && eff.width < 64) || (phys_h > 0 && eff.height < 64) {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' resolves to {}x{} at ({}, {}), below minimum 64x64",
                    mon.name, eff.width, eff.height, eff.x, eff.y
                )));
            }
            if phys_w > 0 && eff.x.saturating_add(eff.width) > phys_w {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' exceeds physical width ({} > {})",
                    mon.name,
                    eff.x.saturating_add(eff.width),
                    phys_w
                )));
            }
            if phys_h > 0 && eff.y.saturating_add(eff.height) > phys_h {
                return Err(ConfigError::Validation(format!(
                    "display '{display_label}' layout '{layout_name}' monitor '{}' exceeds physical height ({} > {})",
                    mon.name,
                    eff.y.saturating_add(eff.height),
                    phys_h
                )));
            }
            for other in &resolved_mons[i + 1..] {
                if eff.overlaps(other) {
                    return Err(ConfigError::Validation(format!(
                        "display '{display_label}' layout '{layout_name}' monitors '{}' and '{}' overlap",
                        mon.name, other.name
                    )));
                }
            }
        }

        Ok(())
    }

    pub fn layouts_match(&self, other: &Self) -> bool {
        self.card == other.card
            && self.connector == other.connector
            && self.width == other.width
            && self.height == other.height
            && self.refresh_hz == other.refresh_hz
            && self.passthrough == other.passthrough
            && self.default_layout == other.default_layout
            && self.virtual_driver == other.virtual_driver
            && self.ordered_layout_names() == other.ordered_layout_names()
            && self.layouts == other.layouts
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualDriverConfig {
    /// Hermes-KMS configfs group name. Empty = auto-derived from the display ID.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub configfs_group: String,
    #[serde(default = "default_max_outputs")]
    pub max_outputs: u32,
    #[serde(default = "default_monitor_name")]
    pub monitor_name: String,
    #[serde(default = "default_output_prefix")]
    pub output_prefix: String,
    #[serde(default = "default_true")]
    pub hdr_enable: bool,
    /// Populate Hermes-KMS `physical_width_mm` / `physical_height_mm` from the physical
    /// connector's reported EDID size.
    #[serde(default = "default_true")]
    pub auto_physical_mm: bool,
}

impl Default for VirtualDriverConfig {
    fn default() -> Self {
        Self {
            configfs_group: String::new(),
            max_outputs: default_max_outputs(),
            monitor_name: default_monitor_name(),
            output_prefix: default_output_prefix(),
            hdr_enable: true,
            auto_physical_mm: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutProfile {
    #[serde(default)]
    pub description: String,
    pub monitors: Vec<VirtualMonitorRect>,
}

impl LayoutProfile {
    /// Resolve `width == 0` / `height == 0` placeholders to the actual physical screen dimensions.
    pub fn resolved(&self, phys_w: u32, phys_h: u32) -> Self {
        Self {
            description: self.description.clone(),
            monitors: self
                .monitors
                .iter()
                .map(|m| {
                    let mut r = m.clone();
                    if r.width == 0 && phys_w > 0 {
                        r.width = phys_w.saturating_sub(r.x);
                    }
                    if r.height == 0 && phys_h > 0 {
                        r.height = phys_h.saturating_sub(r.y);
                    }
                    r
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualMonitorRect {
    pub name: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Optional per-monitor refresh override; 0 means inherit physical refresh rate.
    #[serde(default)]
    pub refresh_hz: u32,
}

impl VirtualMonitorRect {
    pub fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
}

const MAX_REFRESH_HZ: u32 = 1000;
const MAX_DRIVER_STR_LEN: usize = 64;
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Return `true` when `name` matches `^card[0-9]+$` (safe DRM primary card basename for udev).
pub fn is_valid_card_name(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Return `true` when `card` is `"auto"` or `"/dev/dri/card<digits>"`.
pub fn is_valid_card_spec(card: &str) -> bool {
    if card == "auto" {
        return true;
    }
    card.strip_prefix("/dev/dri/")
        .is_some_and(is_valid_card_name)
}

/// Extract validated basename like `"card1"` from `"/dev/dri/card1"` (or `"card1"`).
pub fn card_basename(card: &str) -> Option<&str> {
    if is_valid_card_name(card) {
        return Some(card);
    }
    card.strip_prefix("/dev/dri/")
        .filter(|base| is_valid_card_name(base))
}

/// Derive a safe Hermes-KMS configfs group name from a display identifier.
pub fn derive_configfs_group(display_id: &str) -> String {
    let mut slug: String = display_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let trimmed = slug.trim_matches('-');
    let mut name = if trimmed.is_empty() {
        "vmon-host".to_string()
    } else {
        format!("vmon-host-{trimmed}")
    };
    name.truncate(MAX_DRIVER_STR_LEN);
    name.trim_end_matches('-').to_string()
}

/// Sanitize a string into a valid Hermes-KMS `monitor_name` (1..=12 printable ASCII chars).
pub fn sanitize_monitor_name(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .filter(|c| (' '..='~').contains(c))
        .take(MAX_MONITOR_NAME_LEN)
        .collect();
    if out.trim().is_empty() {
        out = default_monitor_name();
    }
    out
}

/// Sanitize a string into a valid Hermes-KMS `output_prefix` (1..=20 `[A-Za-z0-9_-]`).
pub fn sanitize_output_prefix(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(MAX_OUTPUT_PREFIX_LEN.saturating_sub(1))
        .collect();
    if filtered.is_empty() {
        default_output_prefix()
    } else if filtered.ends_with('-') || filtered.ends_with('_') {
        filtered
    } else {
        format!("{filtered}-")
    }
}

/// Validate that a ConfigFS group name is a single safe normal path component.
pub fn is_valid_configfs_group(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_DRIVER_STR_LEN
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
}

/// Validate that a sysfs/configfs string attribute is non-empty, bounded, and single-line.
pub fn is_clean_single_line(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= MAX_DRIVER_STR_LEN
        && !s.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
}

/// Validate Hermes-KMS `monitor_name`: 1..=12 printable ASCII characters (`0x20..=0x7E`), non-blank.
pub fn is_valid_monitor_name(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= MAX_MONITOR_NAME_LEN
        && s.is_ascii()
        && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Validate Hermes-KMS `output_prefix`: 1..=20 ASCII letters, digits, hyphens, or underscores.
pub fn is_valid_output_prefix(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_OUTPUT_PREFIX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl VmonConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path_ref = path.as_ref();
        let raw = fs::read_to_string(path_ref).map_err(|source| ConfigError::Io {
            path: path_ref.display().to_string(),
            source,
        })?;
        let cfg: Self = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        self.validate()?;
        let path_ref = path.as_ref();
        let serialized = toml::to_string_pretty(self)
            .map_err(|e| ConfigError::Validation(format!("failed to serialize TOML: {e}")))?;
        let parent = path_ref.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(dir) = parent {
            fs::create_dir_all(dir).map_err(|source| ConfigError::Io {
                path: dir.display().to_string(),
                source,
            })?;
        }
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path_ref
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
        let tmp_path = match parent {
            Some(dir) => dir.join(tmp_name),
            None => Path::new(&tmp_name).to_path_buf(),
        };
        let write_res = (|| -> std::io::Result<()> {
            let mut f = File::create(&tmp_path)?;
            f.write_all(serialized.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp_path, path_ref)?;
            Ok(())
        })();
        if let Err(source) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Io {
                path: path_ref.display().to_string(),
                source,
            });
        }
        Ok(())
    }

    /// Return the per-user XDG config path (`$XDG_CONFIG_HOME/vmon/config.toml` when absolute,
    /// falling back to `~/.config/vmon/config.toml`).
    pub fn user_config_path() -> Option<std::path::PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let p = std::path::PathBuf::from(xdg);
            if p.is_absolute() {
                return Some(p.join("vmon/config.toml"));
            }
        }
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| std::path::PathBuf::from(h).join(".config/vmon/config.toml"))
    }

    /// Resolve the best available config file path (checks `$XDG_CONFIG_HOME/vmon/config.toml`,
    /// `/etc/vmon/config.toml`, `./config/default.toml`, and next to the binary).
    pub fn find_default_path() -> std::path::PathBuf {
        let mut candidates = Vec::new();
        if let Some(user_cfg) = Self::user_config_path() {
            candidates.push(user_cfg);
        }
        candidates.push(std::path::PathBuf::from("/etc/vmon/config.toml"));
        candidates.push(std::path::PathBuf::from("config/default.toml"));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(repo_root) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
            {
                candidates.push(repo_root.join("config/default.toml"));
            }
        }
        for c in &candidates {
            if !c.as_os_str().is_empty() && c.exists() {
                return fs::canonicalize(c).unwrap_or_else(|_| c.clone());
            }
        }
        std::path::PathBuf::from("config/default.toml")
    }

    /// Find the index of a configured display matching `selector` (by `id`,
    /// `cardN:connector` / `card_path:connector`, or unique `connector` name).
    pub fn find_display_index(&self, selector: &str) -> Result<usize, ConfigError> {
        let sel = selector.trim();
        for (i, d) in self.displays.iter().enumerate() {
            if d.effective_id(i) == sel {
                return Ok(i);
            }
            if let Some(ref explicit_id) = d.id {
                if explicit_id == sel {
                    return Ok(i);
                }
            }
            if format!("{}:{}", d.card, d.connector) == sel {
                return Ok(i);
            }
            if let Some(base) = card_basename(&d.card) {
                if format!("{base}:{}", d.connector) == sel {
                    return Ok(i);
                }
            }
        }
        let mut conn_matches = Vec::new();
        for (i, d) in self.displays.iter().enumerate() {
            if d.connector == sel {
                conn_matches.push(i);
            }
        }
        match conn_matches.len() {
            1 => Ok(conn_matches[0]),
            0 => Err(ConfigError::Validation(format!(
                "unknown display '{sel}'"
            ))),
            _ => Err(ConfigError::Validation(format!(
                "ambiguous connector '{sel}'; qualify with card name (e.g. 'card0:{sel}')"
            ))),
        }
    }

    /// When the config currently contains only a single `"auto"` placeholder display,
    /// pin it to the live `(active_card, active_connector)` so opting in a second GPU/connector
    /// adds a new entry instead of overwriting the primary display.
    pub fn materialize_auto_display(&mut self, active_card: &str, active_connector: &str) {
        if self.displays.len() == 1
            && self.displays[0].card == "auto"
            && self.displays[0].connector == "auto"
            && !active_card.trim().is_empty()
            && !active_connector.trim().is_empty()
            && active_card != "auto"
            && active_connector != "auto"
        {
            let disp = &mut self.displays[0];
            disp.card = active_card.to_string();
            disp.connector = active_connector.to_string();
            if disp.id.is_none() || disp.id.as_deref() == Some("primary") {
                let base = card_basename(active_card).unwrap_or("card");
                disp.id = Some(format!("{base}:{active_connector}"));
            }
        }
    }

    /// Find or create a `[[displays]]` entry for `(card_path, connector_name)`.
    pub fn find_or_insert_display_mut(
        &mut self,
        card_path: &str,
        connector_name: &str,
        display_id: Option<&str>,
    ) -> &mut DisplayConfig {
        let card_base = card_basename(card_path);
        let found = self.displays.iter().position(|d| {
            if let Some(id) = display_id {
                if d.id.as_deref() == Some(id) {
                    return true;
                }
            }
            let same_card = d.card == card_path
                || (card_base.is_some() && card_basename(&d.card) == card_base);
            same_card && d.connector == connector_name
        });
        if let Some(idx) = found {
            return &mut self.displays[idx];
        }
        // Also match a single "auto" entry when bootstrapping from default.toml.
        if self.displays.len() == 1
            && self.displays[0].card == "auto"
            && self.displays[0].connector == "auto"
        {
            return &mut self.displays[0];
        }
        let existing_groups: HashSet<String> = self
            .displays
            .iter()
            .enumerate()
            .map(|(i, d)| d.effective_configfs_group(i))
            .collect();
        let mut entry = DisplayConfig::passthrough_for(card_path, connector_name);
        if existing_groups.contains(&entry.virtual_driver.configfs_group) {
            let base = entry.virtual_driver.configfs_group.clone();
            for n in 2u32..1000 {
                let cand = format!("{base}-{n}");
                if !existing_groups.contains(&cand) {
                    entry.virtual_driver.configfs_group = cand;
                    break;
                }
            }
        }
        self.displays.push(entry);
        self.displays.last_mut().expect("just pushed")
    }

    /// Return `true` when both configs match across top-level settings and every configured display
    /// (hardware mode, driver settings, passthrough, `default_layout`, order, and layouts).
    pub fn layouts_match(&self, other: &Self) -> bool {
        if self.socket_path != other.socket_path
            || self.auto_passthrough_siblings != other.auto_passthrough_siblings
            || self.displays.len() != other.displays.len()
        {
            return false;
        }
        for (i, a) in self.displays.iter().enumerate() {
            let aid = a.effective_id(i);
            let Some((j, b)) = other
                .displays
                .iter()
                .enumerate()
                .find(|(j, b)| b.effective_id(*j) == aid)
            else {
                return false;
            };
            if a.effective_configfs_group(i) != b.effective_configfs_group(j) {
                return false;
            }
            if !a.layouts_match(b) {
                return false;
            }
        }
        true
    }

    /// Return `true` when the user config at `user_path` matches the system config at `sys_path`.
    /// Returns `true` if `user_path` does not exist (nothing to sync).
    pub fn user_and_system_layouts_match(user_path: &Path, sys_path: &Path) -> bool {
        if !user_path.exists() {
            return true;
        }
        let Ok(user_cfg) = Self::from_file(user_path) else {
            return false;
        };
        let Ok(sys_cfg) = Self::from_file(sys_path) else {
            return false;
        };
        user_cfg.layouts_match(&sys_cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.socket_path.trim().is_empty()
            || self
                .socket_path
                .chars()
                .any(|c| c == '\0' || c == '\n' || c == '\r')
        {
            return Err(ConfigError::Validation(
                "socket_path must be a non-empty single-line path".to_string(),
            ));
        }

        if self.displays.is_empty() {
            return Err(ConfigError::Validation(
                "config defines no [[displays]] entries (legacy [physical]/[layouts] format is ignored; migrate to [[displays]])".to_string(),
            ));
        }

        let mut seen_ids = HashSet::new();
        let mut seen_pairs = HashSet::new();
        let mut seen_groups = HashSet::new();

        for (idx, disp) in self.displays.iter().enumerate() {
            let eff_id = disp.effective_id(idx);
            if !seen_ids.insert(eff_id.clone()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate display id '{eff_id}'"
                )));
            }

            if !is_valid_card_spec(&disp.card) {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' card '{}' must be \"auto\" or \"/dev/dri/card<N>\"",
                    disp.card
                )));
            }

            if disp.connector.trim().is_empty()
                || disp
                    .connector
                    .chars()
                    .any(|c| c == '\0' || c == '\n' || c == '\r')
            {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' connector must be non-empty (e.g. \"auto\" or \"DP-1\")"
                )));
            }

            if disp.card != "auto" && disp.connector != "auto" {
                let key = (disp.card.clone(), disp.connector.clone());
                if !seen_pairs.insert(key) {
                    return Err(ConfigError::Validation(format!(
                        "duplicate (card, connector) entry: ({}, {})",
                        disp.card, disp.connector
                    )));
                }
            }

            if disp.refresh_hz > MAX_REFRESH_HZ {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' refresh_hz must be in 0..={MAX_REFRESH_HZ} (got {})",
                    disp.refresh_hz
                )));
            }

            if disp.virtual_driver.max_outputs == 0
                || disp.virtual_driver.max_outputs > MAX_VIRTUAL_OUTPUTS
            {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' virtual_driver.max_outputs must be in 1..={MAX_VIRTUAL_OUTPUTS} (got {})",
                    disp.virtual_driver.max_outputs
                )));
            }

            let group = disp.effective_configfs_group(idx);
            if !is_valid_configfs_group(&group) {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' virtual_driver.configfs_group '{group}' must be a single path component without '/' or '..'"
                )));
            }
            if !seen_groups.insert(group.clone()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate virtual_driver.configfs_group '{group}'"
                )));
            }

            if !is_valid_monitor_name(&disp.virtual_driver.monitor_name) {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' virtual_driver.monitor_name '{}' must be 1..={MAX_MONITOR_NAME_LEN} printable ASCII characters",
                    disp.virtual_driver.monitor_name
                )));
            }

            if !is_valid_output_prefix(&disp.virtual_driver.output_prefix) {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' virtual_driver.output_prefix '{}' must be 1..={MAX_OUTPUT_PREFIX_LEN} ASCII letters, digits, '-' or '_'",
                    disp.virtual_driver.output_prefix
                )));
            }

            if disp.layouts.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' must define at least one layout"
                )));
            }

            if !disp.layouts.contains_key(&disp.default_layout) {
                return Err(ConfigError::Validation(format!(
                    "display '{eff_id}' default_layout '{}' does not exist in its layouts",
                    disp.default_layout
                )));
            }

            for (layout_name, profile) in &disp.layouts {
                disp.validate_layout(layout_name, profile, disp.width, disp.height)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_toml_parses_and_validates() {
        let raw = include_str!("../../../config/default.toml");
        let cfg: VmonConfig = toml::from_str(raw).expect("default.toml should parse");
        cfg.validate().expect("default.toml should validate");
        assert_eq!(cfg.displays.len(), 1);
        assert!(cfg.auto_passthrough_siblings);
        let d = &cfg.displays[0];
        assert_eq!(d.default_layout, "fullscreen");
        let fs = d.layouts["fullscreen"].resolved(3440, 1440);
        assert_eq!(fs.monitors.len(), 1);
        assert_eq!((fs.monitors[0].width, fs.monitors[0].height), (3440, 1440));
    }

    #[test]
    fn ignores_legacy_sections_and_rejects_empty_displays() {
        let legacy = r#"
default_layout = "fullscreen"
[physical]
card = "auto"
connector = "auto"
[layouts.fullscreen]
[[layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(legacy).unwrap();
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("[[displays]]"),
            "expected migration hint, got: {err}"
        );
    }

    #[test]
    fn validates_multi_display_same_gpu_and_multi_gpu_per_connector_layouts() {
        let raw = r#"
socket_path = "/run/vmon/presenter.sock"

[[displays]]
id = "ultrawide"
card = "/dev/dri/card1"
connector = "DP-1"
width = 3440
height = 1440
default_layout = "dual"

[displays.virtual_driver]
configfs_group = "vmon-host-uw"
max_outputs = 4
monitor_name = "Ultrawide"
output_prefix = "UW-"

[displays.layouts.dual]
[[displays.layouts.dual.monitors]]
name = "left"
x = 0
y = 0
width = 880
height = 1440
[[displays.layouts.dual.monitors]]
name = "right"
x = 880
y = 0
width = 2560
height = 1440

[[displays]]
card = "/dev/dri/card0"
connector = "DP-1"
default_layout = "fullscreen"

[displays.virtual_driver]
configfs_group = "vmon-host-igpu-dp1"
monitor_name = "External"
output_prefix = "DP1-"

[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        cfg.validate().expect("multi-GPU same connector name should be valid");
        assert_eq!(cfg.find_display_index("ultrawide").unwrap(), 0);
        assert_eq!(cfg.find_display_index("card0:DP-1").unwrap(), 1);
        assert!(cfg.find_display_index("DP-1").is_err(), "DP-1 is ambiguous across card0 and card1");
    }

    #[test]
    fn rejects_duplicate_pairs_groups_and_invalid_hermes_strings() {
        let raw = r#"
[[displays]]
id = "a"
card = "/dev/dri/card1"
connector = "DP-1"
[displays.virtual_driver]
configfs_group = "vmon-a"
monitor_name = "TooLongMonitorName"
output_prefix = "VMON-"
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("monitor_name"));

        let mut bad_prefix = cfg.clone();
        bad_prefix.displays[0].virtual_driver.monitor_name = "Valid".to_string();
        bad_prefix.displays[0].virtual_driver.output_prefix = "BAD/PREFIX!".to_string();
        assert!(bad_prefix.validate().unwrap_err().to_string().contains("output_prefix"));

        let mut dup_pair = bad_prefix.clone();
        dup_pair.displays[0].virtual_driver.output_prefix = "OK-".to_string();
        let mut second = dup_pair.displays[0].clone();
        second.id = Some("b".to_string());
        second.virtual_driver.configfs_group = "vmon-b".to_string();
        dup_pair.displays.push(second);
        assert!(dup_pair.validate().unwrap_err().to_string().contains("duplicate (card, connector)"));

        let mut dup_group = dup_pair.clone();
        dup_group.displays[1].connector = "HDMI-A-1".to_string();
        dup_group.displays[1].virtual_driver.configfs_group = "vmon-a".to_string();
        assert!(dup_group.validate().unwrap_err().to_string().contains("configfs_group"));
    }

    #[test]
    fn rejects_missing_per_connector_default_layout() {
        let raw = r#"
[[displays]]
id = "a"
card = "/dev/dri/card1"
connector = "DP-1"
default_layout = "other"
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("default_layout"));
    }

    #[test]
    fn rejects_overlapping_and_out_of_bounds_monitors() {
        let raw = r#"
[[displays]]
id = "uw"
card = "auto"
connector = "auto"
width = 3440
height = 1440
default_layout = "bad"

[displays.layouts.bad]
[[displays.layouts.bad.monitors]]
name = "a"
x = 0
y = 0
width = 2000
height = 1440
[[displays.layouts.bad.monitors]]
name = "b"
x = 1900
y = 0
width = 1540
height = 1440
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("overlap"));

        let mut oob = cfg.clone();
        oob.displays[0].layouts.get_mut("bad").unwrap().monitors.pop();
        oob.displays[0].layouts.get_mut("bad").unwrap().monitors[0].x = 2000;
        assert!(oob
            .validate()
            .unwrap_err()
            .to_string()
            .contains("exceeds physical width"));
    }

    #[test]
    fn enforces_hermes_max_virtual_outputs_limit() {
        let raw = r#"
[[displays]]
id = "uw"
card = "auto"
connector = "auto"
[displays.virtual_driver]
max_outputs = 9
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("1..=8"));
    }

    #[test]
    fn materialize_auto_display_preserves_primary_when_adding_second_gpu() {
        let raw = include_str!("../../../config/default.toml");
        let mut cfg: VmonConfig = toml::from_str(raw).unwrap();
        cfg.materialize_auto_display("/dev/dri/card1", "HDMI-A-2");
        assert_eq!(cfg.displays.len(), 1);
        assert_eq!(cfg.displays[0].card, "/dev/dri/card1");
        assert_eq!(cfg.displays[0].connector, "HDMI-A-2");
        assert_eq!(cfg.displays[0].id.as_deref(), Some("card1:HDMI-A-2"));

        let second = cfg.find_or_insert_display_mut("/dev/dri/card0", "eDP-1", None);
        second.passthrough = false;
        assert_eq!(cfg.displays.len(), 2);
        assert_eq!(cfg.displays[0].card, "/dev/dri/card1");
        assert_eq!(cfg.displays[1].card, "/dev/dri/card0");
        cfg.validate().expect("two materialized displays should validate");
    }

    #[test]
    fn rejects_udev_injection_in_card_field_and_basename() {
        assert_eq!(card_basename("/dev/dri/card1"), Some("card1"));
        assert_eq!(card_basename("card0"), Some("card0"));
        assert_eq!(card_basename("card1\", MODE=\"0666"), None);
        assert_eq!(card_basename("/dev/dri/card1\", MODE=\"0666"), None);
        assert_eq!(card_basename("/tmp/card1"), None);

        let raw = r#"
[[displays]]
id = "bad"
card = 'card1", MODE="0666", OWNER="1000'
connector = "DP-1"
[displays.layouts.fullscreen]
[[displays.layouts.fullscreen.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("/dev/dri/card<N>"));
    }

    #[test]
    fn layouts_match_detects_driver_and_top_level_setting_changes() {
        let a: VmonConfig = toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        let mut b = a.clone();
        assert!(a.layouts_match(&b));

        b.displays[0].virtual_driver.hdr_enable = false;
        assert!(!a.layouts_match(&b));

        b = a.clone();
        b.auto_passthrough_siblings = false;
        assert!(!a.layouts_match(&b));

        b = a.clone();
        b.displays[0].refresh_hz = 120;
        assert!(!a.layouts_match(&b));
    }
}
