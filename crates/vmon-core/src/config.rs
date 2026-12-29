use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_SOCKET_PATH: &str = "/run/vmon/presenter.sock";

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
    #[serde(default)]
    pub hdr_enable: bool,
}

impl Default for VirtualDriverConfig {
    fn default() -> Self {
        Self {
            configfs_group: default_configfs_group(),
            max_outputs: default_max_outputs(),
            monitor_name: default_monitor_name(),
            output_prefix: default_output_prefix(),
            hdr_enable: false,
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        fs::write(path_ref, serialized).map_err(|source| ConfigError::Io {
            path: path_ref.display().to_string(),
            source,
        })?;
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

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.virtual_driver.max_outputs == 0 || self.virtual_driver.max_outputs > 8 {
            return Err(ConfigError::Validation(format!(
                "virtual_driver.max_outputs must be in 1..=8 (got {})",
                self.virtual_driver.max_outputs
            )));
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

        let mut seen_names = HashSet::new();
        for (i, mon) in profile.monitors.iter().enumerate() {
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
            if (mon.width != 0 && mon.width < 64) || (mon.height != 0 && mon.height < 64) {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' dimensions {}x{} must be at least 64x64 (or 0 for full screen)",
                    mon.name, mon.width, mon.height
                )));
            }
            let eff_w = if mon.width == 0 && phys_w > 0 {
                phys_w.saturating_sub(mon.x)
            } else {
                mon.width
            };
            let eff_h = if mon.height == 0 && phys_h > 0 {
                phys_h.saturating_sub(mon.y)
            } else {
                mon.height
            };
            if phys_w > 0 && mon.x.saturating_add(eff_w) > phys_w {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' exceeds physical width ({} > {})",
                    mon.name,
                    mon.x.saturating_add(eff_w),
                    phys_w
                )));
            }
            if phys_h > 0 && mon.y.saturating_add(eff_h) > phys_h {
                return Err(ConfigError::Validation(format!(
                    "layout '{layout_name}' monitor '{}' exceeds physical height ({} > {})",
                    mon.name,
                    mon.y.saturating_add(eff_h),
                    phys_h
                )));
            }
            for other in &profile.monitors[i + 1..] {
                if mon.overlaps(other) {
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
}
