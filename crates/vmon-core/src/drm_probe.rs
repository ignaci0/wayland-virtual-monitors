//! Read-only physical GPU and DRM connector discovery via sysfs (no root required).
//! Skips `hermes-kms` virtual cards and `Writeback-*` pseudo-connectors.

use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorProbeInfo {
    /// Connector name without the `cardN-` prefix (e.g. `"HDMI-A-2"`, `"DP-1"`, `"eDP-1"`).
    pub name: String,
    pub connected: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalGpuInfo {
    /// Basename such as `"card1"`.
    pub card_name: String,
    /// Full device path such as `"/dev/dri/card1"`.
    pub card_path: String,
    /// Kernel DRM driver name (e.g. `"amdgpu"`, `"i915"`, `"xe"`, `"nvidia-drm"`).
    pub driver: String,
    /// PCI slot name if available (e.g. `"0000:03:00.0"`).
    pub pci_slot: Option<String>,
    /// Human-readable GPU name (from `lspci` when available, otherwise `driver (slot)`).
    pub label: String,
    pub connectors: Vec<ConnectorProbeInfo>,
}

/// Enumerate all non-Hermes physical DRM cards and their connectors sorted by card index.
pub fn enumerate_physical_gpus() -> Vec<PhysicalGpuInfo> {
    enumerate_physical_gpus_in(Path::new("/sys/class/drm"), true)
}

pub(crate) fn enumerate_physical_gpus_in(drm_root: &Path, resolve_lspci: bool) -> Vec<PhysicalGpuInfo> {
    let Ok(entries) = fs::read_dir(drm_root) else {
        return Vec::new();
    };

    let mut card_indices: Vec<(u32, String)> = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if let Some(rest) = fname.strip_prefix("card") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(idx) = rest.parse::<u32>() {
                    card_indices.push((idx, fname));
                }
            }
        }
    }
    card_indices.sort_by_key(|(idx, _)| *idx);

    let mut gpus = Vec::new();
    for (_, card_name) in card_indices {
        let card_dir = drm_root.join(&card_name);
        let uevent = fs::read_to_string(card_dir.join("device/uevent")).unwrap_or_default();

        let mut driver = String::new();
        let mut pci_slot: Option<String> = None;
        for line in uevent.lines() {
            if let Some(val) = line.strip_prefix("DRIVER=") {
                driver = val.trim().to_string();
            } else if let Some(val) = line.strip_prefix("PCI_SLOT_NAME=") {
                let s = val.trim();
                if !s.is_empty() {
                    pci_slot = Some(s.to_string());
                }
            }
        }

        if driver.is_empty() {
            if let Ok(target) = fs::read_link(card_dir.join("device/driver")) {
                if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
                    driver = name.to_string();
                }
            }
        }

        if driver.contains("hermes") {
            continue;
        }

        let label = build_gpu_label(&driver, pci_slot.as_deref(), resolve_lspci);
        let prefix = format!("{card_name}-");
        let mut connectors = Vec::new();
        if let Ok(sub_entries) = fs::read_dir(&card_dir) {
            for sub in sub_entries.flatten() {
                let sub_name = sub.file_name().to_string_lossy().to_string();
                let Some(conn_name) = sub_name.strip_prefix(&prefix) else {
                    continue;
                };
                if conn_name.starts_with("Writeback-") {
                    continue;
                }
                let status = fs::read_to_string(sub.path().join("status")).unwrap_or_default();
                let enabled = fs::read_to_string(sub.path().join("enabled")).unwrap_or_default();
                connectors.push(ConnectorProbeInfo {
                    name: conn_name.to_string(),
                    connected: status.trim() == "connected",
                    enabled: enabled.trim() == "enabled",
                });
            }
        }
        connectors.sort_by(|a, b| a.name.cmp(&b.name));

        gpus.push(PhysicalGpuInfo {
            card_path: format!("/dev/dri/{card_name}"),
            card_name,
            driver,
            pci_slot,
            label,
            connectors,
        });
    }

    gpus
}

