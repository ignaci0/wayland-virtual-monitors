use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use vmon_core::client::{DaemonStatus, VmonClient};
use vmon_core::config::{
    card_basename, LayoutProfile, VirtualMonitorRect, VmonConfig, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::drm_probe::{enumerate_physical_gpus, PhysicalGpuInfo};
use vmon_core::layout::{clamp_to_physical, resolve_overlaps};
use vmon_core::systemd::{self, GdmMonitorsStatus, InstallationStatus, ServiceState};

#[derive(Debug, Clone)]
pub struct DisplayItem {
    pub id: String,
    pub card: String,
    pub connector: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub passthrough: bool,
    pub cpu_fallback_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplaySettings {
    pub default_layout: String,
    pub layout_names: Vec<String>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub max_outputs: u32,
    pub hdr_enable: bool,
    pub auto_physical_mm: bool,
    pub monitor_name: String,
    pub output_prefix: String,
    pub auto_passthrough_siblings: bool,
}

pub fn find_config_display_index(cfg: &VmonConfig, item: &DisplayItem) -> Option<usize> {
    cfg.find_display_index(&item.id)
        .ok()
        .or_else(|| {
            let cbase = card_basename(&item.card);
            cfg.displays.iter().position(|d| {
                let same_card = d.card == item.card
                    || (cbase.is_some() && card_basename(&d.card) == cbase);
                same_card && d.connector == item.connector
            })
        })
        .or_else(|| {
            (cfg.displays.len() == 1
                && cfg.displays[0].card == "auto"
                && cfg.displays[0].connector == "auto")
                .then_some(0)
        })
}

pub struct SidebarGroup {
    pub display: DisplayItem,
    pub layouts: Vec<(String, usize, bool, Option<&'static str>)>,
}

/// Snapshot of potentially slow system/D-Bus/subprocess probes collected on a background thread
/// so the GTK4 main loop never freezes.
#[derive(Debug, Clone)]
pub struct SystemProbeSnapshot {
    pub inst: InstallationStatus,
    pub active_svc: Option<ServiceState>,
    pub gdm: GdmMonitorsStatus,
    pub physical_gpus: Vec<PhysicalGpuInfo>,
}

impl SystemProbeSnapshot {
    pub fn collect() -> Self {
        Self {
            inst: InstallationStatus::probe(),
            active_svc: systemd::query_presenter_service().ok(),
            gdm: systemd::gdm_monitors_status(),
            physical_gpus: enumerate_physical_gpus(),
        }
    }
}

pub type DaemonDisplayLayouts = (String, BTreeMap<String, LayoutProfile>, Vec<String>);

#[derive(Debug, Clone)]
pub struct AppState {
    pub client: VmonClient,
    pub config_path: PathBuf,
    pub selected_display_id: Option<String>,
    pub available_displays: Vec<DisplayItem>,
    pub physical_gpus: Vec<PhysicalGpuInfo>,
    pub system_probe: Option<SystemProbeSnapshot>,
    pub cached_config: Option<VmonConfig>,
    /// Per-display `(active_layout, daemon_layouts_map, ordered_names)` fetched from the daemon.
    pub all_daemon_layouts: BTreeMap<String, DaemonDisplayLayouts>,
    pub phys_width: u32,
    pub phys_height: u32,
    pub phys_refresh_hz: u32,
    pub max_outputs: usize,
    pub active_layout: String,
    pub editing_layout: String,
    pub daemon_status: Option<DaemonStatus>,
    pub preset_profiles: BTreeMap<String, LayoutProfile>,
    pub saved_profiles: BTreeMap<String, LayoutProfile>,
    pub daemon_layouts: BTreeMap<String, LayoutProfile>,
    pub system_config_synced: bool,
    pub layout_order: Vec<String>,
    pub draft_monitors: Vec<VirtualMonitorRect>,
    pub selected_idx: Option<usize>,
    pub dirty: bool,
    pub last_error: Option<String>,
}

impl AppState {
    pub fn new() -> Self {
        let config_path = VmonConfig::find_default_path();
        let mut s = Self::empty_with_config(config_path);
        s.refresh_from_daemon();
        s
    }

    pub fn empty_with_config(config_path: PathBuf) -> Self {
        Self {
            client: VmonClient::default(),
            config_path,
            selected_display_id: None,
            available_displays: Vec::new(),
            physical_gpus: Vec::new(),
            system_probe: None,
            cached_config: None,
            all_daemon_layouts: BTreeMap::new(),
            phys_width: 3440,
            phys_height: 1440,
            phys_refresh_hz: 100,
            max_outputs: 4,
            active_layout: "fullscreen".to_string(),
            editing_layout: "fullscreen".to_string(),
            daemon_status: None,
            preset_profiles: BTreeMap::new(),
            saved_profiles: BTreeMap::new(),
            daemon_layouts: BTreeMap::new(),
            system_config_synced: true,
            layout_order: Vec::new(),
            draft_monitors: Vec::new(),
            selected_idx: None,
            dirty: false,
            last_error: None,
        }
    }

    pub fn apply_system_probe(&mut self, probe: SystemProbeSnapshot) {
        self.physical_gpus = probe.physical_gpus.clone();
        self.system_probe = Some(probe);
    }

    pub fn selected_display_item(&self) -> Option<&DisplayItem> {
        let sel = self.selected_display_id.as_deref()?;
        self.available_displays.iter().find(|d| d.id == sel)
    }

    /// Recompute `dirty` by comparing `draft_monitors` against the saved profile for `editing_layout`.
    pub fn recompute_dirty(&mut self) {
        self.dirty = self
            .saved_profiles
            .get(&self.editing_layout)
            .map(|saved| saved.monitors != self.draft_monitors)
            .unwrap_or(true);
    }

    /// Add a new virtual monitor to the draft without creating an overlapping layout.
    pub fn add_monitor(&mut self) -> Result<(), String> {
        let max_outputs = self.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS as usize);
        if self.draft_monitors.len() >= max_outputs {
            return Err(format!(
                "Cannot add monitor: limit of {max_outputs} reached (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card)."
            ));
        }
        let n = self.draft_monitors.len();
        let mut suffix = n;
        let mon_name = loop {
            let candidate = format!("mon-{suffix}");
            if !self.draft_monitors.iter().any(|m| m.name == candidate) {
                break candidate;
            }
            suffix += 1;
        };
        let half_w = (self.phys_width / 2).max(64);
        let init_x = if self.draft_monitors.iter().any(|m| m.x == 0) {
            self.phys_width.saturating_sub(half_w)
        } else {
            0
        };
        let mut mon = VirtualMonitorRect {
            name: mon_name,
            x: init_x,
            y: 0,
            width: half_w,
            height: self.phys_height.max(64),
            refresh_hz: 0,
        };
        clamp_to_physical(&mut mon, self.phys_width, self.phys_height);
        self.draft_monitors.push(mon);
        resolve_overlaps(&mut self.draft_monitors, n, self.phys_width, self.phys_height);
        let editing = self.editing_layout.clone();
        let mons = self.draft_monitors.clone();
        if let Some(prof) = self.preset_profiles.get_mut(&editing) {
            prof.monitors = mons;
        }
        self.selected_idx = Some(n);
        self.recompute_dirty();
        Ok(())
    }

    pub fn build_sidebar_groups(&self) -> Vec<SidebarGroup> {
        let daemon_online = self.daemon_status.is_some();
        let mut groups = Vec::with_capacity(self.available_displays.len());

        for item in &self.available_displays {
            let is_selected = self.selected_display_id.as_deref() == Some(item.id.as_str());
            let mut order: Vec<String> = Vec::new();
            let mut saved_map: BTreeMap<String, LayoutProfile> = BTreeMap::new();
            let mut daemon_map: BTreeMap<String, LayoutProfile> = BTreeMap::new();
            let mut merged_map: BTreeMap<String, LayoutProfile> = BTreeMap::new();
            let mut active_name = String::new();

            if is_selected {
                order = self.layout_order.clone();
                saved_map = self.saved_profiles.clone();
                daemon_map = self.daemon_layouts.clone();
                merged_map = self.preset_profiles.clone();
                active_name = self.active_layout.clone();
            } else {
                let (pw, ph) = (item.width.max(1), item.height.max(1));
                if let Some(ref cfg) = self.cached_config {
                    if let Some(idx) = find_config_display_index(cfg, item) {
                        let disp = &cfg.displays[idx];
                        active_name = disp.default_layout.clone();
                        order = disp.ordered_layout_names();
                        for (k, v) in &disp.layouts {
                            let res = v.resolved(pw, ph);
                            saved_map.insert(k.clone(), res.clone());
                            merged_map.insert(k.clone(), res);
                        }
                    }
                }
                if let Some((d_active, d_map, d_order)) = self.all_daemon_layouts.get(&item.id) {
                    active_name = d_active.clone();
                    for name in d_order {
                        if !order.contains(name) {
                            order.push(name.clone());
                        }
                    }
                    for (k, v) in d_map {
                        daemon_map.insert(k.clone(), v.clone());
                        merged_map.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }

            for name in merged_map.keys() {
                if !order.contains(name) {
                    order.push(name.clone());
                }
            }

            let layouts = order
                .iter()
                .filter_map(|name| {
                    let prof = merged_map.get(name)?;
                    let sync_tag = if !daemon_online || systemd::is_root() {
                        None
                    } else {
                        let in_user = saved_map.get(name);
                        let in_daemon = daemon_map.get(name);
                        match (in_user, in_daemon) {
                            (Some(_), None) => Some("User"),
                            (Some(u), Some(d)) if u.monitors != d.monitors => Some("Unsynced"),
                            (None, Some(_)) => Some("System"),
                            _ => None,
                        }
                    };
                    Some((
                        name.clone(),
                        prof.monitors.len(),
                        *name == active_name,
                        sync_tag,
                    ))
                })
                .collect();

            groups.push(SidebarGroup {
                display: item.clone(),
                layouts,
            });
        }
        groups
    }

    /// Pin a single `("auto", "auto")` placeholder in `cfg` to the active physical display so
    /// subsequent per-display writes append/update cleanly instead of duplicating or clobbering.
    pub fn materialize_auto_in_config(&self, cfg: &mut VmonConfig) {
        if let Some(primary) = self
            .selected_display_item()
            .or_else(|| self.available_displays.first())
            .filter(|d| d.card != "auto" && d.connector != "auto")
        {
            cfg.materialize_auto_display(&primary.card, &primary.connector);
        }
    }

    pub fn current_display_settings(&self) -> Option<DisplaySettings> {
        let cfg = self.cached_config.as_ref()?;
        let disp_idx = self
            .selected_display_item()
            .and_then(|item| find_config_display_index(cfg, item))
            .or_else(|| (!cfg.displays.is_empty()).then_some(0))?;
        let disp = &cfg.displays[disp_idx];
        let mut layout_names = disp.ordered_layout_names();
        if !disp.default_layout.is_empty() && !layout_names.contains(&disp.default_layout) {
            layout_names.insert(0, disp.default_layout.clone());
        }
        Some(DisplaySettings {
            default_layout: disp.default_layout.clone(),
            layout_names,
            width: disp.width,
            height: disp.height,
            refresh_hz: disp.refresh_hz,
            max_outputs: disp.virtual_driver.max_outputs,
            hdr_enable: disp.virtual_driver.hdr_enable,
            auto_physical_mm: disp.virtual_driver.auto_physical_mm,
            monitor_name: disp.virtual_driver.monitor_name.clone(),
            output_prefix: disp.virtual_driver.output_prefix.clone(),
            auto_passthrough_siblings: cfg.auto_passthrough_siblings,
        })
    }

    pub fn save_display_settings_in(
        &mut self,
        write_path: PathBuf,
        settings: DisplaySettings,
    ) -> Result<String, String> {
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;

        self.materialize_auto_in_config(&mut cfg);
        cfg.auto_passthrough_siblings = settings.auto_passthrough_siblings;

        let target_item = self.selected_display_item().cloned();
        let disp = if let Some(ref item) = target_item {
            cfg.find_or_insert_display_mut(&item.card, &item.connector, Some(&item.id))
        } else {
            cfg.displays
                .first_mut()
                .ok_or_else(|| "configuration has no displays".to_string())?
        };

        if !settings.default_layout.trim().is_empty() {
            disp.default_layout = settings.default_layout.trim().to_string();
        }
        disp.width = settings.width;
        disp.height = settings.height;
        disp.refresh_hz = settings.refresh_hz;
        disp.virtual_driver.max_outputs = settings.max_outputs;
        disp.virtual_driver.hdr_enable = settings.hdr_enable;
        disp.virtual_driver.auto_physical_mm = settings.auto_physical_mm;
        disp.virtual_driver.monitor_name = settings.monitor_name.trim().to_string();
        disp.virtual_driver.output_prefix = settings.output_prefix.trim().to_string();

        cfg.save_to_file(&write_path)
            .map_err(|e| format!("failed to save settings: {e}"))?;

        let is_sys_write = write_path == Path::new(systemd::SYSTEM_CONFIG_PATH);
        self.config_path = write_path.clone();
        self.max_outputs = settings.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS) as usize;
        self.cached_config = Some(cfg);
        self.system_config_synced = if systemd::is_root() || is_sys_write {
            true
        } else {
            VmonConfig::user_and_system_layouts_match(
                &write_path,
                Path::new(systemd::SYSTEM_CONFIG_PATH),
            )
        };

        if is_sys_write && self.daemon_status.is_some() {
            if let Err(err) = self.client.reload_config() {
                return Err(format!("saved settings, but reload failed: {err}"));
            }
        }

        if !self.system_config_synced {
            Ok(
                "Saved display & driver settings — click Sync to System to apply (driver options take effect on reload/restart)."
                    .to_string(),
            )
        } else {
            Ok(format!(
                "Saved display & driver settings to {}.",
                write_path.display()
            ))
        }
    }

    pub fn save_display_settings(&mut self, settings: DisplaySettings) -> Result<String, String> {
        let write_path = if !systemd::is_root() {
            VmonConfig::user_config_path().unwrap_or_else(|| self.config_path.clone())
        } else {
            self.config_path.clone()
        };
        self.save_display_settings_in(write_path, settings)
    }

    pub fn set_connector_mode_in(
        &mut self,
        write_path: PathBuf,
        card_path: &str,
        connector: &str,
        passthrough: bool,
    ) -> Result<String, String> {
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;

        // If the config currently has only a single ("auto", "auto") placeholder and we have a
        // live primary display, pin that display first so opting in a second GPU/connector
        // appends it instead of overwriting the existing primary display.
        self.materialize_auto_in_config(&mut cfg);

        let disp = cfg.find_or_insert_display_mut(card_path, connector, None);
        // Pin explicit card/connector if this replaced an "auto" placeholder.
        disp.card = card_path.to_string();
        disp.connector = connector.to_string();
        if disp.id.is_none() || disp.id.as_deref() == Some("primary") {
            let base = card_basename(card_path).unwrap_or("card");
            disp.id = Some(format!("{base}:{connector}"));
        }
        disp.passthrough = passthrough;
        if passthrough {
            // Preserve existing saved multi-monitor layouts and max_outputs so toggling
            // back to Split is completely non-destructive and config validation always passes.
            if disp.layouts.is_empty() {
                disp.layouts.insert(
                    "fullscreen".to_string(),
                    LayoutProfile {
                        description: "1:1 passthrough".to_string(),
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
                disp.default_layout = "fullscreen".to_string();
                disp.virtual_driver.max_outputs = 1;
            }
        } else if disp.virtual_driver.max_outputs < 2 {
            disp.virtual_driver.max_outputs = 4;
        }
        let target_id = disp.id.clone();

        cfg.save_to_file(&write_path)
            .map_err(|e| format!("failed to save config: {e}"))?;
        self.config_path = write_path;
        if !passthrough {
            self.selected_display_id = target_id;
            self.dirty = false;
            self.draft_monitors.clear();
            self.selected_idx = None;
        }
        self.refresh_from_daemon();
        let mode_label = if passthrough {
            "1:1 passthrough"
        } else {
            "active (split)"
        };
        Ok(format!(
            "Set {connector} ({card_path}) to {mode_label} — click Sync to System to apply."
        ))
    }

    pub fn set_connector_mode(
        &mut self,
        card_path: &str,
        connector: &str,
        passthrough: bool,
    ) -> Result<String, String> {
        let write_path = if !systemd::is_root() {
            VmonConfig::user_config_path().unwrap_or_else(|| self.config_path.clone())
        } else {
            self.config_path.clone()
        };
        self.set_connector_mode_in(write_path, card_path, connector, passthrough)
    }

    pub fn unmanage_gpu(&mut self, card_name: &str) -> Result<String, String> {
        let write_path = if !systemd::is_root() {
            VmonConfig::user_config_path().unwrap_or_else(|| self.config_path.clone())
        } else {
            self.config_path.clone()
        };
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;

        let before = cfg.displays.len();
        cfg.displays
            .retain(|d| card_basename(&d.card) != Some(card_name));
        if cfg.displays.len() == before {
            return Err(format!(
                "{card_name} is not explicitly listed in {} (may be selected via card = \"auto\" or managed by the running daemon).",
                write_path.display()
            ));
        }
        if cfg.displays.is_empty() {
            return Err(
                "Cannot unmanage the last remaining GPU card. Use Daemon & System to stop test mode or uninstall vmon instead."
                    .to_string(),
            );
        }

        cfg.save_to_file(&write_path)
            .map_err(|e| format!("failed to save config: {e}"))?;
        self.config_path = write_path;

        if self
            .selected_display_item()
            .and_then(|d| card_basename(&d.card))
            == Some(card_name)
        {
            self.selected_display_id = None;
            self.dirty = false;
            self.draft_monitors.clear();
            self.selected_idx = None;
        }
        self.refresh_from_daemon();
        Ok(format!(
            "Unmanaged {card_name} — click Sync to System and reboot to return it to your desktop compositor."
        ))
    }

    pub fn refresh_from_daemon(&mut self) {
        let mut errors = Vec::new();
        self.available_displays.clear();
        self.all_daemon_layouts.clear();

        if let Ok(st) = self.client.status() {
            for d in &st.displays {
                self.available_displays.push(DisplayItem {
                    id: d.id.clone(),
                    card: d.physical_card.clone(),
                    connector: d.physical_connector.clone(),
                    width: d.physical_width,
                    height: d.physical_height,
                    refresh_hz: d.physical_refresh_hz,
                    passthrough: d.passthrough,
                    cpu_fallback_active: d.cpu_fallback_active,
                });
            }
            if self
                .selected_display_id
                .as_deref()
                .map(|id| !self.available_displays.iter().any(|d| d.id == id))
                .unwrap_or(true)
            {
                self.selected_display_id = self.available_displays.first().map(|d| d.id.clone());
            }
            let target = self
                .selected_display_id
                .as_deref()
                .and_then(|id| st.displays.iter().find(|d| d.id == id))
                .or_else(|| st.displays.first());
            if let Some(d) = target {
                self.phys_width = d.physical_width.max(1);
                self.phys_height = d.physical_height.max(1);
                self.phys_refresh_hz = d.physical_refresh_hz;
                self.active_layout = d.active_layout.clone();
                if d.max_outputs > 0 {
                    self.max_outputs = d.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS) as usize;
                }
                if !self.dirty {
                    self.editing_layout = d.active_layout.clone();
                    self.draft_monitors = d.outputs.iter().map(|o| o.rect.clone()).collect();
                    self.selected_idx = if self.draft_monitors.is_empty() {
                        None
                    } else {
                        Some(
                            self.selected_idx
                                .unwrap_or(0)
                                .min(self.draft_monitors.len() - 1),
                        )
                    };
                }
            }
            self.daemon_status = Some(st);
        } else {
            self.daemon_status = None;
        }

        self.preset_profiles.clear();
        self.saved_profiles.clear();
        self.layout_order.clear();

        match VmonConfig::from_file(&self.config_path) {
            Ok(cfg) => {
                if self.available_displays.is_empty() {
                    for (i, d) in cfg.displays.iter().enumerate() {
                        self.available_displays.push(DisplayItem {
                            id: d.effective_id(i),
                            card: d.card.clone(),
                            connector: d.connector.clone(),
                            width: d.width,
                            height: d.height,
                            refresh_hz: d.refresh_hz,
                            passthrough: d.passthrough,
                            cpu_fallback_active: false,
                        });
                    }
                    if self.selected_display_id.is_none() {
                        self.selected_display_id =
                            self.available_displays.first().map(|d| d.id.clone());
                    }
                } else {
                    // Prefer the saved user config's `passthrough` setting over a stale live daemon
                    // so clicking Split <-> Passthrough (1:1) updates the UI immediately before sync.
                    for item in &mut self.available_displays {
                        let cbase = card_basename(&item.card);
                        let matched = cfg.displays.iter().enumerate().find(|(i, d)| {
                            d.effective_id(*i) == item.id
                                || (d.connector == item.connector
                                    && (d.card == item.card
                                        || (cbase.is_some() && card_basename(&d.card) == cbase)))
                                || (cfg.displays.len() == 1
                                    && d.card == "auto"
                                    && d.connector == "auto")
                        });
                        if let Some((_, disp)) = matched {
                            item.passthrough = disp.passthrough;
                        }
                    }
                }
                let cfg_disp_idx = self
                    .selected_display_item()
                    .and_then(|item| find_config_display_index(&cfg, item))
                    .or_else(|| {
                        self.selected_display_id
                            .as_deref()
                            .and_then(|sel| cfg.find_display_index(sel).ok())
                    });

                if let Some(d_idx) = cfg_disp_idx {
                    let disp = &cfg.displays[d_idx];
                    if self.daemon_status.is_none() {
                        self.max_outputs =
                            (disp.virtual_driver.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS))
                                as usize;
                        if disp.width > 0 && disp.height > 0 {
                            self.phys_width = disp.width;
                            self.phys_height = disp.height;
                        }
                    }
                    let (pw, ph) = (self.phys_width, self.phys_height);
                    self.preset_profiles = disp
                        .layouts
                        .iter()
                        .map(|(k, v)| (k.clone(), v.resolved(pw, ph)))
                        .collect();
                    self.saved_profiles = self.preset_profiles.clone();
                    self.layout_order = disp.ordered_layout_names();
                    if !self.dirty {
                        if let Some(prof) = self.saved_profiles.get(&self.editing_layout) {
                            self.draft_monitors = prof.monitors.clone();
                            self.selected_idx = if self.draft_monitors.is_empty() {
                                None
                            } else {
                                Some(
                                    self.selected_idx
                                        .unwrap_or(0)
                                        .min(self.draft_monitors.len() - 1),
                                )
                            };
                        } else if self.draft_monitors.is_empty() {
                            if let Some(prof) = self.preset_profiles.get(&disp.default_layout) {
                                self.active_layout = disp.default_layout.clone();
                                self.editing_layout = disp.default_layout.clone();
                                self.draft_monitors = prof.monitors.clone();
                                self.selected_idx = Some(0);
                            }
                        }
                    }
                }
                self.cached_config = Some(cfg);
            }
            Err(err) => {
                self.cached_config = None;
                errors.push(format!("Config error ({}): {err}", self.config_path.display()));
            }
        }

        self.daemon_layouts.clear();
        if self.daemon_status.is_some() {
            let ids: Vec<String> = self
                .available_displays
                .iter()
                .map(|d| d.id.clone())
                .collect();
            for disp_id in ids {
                match self.client.list_layouts_for(Some(&disp_id)) {
                    Ok((active, layouts)) => {
                        let mut dmap = BTreeMap::new();
                        let mut dorder = Vec::new();
                        for l in layouts {
                            dorder.push(l.name.clone());
                            if !l.monitors.is_empty() {
                                dmap.insert(
                                    l.name.clone(),
                                    LayoutProfile {
                                        description: l.description,
                                        monitors: l.monitors,
                                    },
                                );
                            }
                        }
                        if self.selected_display_id.as_deref() == Some(disp_id.as_str()) {
                            self.active_layout = active.clone();
                            for name in &dorder {
                                if !self.layout_order.contains(name) {
                                    self.layout_order.push(name.clone());
                                }
                            }
                            for (k, v) in &dmap {
                                self.daemon_layouts.insert(k.clone(), v.clone());
                                self.preset_profiles
                                    .entry(k.clone())
                                    .or_insert_with(|| v.clone());
                            }
                        }
                        self.all_daemon_layouts.insert(disp_id, (active, dmap, dorder));
                    }
                    Err(err) => {
                        if self.selected_display_id.as_deref() == Some(disp_id.as_str()) {
                            errors.push(format!("list_layouts({disp_id}) failed: {err}"));
                        }
                    }
                }
            }
        }
        self.system_config_synced = if systemd::is_root() {
            true
        } else {
            VmonConfig::user_config_path()
                .map(|p| {
                    VmonConfig::user_and_system_layouts_match(
                        &p,
                        Path::new(systemd::SYSTEM_CONFIG_PATH),
                    )
                })
                .unwrap_or(true)
        };
        self.last_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join(" • "))
        };
        self.sync_layout_order();
    }

    pub fn sync_layout_order(&mut self) {
        self.layout_order
            .retain(|name| self.preset_profiles.contains_key(name));
        for name in self.preset_profiles.keys() {
            if !self.layout_order.contains(name) {
                self.layout_order.push(name.clone());
            }
        }
    }

    pub fn reorder_layout(&mut self, from_name: &str, to_name: &str) -> Result<bool, String> {
        self.sync_layout_order();
        let Some(from_idx) = self.layout_order.iter().position(|n| n == from_name) else {
            return Ok(false);
        };
        let Some(to_idx) = self.layout_order.iter().position(|n| n == to_name) else {
            return Ok(false);
        };
        if from_idx == to_idx {
            return Ok(false);
        }
        let item = self.layout_order.remove(from_idx);
        self.layout_order.insert(to_idx, item);
        if let Err(err) = self.persist_layout_order() {
            let item = self.layout_order.remove(to_idx);
            self.layout_order.insert(from_idx, item);
            return Err(err);
        }
        Ok(true)
    }

    pub fn persist_layout_order_in(&mut self, write_path: PathBuf) -> Result<(), String> {
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;
        self.materialize_auto_in_config(&mut cfg);
        if let Some(item) = self.selected_display_item().cloned() {
            let disp = cfg.find_or_insert_display_mut(&item.card, &item.connector, Some(&item.id));
            disp.layout_order = self.layout_order.clone();
        } else if let Some(disp) = cfg.displays.first_mut() {
            disp.layout_order = self.layout_order.clone();
        }
        cfg.save_to_file(&write_path)
            .map_err(|e| format!("failed to save layout order: {e}"))?;
        self.config_path = write_path.clone();
        self.cached_config = Some(cfg);
        self.system_config_synced = if systemd::is_root() {
            true
        } else {
            VmonConfig::user_and_system_layouts_match(
                &write_path,
                Path::new(systemd::SYSTEM_CONFIG_PATH),
            )
        };
        if self.daemon_status.is_some() && systemd::is_root() {
            self.client
                .reload_config()
                .map_err(|e| format!("saved layout order, but reload failed: {e}"))?;
        }
        Ok(())
    }

    pub fn persist_layout_order(&mut self) -> Result<(), String> {
        let write_path = if !systemd::is_root() {
            VmonConfig::user_config_path().unwrap_or_else(|| self.config_path.clone())
        } else {
            self.config_path.clone()
        };
        self.persist_layout_order_in(write_path)
    }

    pub fn next_new_layout_name(&self) -> String {
        for n in 1u64.. {
            let candidate = format!("layout-{n}");
            if !self.preset_profiles.contains_key(&candidate) {
                return candidate;
            }
        }
        unreachable!("u64 layout counter exhausted")
    }
}

pub fn validate_monitor_names(monitors: &[VirtualMonitorRect]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (i, m) in monitors.iter().enumerate() {
        let trimmed = m.name.trim();
        if trimmed.is_empty() {
            return Err(format!("Monitor #{} name cannot be empty.", i + 1));
        }
        if !seen.insert(trimmed) {
            return Err(format!("Duplicate monitor name '{trimmed}'."));
        }
    }
    Ok(())
}

pub fn resolve_privileged_paths(cfg_path: &Path) -> Result<(String, String), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to resolve current executable: {e}"))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "current executable has no parent directory".to_string())?;
    let canon_dir = std::fs::canonicalize(exe_dir)
        .map_err(|e| format!("failed to canonicalize executable dir: {e}"))?;
    let canon_cfg = std::fs::canonicalize(cfg_path)
        .map_err(|e| format!("failed to canonicalize config path {}: {e}", cfg_path.display()))?;
    let dir_str = canon_dir
        .to_str()
        .ok_or_else(|| "executable directory path is not valid UTF-8".to_string())?
        .to_string();
    let cfg_str = canon_cfg
        .to_str()
        .ok_or_else(|| "config path is not valid UTF-8".to_string())?
        .to_string();
    Ok((dir_str, cfg_str))
}

