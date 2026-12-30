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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmonConfig {
    pub default_layout: String,
    #[serde(default = "default_socket_path")]
    pub socket_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layout_order: Vec<String>,
    pub physical: PhysicalConfig,
    #[serde(default)]
    pub virtual_driver: VirtualDriverConfig,
    pub layouts: BTreeMap<String, LayoutProfile>,
}

fn default_socket_path() -> String {
    DEFAULT_SOCKET_PATH.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhysicalConfig {
    /// Path like "/dev/dri/card1" or "auto".
    #[serde(default = "default_auto")]
    pub card: String,
    /// Connector name like "HDMI-A-2" / "DP-1", or "auto".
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
}

fn default_auto() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualDriverConfig {
    #[serde(default = "default_configfs_group")]
    pub configfs_group: String,
    #[serde(default = "default_max_outputs")]
    pub max_outputs: u32,
    #[serde(default = "default_monitor_name")]
    pub monitor_name: String,
    #[serde(default = "default_output_prefix")]
    pub output_prefix: String,
    #[serde(default = "default_true")]
    pub hdr_enable: bool,
}

impl Default for VirtualDriverConfig {
    fn default() -> Self {
        Self {
            configfs_group: default_configfs_group(),
            max_outputs: default_max_outputs(),
            monitor_name: default_monitor_name(),
            output_prefix: default_output_prefix(),
            hdr_enable: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_configfs_group() -> String {
    "vmon-host".to_string()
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

    /// Return the per-user XDG config path (`$XDG_CONFIG_HOME/vmon/config.toml`,
    /// falling back to `~/.config/vmon/config.toml`).
    pub fn user_config_path() -> Option<std::path::PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(std::path::PathBuf::from(xdg).join("vmon/config.toml"));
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
            // e.g. <repo>/target/release/vmon-gui -> <repo>/config/default.toml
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

    /// Return `true` when `default_layout`, `layout_order`, and all layout definitions match `other`.
    pub fn layouts_match(&self, other: &Self) -> bool {
        self.default_layout == other.default_layout
            && self.ordered_layout_names() == other.ordered_layout_names()
            && self.layouts == other.layouts
    }

    /// Return `true` when the user config at `user_path` matches the system config at `sys_path`
    /// in `default_layout`, layout order, and layout definitions.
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
            || self.socket_path.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
        {
            return Err(ConfigError::Validation(
                "socket_path must be a non-empty single-line path".to_string(),
            ));
        }

        if self.physical.card.trim().is_empty()
            || self
                .physical
                .card
                .chars()
                .any(|c| c == '\0' || c == '\n' || c == '\r')
        {
            return Err(ConfigError::Validation(
                "physical.card must be non-empty (e.g. \"auto\" or \"/dev/dri/card0\")".to_string(),
            ));
        }

        if self.physical.connector.trim().is_empty()
            || self
                .physical
                .connector
                .chars()
                .any(|c| c == '\0' || c == '\n' || c == '\r')
        {
            return Err(ConfigError::Validation(
                "physical.connector must be non-empty (e.g. \"auto\" or \"DP-1\")".to_string(),
            ));
        }

        if self.physical.refresh_hz > MAX_REFRESH_HZ {
            return Err(ConfigError::Validation(format!(
                "physical.refresh_hz must be in 0..={MAX_REFRESH_HZ} (got {})",
                self.physical.refresh_hz
            )));
        }

        if self.virtual_driver.max_outputs == 0
            || self.virtual_driver.max_outputs > MAX_VIRTUAL_OUTPUTS
        {
            return Err(ConfigError::Validation(format!(
                "virtual_driver.max_outputs must be in 1..={MAX_VIRTUAL_OUTPUTS} (got {})",
                self.virtual_driver.max_outputs
            )));
        }

        if !is_valid_configfs_group(&self.virtual_driver.configfs_group) {
            return Err(ConfigError::Validation(format!(
                "virtual_driver.configfs_group '{}' must be a single path component without '/' or '..'",
                self.virtual_driver.configfs_group
            )));
        }

        if !is_clean_single_line(&self.virtual_driver.monitor_name) {
            return Err(ConfigError::Validation(
                "virtual_driver.monitor_name must be non-empty, <= 64 bytes, and single-line"
                    .to_string(),
            ));
        }

        if !is_clean_single_line(&self.virtual_driver.output_prefix) {
            return Err(ConfigError::Validation(
                "virtual_driver.output_prefix must be non-empty, <= 64 bytes, and single-line"
                    .to_string(),
            ));
        }

        if self.layouts.is_empty() {
            return Err(ConfigError::Validation(
                "at least one layout must be defined".to_string(),
            ));
        }

        if !self.layouts.contains_key(&self.default_layout) {
            return Err(ConfigError::Validation(format!(
                "default_layout '{}' does not exist in [layouts]",
                self.default_layout
            )));
        }

        for (layout_name, profile) in &self.layouts {
            self.validate_layout(
                layout_name,
                profile,
                self.physical.width,
                self.physical.height,
            )?;
        }

        Ok(())
    }

    pub fn validate_layout(
        &self,
        layout_name: &str,
        profile: &LayoutProfile,
        phys_w: u32,
        phys_h: u32,
    ) -> Result<(), ConfigError> {
        if profile.monitors.is_empty() {
            return Err(ConfigError::Validation(format!(
                "layout '{layout_name}' must define at least one virtual monitor"
            )));
        }

        if profile.monitors.len() > self.virtual_driver.max_outputs as usize {
            return Err(ConfigError::Validation(format!(
                "layout '{layout_name}' defines {} monitors, exceeding virtual_driver.max_outputs ({})",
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
                    "layout '{layout_name}' monitor #{i} has an empty name"
                )));
            }
            if !seen_names.insert(mon.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' has duplicate monitor name '{}'",
                    mon.name
                )));
            }
            if mon.refresh_hz > MAX_REFRESH_HZ {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' refresh_hz {} exceeds {MAX_REFRESH_HZ}",
                    mon.name, mon.refresh_hz
                )));
            }
            if (mon.width != 0 && mon.width < 64) || (mon.height != 0 && mon.height < 64) {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' dimensions {}x{} must be at least 64x64 (or 0 for full screen)",
                    mon.name, mon.width, mon.height
                )));
            }
            if profile.monitors.len() > 1
                && ((mon.width == 0 && phys_w == 0) || (mon.height == 0 && phys_h == 0))
            {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' cannot use 0 dimensions in a multi-monitor layout without explicit physical dimensions",
                    mon.name
                )));
            }
            if (phys_w > 0 && eff.width < 64) || (phys_h > 0 && eff.height < 64) {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' resolves to {}x{} at ({}, {}), below minimum 64x64",
                    mon.name, eff.width, eff.height, eff.x, eff.y
                )));
            }
            if phys_w > 0 && eff.x.saturating_add(eff.width) > phys_w {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' exceeds physical width ({} > {})",
                    mon.name,
                    eff.x.saturating_add(eff.width),
                    phys_w
                )));
            }
            if phys_h > 0 && eff.y.saturating_add(eff.height) > phys_h {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' exceeds physical height ({} > {})",
                    mon.name,
                    eff.y.saturating_add(eff.height),
                    phys_h
                )));
            }
            for other in &resolved_mons[i + 1..] {
                if eff.overlaps(other) {
                    return Err(ConfigError::Validation(format!(
                        "layout '{layout_name}' monitors '{}' and '{}' overlap",
                        mon.name, other.name
                    )));
                }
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
        assert_eq!(cfg.default_layout, "fullscreen");
        assert!(cfg.layouts.contains_key("fullscreen"));

        let fs = cfg.layouts["fullscreen"].resolved(3440, 1440);
        assert_eq!(fs.monitors.len(), 1);
        assert_eq!(fs.monitors[0].width, 3440);
        assert_eq!(fs.monitors[0].height, 1440);
        assert_eq!(fs.monitors[0].x, 0);
        assert_eq!(fs.monitors[0].y, 0);
    }

    #[test]
    fn rejects_overlapping_monitors() {
        let raw = r#"
default_layout = "bad"
[physical]
width = 3440
height = 1440

[layouts.bad]
[[layouts.bad.monitors]]
name = "a"
x = 0
y = 0
width = 2000
height = 1440

[[layouts.bad.monitors]]
name = "b"
x = 1900
y = 0
width = 1540
height = 1440
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("overlap"), "got: {err}");
    }

    #[test]
    fn rejects_out_of_bounds_monitor() {
        let raw = r#"
default_layout = "bad"
[physical]
width = 3440
height = 1440

[layouts.bad]
[[layouts.bad.monitors]]
name = "a"
x = 1000
y = 0
width = 2560
height = 1440
"#;
        let cfg: VmonConfig = toml::from_str(raw).unwrap();
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("exceeds physical width"), "got: {err}");
    }

    #[test]
    fn validates_effective_overlaps_bounds_and_driver_fields() {
        // 0x0 monitor overlaps another monitor at (0, 0) once resolved.
        let raw_overlap = r#"
default_layout = "bad"
[physical]
width = 3440
height = 1440
[layouts.bad]
[[layouts.bad.monitors]]
name = "a"
x = 0
y = 0
width = 0
height = 0
[[layouts.bad.monitors]]
name = "b"
x = 100
y = 100
width = 800
height = 600
"#;
        let cfg: VmonConfig = toml::from_str(raw_overlap).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("overlap"));

        // x >= phys_w with width=0 resolves to 0 and must be rejected.
        let raw_edge = r#"