fn build_gpu_label(driver: &str, pci_slot: Option<&str>, resolve_lspci: bool) -> String {
    if resolve_lspci {
        if let Some(slot) = pci_slot {
            if let Some(pretty) = query_lspci_name(slot) {
                return pretty;
            }
        }
    }
    match (driver.is_empty(), pci_slot) {
        (false, Some(slot)) => format!("{driver} ({slot})"),
        (false, None) => driver.to_string(),
        (true, Some(slot)) => format!("GPU ({slot})"),
        (true, None) => "GPU".to_string(),
    }
}

fn query_lspci_name(slot: &str) -> Option<String> {
    let out = Command::new("/usr/bin/lspci")
        .args(["-s", slot])
        .output()
        .or_else(|_| Command::new("lspci").args(["-s", slot]).output())
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let first = line.lines().next()?.trim();
    // Format: "03:00.0 VGA compatible controller: Advanced Micro Devices, Inc. [AMD/ATI] Navi 48 [Radeon RX 9070/9070 XT/9070 GRE] (rev c3)"
    let after_colon = first.split_once(": ").map(|(_, r)| r).unwrap_or(first);
    // Prefer the last bracketed marketing name (e.g. "Radeon RX 9070/9070 XT/9070 GRE").
    if let (Some(open), Some(close)) = (after_colon.rfind('['), after_colon.rfind(']')) {
        if close > open + 1 {
            let inner = after_colon[open + 1..close].trim();
            if !inner.is_empty() && inner != "AMD/ATI" {
                return Some(inner.to_string());
            }
        }
    }
    Some(after_colon.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn enumerates_physical_gpus_and_skips_hermes_and_writeback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vmon-drm-probe-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("card0/device")).unwrap();
        fs::write(root.join("card0/device/uevent"), "DRIVER=hermes-kms\n").unwrap();

        fs::create_dir_all(root.join("card1/device")).unwrap();
        fs::write(
            root.join("card1/device/uevent"),
            "DRIVER=amdgpu\nPCI_SLOT_NAME=0000:03:00.0\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("card1/card1-HDMI-A-2")).unwrap();
        fs::write(root.join("card1/card1-HDMI-A-2/status"), "connected\n").unwrap();
        fs::write(root.join("card1/card1-HDMI-A-2/enabled"), "enabled\n").unwrap();
        fs::create_dir_all(root.join("card1/card1-DP-1")).unwrap();
        fs::write(root.join("card1/card1-DP-1/status"), "disconnected\n").unwrap();
        fs::create_dir_all(root.join("card1/card1-Writeback-1")).unwrap();
        fs::write(root.join("card1/card1-Writeback-1/status"), "unknown\n").unwrap();

        fs::create_dir_all(root.join("card2/device")).unwrap();
        fs::write(
            root.join("card2/device/uevent"),
            "DRIVER=amdgpu\nPCI_SLOT_NAME=0000:07:00.0\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("card2/card2-HDMI-A-3")).unwrap();
        fs::write(root.join("card2/card2-HDMI-A-3/status"), "disconnected\n").unwrap();

        let gpus = enumerate_physical_gpus_in(&root, false);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].card_name, "card1");
        assert_eq!(gpus[0].driver, "amdgpu");
        assert_eq!(gpus[0].connectors.len(), 2);
        assert_eq!(gpus[0].connectors[0].name, "DP-1");
        assert!(!gpus[0].connectors[0].connected);
        assert_eq!(gpus[0].connectors[1].name, "HDMI-A-2");
        assert!(gpus[0].connectors[1].connected);

        assert_eq!(gpus[1].card_name, "card2");
        assert_eq!(gpus[1].connectors.len(), 1);
        assert_eq!(gpus[1].connectors[0].name, "HDMI-A-3");

        let _ = fs::remove_dir_all(&root);
    }
}