pub fn resolve_privileged_file_path(path: &Path) -> Result<String, String> {
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("failed to canonicalize {}: {e}", path.display()))?;
    canon
        .to_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_cfg(name: &str, content: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "vmon-gui-test-{name}-{}-{nanos}.toml",
            std::process::id()
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn validate_monitor_names_rejects_empty_and_duplicates() {
        let valid = vec![
            VirtualMonitorRect {
                name: "left".into(),
                x: 0,
                y: 0,
                width: 880,
                height: 1440,
                refresh_hz: 0,
            },
            VirtualMonitorRect {
                name: "right".into(),
                x: 880,
                y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 0,
            },
        ];
        assert!(validate_monitor_names(&valid).is_ok());

        let mut dup = valid.clone();
        dup[1].name = " left ".into();
        assert!(validate_monitor_names(&dup).is_err());

        let mut blank = valid;
        blank[0].name = "   ".into();
        assert!(validate_monitor_names(&blank).is_err());
    }

    #[test]
    fn add_monitor_resolves_overlaps_and_enforces_max_outputs() {
        let mut st = AppState::empty_with_config(PathBuf::from("/nonexistent.toml"));
        st.phys_width = 3440;
        st.phys_height = 1440;
        st.max_outputs = 2;
        let full = VirtualMonitorRect {
            name: "main".into(),
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
            refresh_hz: 0,
        };
        st.draft_monitors = vec![full.clone()];
        st.saved_profiles.insert(
            "fullscreen".into(),
            LayoutProfile {
                description: "full".into(),
                monitors: vec![full],
            },
        );
        st.editing_layout = "fullscreen".into();

        st.add_monitor().expect("second monitor should succeed");
        assert_eq!(st.draft_monitors.len(), 2);
        assert!(!st.draft_monitors[0].overlaps(&st.draft_monitors[1]));
        assert!(st.dirty);

        // Third monitor exceeds max_outputs = 2
        assert!(st.add_monitor().is_err());
    }

    #[test]
    fn recompute_dirty_clears_when_reverted_to_saved() {
        let mut st = AppState::empty_with_config(PathBuf::from("/nonexistent.toml"));
        let orig = VirtualMonitorRect {
            name: "main".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 0,
        };
        st.editing_layout = "fullscreen".into();
        st.saved_profiles.insert(
            "fullscreen".into(),
            LayoutProfile {
                description: "".into(),
                monitors: vec![orig.clone()],
            },
        );
        st.draft_monitors = vec![orig.clone()];
        st.draft_monitors[0].name = "edited".into();
        st.recompute_dirty();
        assert!(st.dirty);

        st.draft_monitors[0].name = orig.name;
        st.recompute_dirty();
        assert!(!st.dirty);
    }

    #[test]
    fn set_connector_mode_preserves_primary_auto_display_when_opting_in_second_gpu() {
        let cfg_path = make_temp_cfg("auto-optin", include_str!("../../../config/default.toml"));
        let mut st = AppState::empty_with_config(cfg_path.clone());
        st.available_displays.push(DisplayItem {
            id: "card1:HDMI-A-2".into(),
            card: "/dev/dri/card1".into(),
            connector: "HDMI-A-2".into(),
            width: 3440,
            height: 1440,
            refresh_hz: 100,
            passthrough: false,
            cpu_fallback_active: false,
        });
        st.selected_display_id = Some("card1:HDMI-A-2".into());

        st.set_connector_mode_in(cfg_path.clone(), "/dev/dri/card0", "eDP-1", false)
            .expect("opting in second GPU should succeed");

        let saved = VmonConfig::from_file(&cfg_path).unwrap();
        assert_eq!(saved.displays.len(), 2);
        assert_eq!(saved.displays[0].card, "/dev/dri/card1");
        assert_eq!(saved.displays[0].connector, "HDMI-A-2");
        assert_eq!(saved.displays[1].card, "/dev/dri/card0");
        assert_eq!(saved.displays[1].connector, "eDP-1");
        assert!(!saved.displays[1].passthrough);

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn next_new_layout_name_skips_existing_entries() {
        let mut st = AppState::empty_with_config(PathBuf::from("/nonexistent.toml"));
        let empty = LayoutProfile {
            description: String::new(),
            monitors: Vec::new(),
        };
        st.preset_profiles.insert("layout-1".into(), empty.clone());
        st.preset_profiles.insert("layout-2".into(), empty);
        assert_eq!(st.next_new_layout_name(), "layout-3");
    }

    #[test]
    fn sidebar_groups_prefer_user_saved_layout_over_stale_daemon_layout() {
        let cfg_path = make_temp_cfg("user-wins", include_str!("../../../config/default.toml"));
        let mut cfg = VmonConfig::from_file(&cfg_path).unwrap();
        cfg.displays[0].card = "/dev/dri/card1".into();
        cfg.displays[0].connector = "HDMI-A-2".into();
        cfg.displays[0].id = Some("card1:HDMI-A-2".into());
        // User edited "dual" to have 3 monitors in user config, while daemon still has 2.
        cfg.displays[0].layouts.insert(
            "dual".into(),
            LayoutProfile {
                description: "user-edited 3-up".into(),
                monitors: vec![
                    VirtualMonitorRect {
                        name: "a".into(),
                        x: 0,
                        y: 0,
                        width: 1000,
                        height: 1440,
                        refresh_hz: 0,
                    },
                    VirtualMonitorRect {
                        name: "b".into(),
                        x: 1000,
                        y: 0,
                        width: 1000,
                        height: 1440,
                        refresh_hz: 0,
                    },
                    VirtualMonitorRect {
                        name: "c".into(),
                        x: 2000,
                        y: 0,
                        width: 1440,
                        height: 1440,
                        refresh_hz: 0,
                    },
                ],
            },
        );

        let mut st = AppState::empty_with_config(cfg_path.clone());
        st.cached_config = Some(cfg);
        st.available_displays.push(DisplayItem {
            id: "card1:HDMI-A-2".into(),
            card: "/dev/dri/card1".into(),
            connector: "HDMI-A-2".into(),
            width: 3440,
            height: 1440,
            refresh_hz: 100,
            passthrough: false,
            cpu_fallback_active: false,
        });
        // Keep a different display selected so build_sidebar_groups takes the non-selected merge path
        st.selected_display_id = Some("other".into());
        let mut stale_daemon_map = BTreeMap::new();
        stale_daemon_map.insert(
            "dual".into(),
            LayoutProfile {
                description: "stale daemon 2-up".into(),
                monitors: vec![
                    VirtualMonitorRect {
                        name: "left".into(),
                        x: 0,
                        y: 0,
                        width: 1720,
                        height: 1440,
                        refresh_hz: 0,
                    },
                    VirtualMonitorRect {
                        name: "right".into(),
                        x: 1720,
                        y: 0,
                        width: 1720,
                        height: 1440,
                        refresh_hz: 0,
                    },
                ],
            },
        );
        stale_daemon_map.insert(
            "sys-only".into(),
            LayoutProfile {
                description: "only on daemon".into(),
                monitors: vec![VirtualMonitorRect {
                    name: "main".into(),
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    refresh_hz: 0,
                }],
            },
        );
        st.all_daemon_layouts.insert(
            "card1:HDMI-A-2".into(),
            (
                "dual".into(),
                stale_daemon_map,
                vec!["dual".into(), "sys-only".into()],
            ),
        );

        let groups = st.build_sidebar_groups();
        assert_eq!(groups.len(), 1);
        let dual_entry = groups[0]
            .layouts
            .iter()
            .find(|(name, _, _, _)| name == "dual")
            .expect("dual layout should be present");
        assert_eq!(
            dual_entry.1, 3,
            "user config 3-monitor count must take precedence over stale daemon 2-monitor count"
        );
        assert!(
            groups[0]
                .layouts
                .iter()
                .any(|(name, _, _, _)| name == "sys-only"),
            "daemon-only layout must still be surfaced"
        );
        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn persist_layout_order_materializes_auto_display() {
        let cfg_path = make_temp_cfg("order-auto", include_str!("../../../config/default.toml"));
        let mut st = AppState::empty_with_config(cfg_path.clone());
        st.available_displays.push(DisplayItem {
            id: "card1:DP-1".into(),
            card: "/dev/dri/card1".into(),
            connector: "DP-1".into(),
            width: 3440,
            height: 1440,
            refresh_hz: 100,
            passthrough: false,
            cpu_fallback_active: false,
        });
        st.selected_display_id = Some("card1:DP-1".into());
        st.layout_order = vec!["fullscreen".into(), "dual".into()];

        st.persist_layout_order_in(cfg_path.clone())
            .expect("persist layout order should succeed");

        let saved = VmonConfig::from_file(&cfg_path).unwrap();
        assert_eq!(saved.displays.len(), 1);
        assert_eq!(saved.displays[0].card, "/dev/dri/card1");
        assert_eq!(saved.displays[0].connector, "DP-1");
        assert_eq!(saved.displays[0].layout_order, vec!["fullscreen", "dual"]);
        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn save_display_settings_persists_valid_and_rejects_invalid() {
        let cfg_path = make_temp_cfg("disp-settings", include_str!("../../../config/default.toml"));
        let mut st = AppState::empty_with_config(cfg_path.clone());
        st.cached_config = Some(VmonConfig::from_file(&cfg_path).unwrap());
        st.available_displays.push(DisplayItem {
            id: "card1:HDMI-A-2".into(),
            card: "/dev/dri/card1".into(),
            connector: "HDMI-A-2".into(),
            width: 3440,
            height: 1440,
            refresh_hz: 100,
            passthrough: false,
            cpu_fallback_active: false,
        });
        st.selected_display_id = Some("card1:HDMI-A-2".into());

        let mut settings = st
            .current_display_settings()
            .expect("current settings should load");
        settings.default_layout = "fullscreen".into();
        settings.width = 3440;
        settings.height = 1440;
        settings.refresh_hz = 120;
        settings.max_outputs = 6;
        settings.hdr_enable = true;
        settings.auto_physical_mm = false;
        settings.monitor_name = "MyDesk".into();
        settings.output_prefix = "VMON".into();
        settings.auto_passthrough_siblings = false;

        st.save_display_settings_in(cfg_path.clone(), settings.clone())
            .expect("valid settings should save");

        let saved = VmonConfig::from_file(&cfg_path).unwrap();
        assert!(!saved.auto_passthrough_siblings);
        assert_eq!(saved.displays.len(), 1);
        let d = &saved.displays[0];
        assert_eq!(d.default_layout, "fullscreen");
        assert_eq!(d.width, 3440);
        assert_eq!(d.height, 1440);
        assert_eq!(d.refresh_hz, 120);
        assert_eq!(d.virtual_driver.max_outputs, 6);
        assert!(d.virtual_driver.hdr_enable);
        assert!(!d.virtual_driver.auto_physical_mm);
        assert_eq!(d.virtual_driver.monitor_name, "MyDesk");
        assert_eq!(d.virtual_driver.output_prefix, "VMON");

        let mut bad = settings.clone();
        bad.monitor_name = "TooLongMonitorName123".into();
        assert!(st.save_display_settings_in(cfg_path.clone(), bad).is_err());

        let mut bad_prefix = settings.clone();
        bad_prefix.output_prefix = "bad/prefix".into();
        assert!(st
            .save_display_settings_in(cfg_path.clone(), bad_prefix)
            .is_err());

        let mut bad_max = settings;
        bad_max.max_outputs = 9;
        assert!(st
            .save_display_settings_in(cfg_path.clone(), bad_max)
            .is_err());

        let _ = std::fs::remove_file(&cfg_path);
    }
}