default_layout = "bad"
[physical]
width = 1920
height = 1080
[layouts.bad]
[[layouts.bad.monitors]]
name = "a"
x = 1920
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw_edge).unwrap();
        assert!(cfg.validate().unwrap_err().to_string().contains("below minimum 64x64"));

        // hdr_enable defaults to true when omitted.
        let raw_min = r#"
default_layout = "fs"
[physical]
[layouts.fs]
[[layouts.fs.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(raw_min).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.virtual_driver.hdr_enable);

        // configfs_group traversal is rejected.
        let mut bad = cfg.clone();
        bad.virtual_driver.configfs_group = "../escape".to_string();
        assert!(bad.validate().unwrap_err().to_string().contains("configfs_group"));
    }

    #[test]
    fn enforces_hermes_max_virtual_outputs_limit() {
        let base_toml = r#"
default_layout = "fs"
[physical]
width = 3440
height = 1440
[virtual_driver]
max_outputs = 9
[layouts.fs]
[[layouts.fs.monitors]]
name = "main"
x = 0
y = 0
width = 0
height = 0
"#;
        let cfg: VmonConfig = toml::from_str(base_toml).unwrap();
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("1..=8"));

        let mut zero_cfg = cfg.clone();
        zero_cfg.virtual_driver.max_outputs = 0;
        assert!(zero_cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("1..=8"));
    }
}
