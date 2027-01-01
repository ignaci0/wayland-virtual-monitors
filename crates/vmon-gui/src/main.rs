use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use gtk4::cairo;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::gdk::{ContentProvider, DragAction, Key, ModifierType};
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CssProvider, DragSource,
    DrawingArea, DropTarget, Entry, EventControllerKey, GestureClick, HeaderBar, Image, Label,
    ListBox, ListBoxRow, Orientation, PolicyType, Scale, ScrolledWindow, SelectionMode, Separator,
    SpinButton, Stack, StackTransitionType, Switch, ToggleButton,
};

use vmon_core::client::{DaemonStatus, VmonClient};
use vmon_core::config::{
    card_basename, LayoutProfile, VirtualMonitorRect, VmonConfig, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::drm_probe::{enumerate_physical_gpus, PhysicalGpuInfo};
use vmon_core::ipc::SplitDirection;
use vmon_core::layout::{
    clamp_to_physical, fill_gaps, format_aspect_ratio, resize_to_aspect, resolve_overlaps,
    split_monitor_in_list, AspectLock,
};
use vmon_core::systemd;

const APP_ID: &str = "io.github.wayland_virtual_monitors.VmonGui";

#[derive(Debug, Clone)]
struct DisplayItem {
    id: String,
    card: String,
    connector: String,
    width: u32,
    height: u32,
    refresh_hz: u32,
    passthrough: bool,
    cpu_fallback_active: bool,
}

struct SidebarGroup {
    display: DisplayItem,
    layouts: Vec<(String, usize, bool, Option<&'static str>)>,
}

#[derive(Debug, Clone)]
struct AppState {
    client: VmonClient,
    config_path: PathBuf,
    selected_display_id: Option<String>,
    available_displays: Vec<DisplayItem>,
    physical_gpus: Vec<PhysicalGpuInfo>,
    cached_config: Option<VmonConfig>,
    /// Per-display `(active_layout, daemon_layouts_map, ordered_names)` fetched from the daemon.
    all_daemon_layouts: BTreeMap<String, (String, BTreeMap<String, LayoutProfile>, Vec<String>)>,
    phys_width: u32,
    phys_height: u32,
    phys_refresh_hz: u32,
    max_outputs: usize,
    active_layout: String,
    editing_layout: String,
    daemon_status: Option<DaemonStatus>,
    preset_profiles: BTreeMap<String, LayoutProfile>,
    saved_profiles: BTreeMap<String, LayoutProfile>,
    daemon_layouts: BTreeMap<String, LayoutProfile>,
    system_config_synced: bool,
    layout_order: Vec<String>,
    draft_monitors: Vec<VirtualMonitorRect>,
    selected_idx: Option<usize>,
    dirty: bool,
    last_error: Option<String>,
}

impl AppState {
    fn new() -> Self {
        let config_path = VmonConfig::find_default_path();
        let mut s = Self {
            client: VmonClient::default(),
            config_path,
            selected_display_id: None,
            available_displays: Vec::new(),
            physical_gpus: Vec::new(),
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
        };
        s.refresh_from_daemon();
        s
    }

    fn selected_display_item(&self) -> Option<&DisplayItem> {
        let sel = self.selected_display_id.as_deref()?;
        self.available_displays.iter().find(|d| d.id == sel)
    }

    fn build_sidebar_groups(&self) -> Vec<SidebarGroup> {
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
                    let cfg_idx = cfg.find_display_index(&item.id).ok().or_else(|| {
                        let cbase = card_basename(&item.card);
                        cfg.displays.iter().position(|d| {
                            let same_card = d.card == item.card
                                || (cbase.is_some() && card_basename(&d.card) == cbase);
                            same_card && d.connector == item.connector
                        })
                    });
                    if let Some(idx) = cfg_idx {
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
                        merged_map.insert(k.clone(), v.clone());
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

    fn set_connector_mode(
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
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;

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
            "Set {connector} ({card_path}) to {mode_label} — click Sync to System & restart to apply."
        ))
    }

    fn unmanage_gpu(&mut self, card_name: &str) -> Result<String, String> {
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

    fn refresh_from_daemon(&mut self) {
        let mut errors = Vec::new();
        self.available_displays.clear();
        self.all_daemon_layouts.clear();
        self.physical_gpus = enumerate_physical_gpus();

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
                    // so clicking Split <-> Passthrough (1:1) updates the UI immediately before restart.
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
                    .selected_display_id
                    .as_deref()
                    .and_then(|sel| cfg.find_display_index(sel).ok())
                    .or_else(|| {
                        self.selected_display_item().and_then(|item| {
                            let cbase = card_basename(&item.card);
                            cfg.displays.iter().position(|d| {
                                let same_card = d.card == item.card
                                    || (cbase.is_some() && card_basename(&d.card) == cbase);
                                same_card && d.connector == item.connector
                            })
                        })
                    })
                    .or_else(|| {
                        (cfg.displays.len() == 1
                            && cfg.displays[0].card == "auto"
                            && cfg.displays[0].connector == "auto")
                            .then_some(0)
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
                    if self.draft_monitors.is_empty() {
                        if let Some(prof) = self.preset_profiles.get(&disp.default_layout) {
                            self.active_layout = disp.default_layout.clone();
                            self.editing_layout = disp.default_layout.clone();
                            self.draft_monitors = prof.monitors.clone();
                            self.selected_idx = Some(0);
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
                                self.preset_profiles.insert(k.clone(), v.clone());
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

    fn sync_layout_order(&mut self) {
        self.layout_order
            .retain(|name| self.preset_profiles.contains_key(name));
        for name in self.preset_profiles.keys() {
            if !self.layout_order.contains(name) {
                self.layout_order.push(name.clone());
            }
        }
    }

    fn reorder_layout(&mut self, from_name: &str, to_name: &str) -> Result<bool, String> {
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

    fn persist_layout_order(&mut self) -> Result<(), String> {
        let write_path = if !systemd::is_root() {
            VmonConfig::user_config_path().unwrap_or_else(|| self.config_path.clone())
        } else {
            self.config_path.clone()
        };
        let mut cfg = VmonConfig::from_file(&write_path)
            .or_else(|_| VmonConfig::from_file(&self.config_path))
            .map_err(|e| format!("failed to read config: {e}"))?;
        if let Some(item) = self.selected_display_item().cloned() {
            let disp = cfg.find_or_insert_display_mut(&item.card, &item.connector, Some(&item.id));
            disp.layout_order = self.layout_order.clone();
        } else if let Some(disp) = cfg.displays.first_mut() {
            disp.layout_order = self.layout_order.clone();
        }
        cfg.save_to_file(&write_path)
            .map_err(|e| format!("failed to save layout order: {e}"))?;
        self.config_path = write_path.clone();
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

    fn next_new_layout_name(&self) -> String {
        for n in 1..1000 {
            let candidate = format!("layout-{n}");
            if !self.preset_profiles.contains_key(&candidate) {
                return candidate;
            }
        }
        "custom".to_string()
    }
}

fn validate_monitor_names(monitors: &[VirtualMonitorRect]) -> Result<(), String> {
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

fn resolve_privileged_paths(cfg_path: &Path) -> Result<(String, String), String> {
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

fn resolve_privileged_file_path(path: &Path) -> Result<String, String> {
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("failed to canonicalize {}: {e}", path.display()))?;
    canon
        .to_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn show_error_dialog(parent: &ApplicationWindow, title: &str, details: &str) {
    let dialog = gtk4::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(480)
        .default_height(210)
        .build();

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);

    let scroll = ScrolledWindow::new();
    scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_min_content_height(90);

    let msg = Label::new(Some(details));
    msg.set_selectable(true);
    msg.set_wrap(true);
    msg.set_xalign(0.0);
    msg.set_yalign(0.0);
    msg.add_css_class("monospace");
    msg.set_margin_top(8);
    msg.set_margin_bottom(8);
    msg.set_margin_start(10);
    msg.set_margin_end(10);
    scroll.set_child(Some(&msg));
    scroll.add_css_class("card");
    vbox.append(&scroll);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);

    let copy_btn = Button::with_label("Copy Error");
    let close_btn = Button::with_label("Close");
    close_btn.add_css_class("suggested-action");
    buttons.append(&copy_btn);
    buttons.append(&close_btn);
    vbox.append(&buttons);

    let text_to_copy = details.to_string();
    let copy_btn_ref = copy_btn.clone();
    copy_btn.connect_clicked(move |_| {
        if let Some(display) = gtk4::gdk::Display::default() {
            display.clipboard().set_text(&text_to_copy);
            copy_btn_ref.set_label("Copied");
        }
    });

    let dlg_close = dialog.clone();
    close_btn.connect_clicked(move |_| dlg_close.close());

    dialog.set_child(Some(&vbox));
    dialog.present();
}

fn confirm_destructive_action(
    parent: &ApplicationWindow,
    title: &str,
    body: &str,
    confirm_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = gtk4::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .default_width(380)
        .build();
    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);

    let msg = Label::new(Some(body));
    msg.set_wrap(true);
    msg.set_halign(Align::Start);
    vbox.append(&msg);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let ok_btn = Button::with_label(confirm_label);
    ok_btn.add_css_class("destructive-action");
    buttons.append(&cancel_btn);
    buttons.append(&ok_btn);
    vbox.append(&buttons);

    let dlg_cancel = dialog.clone();
    cancel_btn.connect_clicked(move |_| dlg_cancel.close());

    let dlg_ok = dialog.clone();
    ok_btn.connect_clicked(move |_| {
        dlg_ok.close();
        on_confirm();
    });

    dialog.set_child(Some(&vbox));
    dialog.present();
}

fn confirm_unmanage_gpu(
    parent: &ApplicationWindow,
    card_name: &str,
    gpu_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    confirm_destructive_action(
        parent,
        &format!("Unmanage {card_name}?"),
        &format!(
            "Remove {card_name} ({gpu_label}) and its saved connector layouts from your config?\n\nAfter you click Sync to System and reboot, your desktop compositor will drive it directly again."
        ),
        "Unmanage",
        on_confirm,
    );
}

fn show_last_gpu_dialog(
    parent: &ApplicationWindow,
    card_name: &str,
    on_open_system: impl Fn() + 'static,
) {
    let dialog = gtk4::Window::builder()
        .title(&format!("{card_name} is the only managed GPU"))
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .default_width(390)
        .build();
    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);

    let msg = Label::new(Some(&format!(
        "vmon needs at least one managed GPU card while running.\n\nTo return {card_name} directly to your desktop compositor, stop test mode or uninstall/disable vmon from Daemon & System."
    )));
    msg.set_wrap(true);
    msg.set_halign(Align::Start);
    vbox.append(&msg);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel_btn = Button::with_label("Keep Managed");
    let sys_btn = Button::with_label("Open Daemon & System");
    sys_btn.add_css_class("suggested-action");
    buttons.append(&cancel_btn);
    buttons.append(&sys_btn);
    vbox.append(&buttons);

    let dlg_cancel = dialog.clone();
    cancel_btn.connect_clicked(move |_| dlg_cancel.close());

    let dlg_sys = dialog.clone();
    sys_btn.connect_clicked(move |_| {
        dlg_sys.close();
        on_open_system();
    });

    dialog.set_child(Some(&vbox));
    dialog.present();
}

fn confirm_discard_unsaved(
    parent: &ApplicationWindow,
    action_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = gtk4::Window::builder()
        .title("Discard unsaved changes?")
        .transient_for(parent)
        .modal(true)
        .resizable(false)
        .default_width(360)
        .build();
    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(18);
    vbox.set_margin_end(18);

    let msg = Label::new(Some(&format!(
        "You have unsaved edits in the current layout. {action_label} will discard them."
    )));
    msg.set_wrap(true);
    msg.set_halign(Align::Start);
    vbox.append(&msg);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let discard_btn = Button::with_label("Discard");
    discard_btn.add_css_class("destructive-action");
    buttons.append(&cancel_btn);
    buttons.append(&discard_btn);
    vbox.append(&buttons);

    let dlg_cancel = dialog.clone();
    cancel_btn.connect_clicked(move |_| dlg_cancel.close());

    let dlg_ok = dialog.clone();
    discard_btn.connect_clicked(move |_| {
        dlg_ok.close();
        on_confirm();
    });

    dialog.set_child(Some(&vbox));
    dialog.present();
}

fn main() -> glib::ExitCode {
    // Handle self-invoked privileged install/uninstall actions (via pkexec) without starting GTK.
    let args: Vec<String> = std::env::args().collect();
    if let Some(cmd) = args.get(1).map(|s| s.as_str()) {
        if cmd == "--privileged-install" {
            let bin_dir = match args.get(2) {
                Some(s) => PathBuf::from(s),
                None => match std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                {
                    Some(d) => d,
                    None => {
                        eprintln!("missing binary directory and could not resolve current_exe");
                        return glib::ExitCode::FAILURE;
                    }
                },
            };
            let cfg_path = args.get(3).map(PathBuf::from);
            if !bin_dir.is_absolute() || !bin_dir.is_dir() {
                eprintln!("invalid binary directory: {}", bin_dir.display());
                return glib::ExitCode::FAILURE;
            }
            if let Some(ref cp) = cfg_path {
                if !cp.is_absolute() || !cp.is_file() {
                    eprintln!("invalid config path: {}", cp.display());
                    return glib::ExitCode::FAILURE;
                }
            }
            match systemd::install_system_files(&bin_dir, cfg_path.as_deref(), true) {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-uninstall" {
            match systemd::uninstall_system_files() {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-test-start" {
            let bin_dir = match args.get(2) {
                Some(s) => PathBuf::from(s),
                None => match std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                {
                    Some(d) => d,
                    None => {
                        eprintln!("missing binary directory and could not resolve current_exe");
                        return glib::ExitCode::FAILURE;
                    }
                },
            };
            let cfg_path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(VmonConfig::find_default_path);
            if !bin_dir.is_absolute() || !bin_dir.is_dir() {
                eprintln!("invalid binary directory: {}", bin_dir.display());
                return glib::ExitCode::FAILURE;
            }
            if !cfg_path.is_absolute() || !cfg_path.is_file() {
                eprintln!("invalid config path: {}", cfg_path.display());
                return glib::ExitCode::FAILURE;
            }
            match systemd::start_ram_test(&bin_dir, &cfg_path) {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-test-stop" {
            match systemd::stop_ram_test() {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-sync-config" {
            let Some(src_arg) = args.get(2) else {
                eprintln!("missing source config.toml path");
                return glib::ExitCode::FAILURE;
            };
            let src_path = PathBuf::from(src_arg);
            if !src_path.is_absolute() || !src_path.is_file() {
                eprintln!("invalid config.toml path: {}", src_path.display());
                return glib::ExitCode::FAILURE;
            }
            match systemd::sync_system_config(&src_path) {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-sync-gdm-monitors" {
            let Some(src_arg) = args.get(2) else {
                eprintln!("missing source monitors.xml path");
                return glib::ExitCode::FAILURE;
            };
            let src_path = PathBuf::from(src_arg);
            if !src_path.is_absolute() || !src_path.is_file() {
                eprintln!("invalid monitors.xml path: {}", src_path.display());
                return glib::ExitCode::FAILURE;
            }
            match systemd::sync_gdm_monitors_xml(&src_path) {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        } else if cmd == "--privileged-clear-gdm-monitors" {
            match systemd::remove_gdm_monitors_xml() {
                Ok(msg) => {
                    println!("{msg}");
                    return glib::ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    return glib::ExitCode::FAILURE;
                }
            }
        }
    }

    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}

fn make_section_heading(text: &str) -> Label {
    let lbl = Label::new(Some(text));
    lbl.set_halign(Align::Start);
    lbl.add_css_class("heading");
    lbl.set_margin_top(6);
    lbl.set_margin_bottom(2);
    lbl
}

fn make_reset_button(tooltip: &str) -> Button {
    let btn = Button::from_icon_name("edit-undo-symbolic");
    btn.add_css_class("flat");
    btn.set_valign(Align::Center);
    btn.set_tooltip_text(Some(tooltip));
    btn
}

fn make_pref_row_with_reset(
    title: &str,
    subtitle: Option<&str>,
    control: &impl IsA<gtk4::Widget>,
    reset_btn: &Button,
) -> ListBoxRow {
    let container = GtkBox::new(Orientation::Horizontal, 6);
    container.set_valign(Align::Center);
    control.set_valign(Align::Center);
    container.append(control);
    container.append(reset_btn);
    make_pref_row(title, subtitle, &container)
}

fn make_pref_row(
    title: &str,
    subtitle: Option<&str>,
    control: &impl IsA<gtk4::Widget>,
) -> ListBoxRow {
    let row_box = GtkBox::new(Orientation::Horizontal, 12);
    row_box.set_margin_top(10);
    row_box.set_margin_bottom(10);
    row_box.set_margin_start(14);
    row_box.set_margin_end(14);

    let text_col = GtkBox::new(Orientation::Vertical, 2);
    text_col.set_hexpand(true);
    text_col.set_valign(Align::Center);

    let title_lbl = Label::new(Some(title));
    title_lbl.set_halign(Align::Start);
    title_lbl.add_css_class("row-title");
    text_col.append(&title_lbl);

    if let Some(sub) = subtitle {
        let sub_lbl = Label::new(Some(sub));
        sub_lbl.set_halign(Align::Start);
        sub_lbl.add_css_class("dim-label");
        sub_lbl.add_css_class("caption");
        text_col.append(&sub_lbl);
    }

    control.set_valign(Align::Center);
    row_box.append(&text_col);
    row_box.append(control);

    let row = ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_child(Some(&row_box));
    row
}

fn wrap_in_scroll_page(content: &GtkBox) -> ScrolledWindow {
    let scroll = ScrolledWindow::new();
    scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_hexpand(true);

    let outer = GtkBox::new(Orientation::Horizontal, 0);
    outer.set_halign(Align::Center);
    content.set_width_request(660);
    content.set_margin_top(20);
    content.set_margin_bottom(24);
    content.set_margin_start(20);
    content.set_margin_end(20);
    outer.append(content);
    scroll.set_child(Some(&outer));
    scroll
}

fn build_ui(app: &Application) {
    if let Some(existing) = app
        .active_window()
        .or_else(|| app.windows().into_iter().next())
    {
        existing.present();
        return;
    }

    install_css();
    gtk4::Window::set_default_icon_name(APP_ID);

    let state = Rc::new(RefCell::new(AppState::new()));
    let updating_inputs = Rc::new(Cell::new(false));
    let rebuilding_sidebar = Rc::new(Cell::new(false));

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Virtual Monitors")
        .default_width(1280)
        .default_height(900)
        .build();

    // GNOME Settings style HeaderBar with centered title + subtitle
    let header = HeaderBar::new();
    let title_box = GtkBox::new(Orientation::Vertical, 0);
    title_box.set_valign(Align::Center);
    let title_lbl = Label::new(Some("Virtual Monitors"));
    title_lbl.add_css_class("title");
    let subtitle_lbl = Label::new(Some("Connecting…"));
    subtitle_lbl.set_single_line_mode(true);
    subtitle_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    subtitle_lbl.add_css_class("subtitle");
    subtitle_lbl.add_css_class("dim-label");
    title_box.append(&title_lbl);
    title_box.append(&subtitle_lbl);
    header.set_title_widget(Some(&title_box));

    let refresh_btn = Button::from_icon_name("view-refresh-symbolic");
    refresh_btn.set_tooltip_text(Some("Refresh live daemon state"));
    let reload_btn = Button::with_label("Reload");
    reload_btn.set_tooltip_text(Some("Reload presets from config.toml"));
    header.pack_start(&refresh_btn);
    header.pack_start(&reload_btn);
    window.set_titlebar(Some(&header));

    // Split shell: Left Sidebar (Layouts list + '+' button + Daemon & System) | Right Stack
    let shell = GtkBox::new(Orientation::Horizontal, 0);
    shell.set_vexpand(true);
    shell.set_hexpand(true);

    let sidebar_box = GtkBox::new(Orientation::Vertical, 0);
    sidebar_box.set_width_request(280);
    sidebar_box.add_css_class("sidebar-pane");

    // Scrollable list of GPU cards, connectors, and layouts in left sidebar
    // Maps sidebar ListBoxRow widget_name -> (display_id, layout_name)
    let sidebar_row_map: Rc<RefCell<HashMap<String, (String, String)>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let layouts_scroll = ScrolledWindow::new();
    layouts_scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    layouts_scroll.set_vexpand(true);

    let layouts_sidebar_list = ListBox::new();
    layouts_sidebar_list.set_selection_mode(SelectionMode::Single);
    layouts_sidebar_list.add_css_class("navigation-sidebar");
    layouts_scroll.set_child(Some(&layouts_sidebar_list));
    sidebar_box.append(&layouts_scroll);

    // Bottom pinned item: Daemon & System
    sidebar_box.append(&Separator::new(Orientation::Horizontal));
    let system_sidebar_list = ListBox::new();
    system_sidebar_list.set_selection_mode(SelectionMode::Single);
    system_sidebar_list.add_css_class("navigation-sidebar");

    let sys_nav_box = GtkBox::new(Orientation::Horizontal, 10);
    sys_nav_box.set_margin_top(10);
    sys_nav_box.set_margin_bottom(10);
    sys_nav_box.set_margin_start(12);
    sys_nav_box.set_margin_end(12);
    sys_nav_box.append(&Image::from_icon_name("emblem-system-symbolic"));
    let sys_nav_lbl = Label::new(Some("Daemon & System"));
    sys_nav_lbl.set_halign(Align::Start);
    sys_nav_box.append(&sys_nav_lbl);
    let nav_system_row = ListBoxRow::new();
    nav_system_row.set_child(Some(&sys_nav_box));
    system_sidebar_list.append(&nav_system_row);
    sidebar_box.append(&system_sidebar_list);

    shell.append(&sidebar_box);
    shell.append(&Separator::new(Orientation::Vertical));

    // Right content stack (no bottom bar)
    let stack = Stack::new();
    stack.set_transition_type(StackTransitionType::Crossfade);
    stack.set_transition_duration(140);
    stack.set_vexpand(true);
    stack.set_hexpand(true);

    // ── Page 1: Layout Profile + Display Arrangement + Selected Monitor ──────
    let page_displays = GtkBox::new(Orientation::Vertical, 14);

    // Layout Name, Apply, Save, Delete & Reset card at the top
    let layout_meta_list = ListBox::new();
    layout_meta_list.set_selection_mode(SelectionMode::None);
    layout_meta_list.add_css_class("boxed-list");

    let layout_ctrl_box = GtkBox::new(Orientation::Horizontal, 8);
    let entry_layout_name = Entry::new();
    entry_layout_name.set_width_chars(16);
    let btn_apply_live = Button::with_label("Apply");
    btn_apply_live.add_css_class("suggested-action");
    btn_apply_live.set_tooltip_text(Some("Activate this layout live on your monitors"));
    let btn_save_layout = Button::with_label("Save");
    btn_save_layout.set_tooltip_text(Some("Save layout profile (Ctrl+S)"));
    let btn_sync_system = Button::with_label("Sync to System");
    btn_sync_system.set_tooltip_text(Some(
        "Copy ~/.config/vmon/config.toml to /etc/vmon/config.toml (requires authentication) and reload vmon-presenter so vmonctl and boot match",
    ));
    let btn_delete_layout = Button::with_label("Delete");
    btn_delete_layout.add_css_class("destructive-action");
    let btn_reset_layout = make_reset_button("Rollback entire layout to last saved state");
    layout_ctrl_box.append(&entry_layout_name);
    layout_ctrl_box.append(&btn_apply_live);
    layout_ctrl_box.append(&btn_save_layout);
    layout_ctrl_box.append(&btn_sync_system);
    layout_ctrl_box.append(&btn_delete_layout);
    layout_meta_list.append(&make_pref_row_with_reset(
        "Layout Profile",
        Some("Activate live, save per-user, sync to /etc/vmon/config.toml, or delete"),
        &layout_ctrl_box,
        &btn_reset_layout,
    ));
    page_displays.append(&layout_meta_list);

    page_displays.append(&make_section_heading("Display Arrangement"));

    let arrangement_card = GtkBox::new(Orientation::Vertical, 0);
    arrangement_card.add_css_class("card");

    let canvas = DrawingArea::new();
    canvas.set_content_height(230);
    canvas.set_hexpand(true);
    arrangement_card.append(&canvas);

    let action_strip = GtkBox::new(Orientation::Horizontal, 8);
    action_strip.set_margin_top(10);
    action_strip.set_margin_bottom(10);
    action_strip.set_margin_start(12);
    action_strip.set_margin_end(12);

    let btn_split_h = Button::with_label("Split Top / Bottom");
    let btn_split_v = Button::with_label("Split Left / Right");
    let btn_add_mon = Button::with_label("Add Monitor");
    let btn_del_mon = Button::with_label("Remove");
    btn_del_mon.add_css_class("destructive-action");

    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);

    action_strip.append(&btn_split_h);
    action_strip.append(&btn_split_v);
    action_strip.append(&spacer);
    action_strip.append(&btn_add_mon);
    action_strip.append(&btn_del_mon);
    arrangement_card.append(&action_strip);
    page_displays.append(&arrangement_card);

    page_displays.append(&make_section_heading("Selected Monitor"));

    let inspector_list = ListBox::new();
    inspector_list.set_selection_mode(SelectionMode::None);
    inspector_list.add_css_class("boxed-list");

    let entry_name = Entry::new();
    entry_name.set_width_chars(18);
    let btn_reset_name = make_reset_button("Rollback monitor name to saved value");
    inspector_list.append(&make_pref_row_with_reset(
        "Name",
        Some("Identifier shown in layouts and vmonctl"),
        &entry_name,
        &btn_reset_name,
    ));

    let pos_box = GtkBox::new(Orientation::Horizontal, 8);
    let spin_x = SpinButton::with_range(0.0, 3440.0, 10.0);
    let spin_y = SpinButton::with_range(0.0, 1440.0, 10.0);
    pos_box.append(&Label::new(Some("X")));
    pos_box.append(&spin_x);
    pos_box.append(&Label::new(Some("Y")));
    pos_box.append(&spin_y);
    let btn_reset_pos = make_reset_button("Rollback X/Y position to saved value");
    inspector_list.append(&make_pref_row_with_reset(
        "Position",
        Some("Top-left offset inside the physical monitor"),
        &pos_box,
        &btn_reset_pos,
    ));

    let size_box = GtkBox::new(Orientation::Horizontal, 8);
    let spin_w = SpinButton::with_range(64.0, 3440.0, 10.0);
    let spin_h = SpinButton::with_range(64.0, 1440.0, 10.0);
    let btn_fill_gaps = Button::with_label("Fill");
    btn_fill_gaps.set_tooltip_text(Some(
        "Expand left/right and top/bottom into available gaps without moving or overlapping other monitors",
    ));
    size_box.append(&spin_w);
    size_box.append(&Label::new(Some("×")));
    size_box.append(&spin_h);
    size_box.append(&btn_fill_gaps);
    let btn_reset_size = make_reset_button("Rollback resolution to saved value");
    inspector_list.append(&make_pref_row_with_reset(
        "Resolution",
        Some("Clamped to physical bounds; trims overlapped neighbors"),
        &size_box,
        &btn_reset_size,
    ));

    let aspect_col = GtkBox::new(Orientation::Vertical, 6);
    aspect_col.set_halign(Align::End);

    let lock_linked = GtkBox::new(Orientation::Horizontal, 0);
    lock_linked.add_css_class("linked");
    lock_linked.set_halign(Align::End);
    let toggle_lock_h = ToggleButton::with_label("Lock Height");
    toggle_lock_h.set_active(true);
    let toggle_lock_w = ToggleButton::with_label("Lock Width");
    toggle_lock_w.set_group(Some(&toggle_lock_h));
    lock_linked.append(&toggle_lock_h);
    lock_linked.append(&toggle_lock_w);
    aspect_col.append(&lock_linked);

    let aspect_pills = GtkBox::new(Orientation::Horizontal, 4);
    aspect_pills.set_halign(Align::End);
    let common_aspects: &[(&str, u32, u32)] = &[
        ("16:9", 16, 9),
        ("16:10", 16, 10),
        ("21:9", 21, 9),
        ("4:3", 4, 3),
        ("3:2", 3, 2),
        ("1:1", 1, 1),
        ("9:16", 9, 16),
    ];
    let mut aspect_buttons: Vec<(Button, u32, u32)> = Vec::new();
    for &(label, aw, ah) in common_aspects {
        let btn = Button::with_label(label);
        btn.add_css_class("pill-btn");
        aspect_pills.append(&btn);
        aspect_buttons.push((btn, aw, ah));
    }
    aspect_col.append(&aspect_pills);
    let btn_reset_aspect = make_reset_button("Rollback position & resolution to saved value");
    inspector_list.append(&make_pref_row_with_reset(
        "Aspect Ratio",
        Some("Resize pane keeping one axis fixed"),
        &aspect_col,
        &btn_reset_aspect,
    ));

    let ratio_box = GtkBox::new(Orientation::Horizontal, 8);
    let ratio_val_lbl = Label::new(Some("50%"));
    ratio_val_lbl.set_width_chars(4);
    let ratio_scale = Scale::with_range(Orientation::Horizontal, 10.0, 90.0, 1.0);
    ratio_scale.set_value(50.0);
    ratio_scale.set_width_request(200);
    ratio_box.append(&ratio_scale);
    ratio_box.append(&ratio_val_lbl);
    let btn_reset_ratio = make_reset_button("Reset split ratio to 50%");
    inspector_list.append(&make_pref_row_with_reset(
        "Split Ratio",
        Some("Proportion used by Split Top/Bottom and Left/Right"),
        &ratio_box,
        &btn_reset_ratio,
    ));

    page_displays.append(&inspector_list);
    stack.add_named(&wrap_in_scroll_page(&page_displays), Some("displays"));

    // ── Page 2: Daemon & System ──────────────────────────────────────────────
    let page_system = GtkBox::new(Orientation::Vertical, 14);

    // Card 1: Safe RAM-Only Test Mode (hidden automatically when permanent installation is active/enabled)
    let test_section_box = GtkBox::new(Orientation::Vertical, 8);
    test_section_box.append(&make_section_heading("Try Safely (RAM-Only Test Mode)"));

    let test_list = ListBox::new();
    test_list.set_selection_mode(SelectionMode::None);
    test_list.add_css_class("boxed-list");

    let test_controls = GtkBox::new(Orientation::Horizontal, 8);
    let btn_test_start = Button::with_label("Start Test Mode");
    btn_test_start.add_css_class("suggested-action");
    let btn_test_stop = Button::with_label("Stop & Restore Native");
    test_controls.append(&btn_test_start);
    test_controls.append(&btn_test_stop);

    let test_title_lbl = Label::new(Some("Non-Persistent Session Test (vmon-presenter-test.service)"));
    test_title_lbl.set_halign(Align::Start);
    test_title_lbl.add_css_class("row-title");
    let test_sub_lbl = Label::new(Some(
        "Isolates your physical monitor only in RAM (/run/udev/rules.d) so rebooting always restores stock settings. Save open work first—this restarts your login manager.",
    ));
    test_sub_lbl.set_halign(Align::Start);
    test_sub_lbl.set_wrap(true);
    test_sub_lbl.add_css_class("dim-label");
    test_sub_lbl.add_css_class("caption");

    let test_row_box = GtkBox::new(Orientation::Horizontal, 12);
    test_row_box.set_margin_top(10);
    test_row_box.set_margin_bottom(10);
    test_row_box.set_margin_start(14);
    test_row_box.set_margin_end(14);
    let test_text_col = GtkBox::new(Orientation::Vertical, 2);
    test_text_col.set_hexpand(true);
    test_text_col.append(&test_title_lbl);
    test_text_col.append(&test_sub_lbl);
    test_controls.set_valign(Align::Center);
    test_row_box.append(&test_text_col);
    test_row_box.append(&test_controls);
    let test_row = ListBoxRow::new();
    test_row.set_activatable(false);
    test_row.set_selectable(false);
    test_row.set_child(Some(&test_row_box));
    test_list.append(&test_row);
    test_section_box.append(&test_list);
    page_system.append(&test_section_box);

    // Card 2: Permanent Service Lifecycle (strictly vmon-presenter.service, never mixed with test mode)
    page_system.append(&make_section_heading("Permanent Service Lifecycle"));

    let svc_list = ListBox::new();
    svc_list.set_selection_mode(SelectionMode::None);
    svc_list.add_css_class("boxed-list");

    let svc_controls = GtkBox::new(Orientation::Horizontal, 0);
    svc_controls.add_css_class("linked");
    let btn_svc_start = Button::with_label("Start");
    let btn_svc_restart = Button::with_label("Restart");
    let btn_svc_stop = Button::with_label("Stop");
    svc_controls.append(&btn_svc_start);
    svc_controls.append(&btn_svc_restart);
    svc_controls.append(&btn_svc_stop);

    let svc_title_lbl = Label::new(Some("vmon-presenter.service"));
    svc_title_lbl.set_halign(Align::Start);
    svc_title_lbl.add_css_class("row-title");
    let svc_sub_lbl = Label::new(Some("Checking permanent service state…"));
    svc_sub_lbl.set_halign(Align::Start);
    svc_sub_lbl.set_wrap(true);
    svc_sub_lbl.add_css_class("dim-label");
    svc_sub_lbl.add_css_class("caption");

    let svc_row_box = GtkBox::new(Orientation::Horizontal, 12);
    svc_row_box.set_margin_top(10);
    svc_row_box.set_margin_bottom(10);
    svc_row_box.set_margin_start(14);
    svc_row_box.set_margin_end(14);
    let svc_text_col = GtkBox::new(Orientation::Vertical, 2);
    svc_text_col.set_hexpand(true);
    svc_text_col.append(&svc_title_lbl);
    svc_text_col.append(&svc_sub_lbl);
    svc_controls.set_valign(Align::Center);
    svc_row_box.append(&svc_text_col);
    svc_row_box.append(&svc_controls);
    let svc_row = ListBoxRow::new();
    svc_row.set_activatable(false);
    svc_row.set_selectable(false);
    svc_row.set_child(Some(&svc_row_box));
    svc_list.append(&svc_row);

    // Boot enable / disable + daemon-reload row (all pure D-Bus + Polkit)
    let boot_controls = GtkBox::new(Orientation::Horizontal, 6);
    let boot_linked = GtkBox::new(Orientation::Horizontal, 0);
    boot_linked.add_css_class("linked");
    let btn_boot_enable = Button::with_label("Enable");
    let btn_boot_disable = Button::with_label("Disable");
    boot_linked.append(&btn_boot_enable);
    boot_linked.append(&btn_boot_disable);
    let btn_daemon_reload = Button::with_label("Daemon Reload");
    boot_controls.append(&boot_linked);
    boot_controls.append(&btn_daemon_reload);

    let boot_sub_lbl = Label::new(Some("Checking boot state…"));
    boot_sub_lbl.set_halign(Align::Start);
    boot_sub_lbl.set_wrap(true);
    boot_sub_lbl.add_css_class("dim-label");
    boot_sub_lbl.add_css_class("caption");
    let boot_row_box = GtkBox::new(Orientation::Horizontal, 12);
    boot_row_box.set_margin_top(10);
    boot_row_box.set_margin_bottom(10);
    boot_row_box.set_margin_start(14);
    boot_row_box.set_margin_end(14);
    let boot_text_col = GtkBox::new(Orientation::Vertical, 2);
    boot_text_col.set_hexpand(true);
    let boot_title_lbl = Label::new(Some("Start on Boot & Systemd"));
    boot_title_lbl.set_halign(Align::Start);
    boot_title_lbl.add_css_class("row-title");
    boot_text_col.append(&boot_title_lbl);
    boot_text_col.append(&boot_sub_lbl);
    boot_controls.set_valign(Align::Center);
    boot_row_box.append(&boot_text_col);
    boot_row_box.append(&boot_controls);
    let boot_row = ListBoxRow::new();
    boot_row.set_activatable(false);
    boot_row.set_selectable(false);
    boot_row.set_child(Some(&boot_row_box));
    svc_list.append(&boot_row);
    page_system.append(&svc_list);

    // Card 3: Permanent installation status rows
    page_system.append(&make_section_heading("Permanent Installation"));

    let install_list = ListBox::new();
    install_list.set_selection_mode(SelectionMode::None);
    install_list.add_css_class("boxed-list");

    let lbl_units_status = Label::new(Some("…"));
    let lbl_udev_status = Label::new(Some("…"));
    let lbl_bins_status = Label::new(Some("…"));
    let lbl_kmod_status = Label::new(Some("…"));
    let cfg_sync_controls = GtkBox::new(Orientation::Horizontal, 8);
    let lbl_cfg_sync_status = Label::new(Some("…"));
    let btn_sys_sync_cfg = Button::with_label("Sync Config");
    btn_sys_sync_cfg.set_tooltip_text(Some(
        "Copy ~/.config/vmon/config.toml to /etc/vmon/config.toml and reload vmon-presenter",
    ));
    cfg_sync_controls.append(&lbl_cfg_sync_status);
    cfg_sync_controls.append(&btn_sys_sync_cfg);

    install_list.append(&make_pref_row(
        "Systemd Units & Emergency Fallback",
        Some("Starts vmon-presenter before login; automatically restores native display if startup fails."),
        &lbl_units_status,
    ));
    install_list.append(&make_pref_row(
        "Udev Seat Isolation Rule",
        Some("Hides the physical KMS node from seat0 so GNOME/KDE/Sway use virtual monitors without DRM conflicts while keeping GPU 3D acceleration."),
        &lbl_udev_status,
    ));
    install_list.append(&make_pref_row(
        "System Binaries & Config",
        Some("Installs vmon-presenter, vmonctl, and vmon-gui into /usr/local/bin and your layout config into /etc/vmon/config.toml."),
        &lbl_bins_status,
    ));
    install_list.append(&make_pref_row(
        "User / System Layout Sync",
        Some("Keeps /etc/vmon/config.toml (used by vmon-presenter at boot) in sync with ~/.config/vmon/config.toml."),
        &cfg_sync_controls,
    ));
    install_list.append(&make_pref_row(
        "Hermes-KMS Kernel Module",
        Some("Virtual DRM/KMS driver that exposes software-defined monitors to any Wayland compositor or Xorg."),
        &lbl_kmod_status,
    ));
    page_system.append(&install_list);

    // Centered primary action bar below the installation checklist
    let install_footer = GtkBox::new(Orientation::Vertical, 8);
    install_footer.set_halign(Align::Center);
    install_footer.set_margin_top(6);

    let install_actions = GtkBox::new(Orientation::Horizontal, 12);
    install_actions.set_halign(Align::Center);
    let btn_install_perm = Button::with_label("Install Permanently");
    btn_install_perm.add_css_class("suggested-action");
    let btn_uninstall_perm = Button::with_label("Uninstall");
    btn_uninstall_perm.add_css_class("destructive-action");
    install_actions.append(&btn_install_perm);
    install_actions.append(&btn_uninstall_perm);

    let install_result_lbl = Label::new(Some(
        "Applies all items above: installs binaries, units, udev rule, enables on boot, and reloads systemd.",
    ));
    install_result_lbl.set_halign(Align::Center);
    install_result_lbl.set_wrap(true);
    install_result_lbl.add_css_class("dim-label");
    install_result_lbl.add_css_class("caption");

    install_footer.append(&install_actions);
    install_footer.append(&install_result_lbl);
    page_system.append(&install_footer);

    // Card 4: GDM-only Login Screen Layout (shown only when a GDM config directory exists)
    let gdm_section_box = GtkBox::new(Orientation::Vertical, 8);
    gdm_section_box.append(&make_section_heading("GDM Login Screen"));

    let gdm_list = ListBox::new();
    gdm_list.set_selection_mode(SelectionMode::None);
    gdm_list.add_css_class("boxed-list");

    let gdm_controls = GtkBox::new(Orientation::Horizontal, 8);
    let btn_gdm_sync = Button::with_label("Sync from GNOME");
    let btn_gdm_clear = Button::with_label("Remove");
    gdm_controls.append(&btn_gdm_sync);
    gdm_controls.append(&btn_gdm_clear);

    let gdm_title_lbl = Label::new(Some("Sync Display Arrangement to GDM"));
    gdm_title_lbl.set_halign(Align::Start);
    gdm_title_lbl.add_css_class("row-title");
    let gdm_sub_lbl = Label::new(Some("Checking GDM configuration…"));
    gdm_sub_lbl.set_halign(Align::Start);
    gdm_sub_lbl.set_wrap(true);
    gdm_sub_lbl.add_css_class("dim-label");
    gdm_sub_lbl.add_css_class("caption");

    let gdm_row_box = GtkBox::new(Orientation::Horizontal, 12);
    gdm_row_box.set_margin_top(10);
    gdm_row_box.set_margin_bottom(10);
    gdm_row_box.set_margin_start(14);
    gdm_row_box.set_margin_end(14);
    let gdm_text_col = GtkBox::new(Orientation::Vertical, 2);
    gdm_text_col.set_hexpand(true);
    gdm_text_col.append(&gdm_title_lbl);
    gdm_text_col.append(&gdm_sub_lbl);
    gdm_controls.set_valign(Align::Center);
    gdm_row_box.append(&gdm_text_col);
    gdm_row_box.append(&gdm_controls);
    let gdm_row = ListBoxRow::new();
    gdm_row.set_activatable(false);
    gdm_row.set_selectable(false);
    gdm_row.set_child(Some(&gdm_row_box));
    gdm_list.append(&gdm_row);
    gdm_section_box.append(&gdm_list);
    page_system.append(&gdm_section_box);

    stack.add_named(&wrap_in_scroll_page(&page_system), Some("system"));

    shell.append(&stack);
    window.set_child(Some(&shell));

    // Populate inspector controls cleanly
    let populate_inspector: Rc<dyn Fn(&AppState)> = {
        let updating_inputs = Rc::clone(&updating_inputs);
        let entry_layout_name = entry_layout_name.clone();
        let entry_name = entry_name.clone();
        let spin_x = spin_x.clone();
        let spin_y = spin_y.clone();
        let spin_w = spin_w.clone();
        let spin_h = spin_h.clone();
        Rc::new(move |st: &AppState| {
            updating_inputs.set(true);
            entry_layout_name.set_text(&st.editing_layout);
            spin_x.set_range(0.0, st.phys_width.saturating_sub(64) as f64);
            spin_y.set_range(0.0, st.phys_height.saturating_sub(64) as f64);
            spin_w.set_range(64.0, st.phys_width.max(64) as f64);
            spin_h.set_range(64.0, st.phys_height.max(64) as f64);
            if let Some(idx) = st.selected_idx {
                if let Some(mon) = st.draft_monitors.get(idx) {
                    entry_name.set_text(&mon.name);
                    spin_x.set_value(mon.x as f64);
                    spin_y.set_value(mon.y as f64);
                    spin_w.set_value(mon.width as f64);
                    spin_h.set_value(mon.height as f64);
                }
            }
            updating_inputs.set(false);
        })
    };

    // Keep Add Monitor / Split buttons synced with the virtual output limit (Hermes-KMS cap: 8).
    let update_output_limit_buttons: Rc<dyn Fn(usize, usize)> = {
        let btn_add_mon = btn_add_mon.clone();
        let btn_split_h = btn_split_h.clone();
        let btn_split_v = btn_split_v.clone();
        Rc::new(move |count: usize, max_outputs: usize| {
            let limit = max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS as usize);
            let can_add = count < limit;
            btn_add_mon.set_sensitive(can_add);
            btn_split_h.set_sensitive(can_add);
            btn_split_v.set_sensitive(can_add);
            let tip = if can_add {
                format!("{count}/{limit} virtual monitors used (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card)")
            } else {
                format!(
                    "Limit reached: {count}/{limit} virtual monitors (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card)"
                )
            };
            btn_add_mon.set_tooltip_text(Some(&tip));
            btn_split_h.set_tooltip_text(Some(&tip));
            btn_split_v.set_tooltip_text(Some(&tip));
        })
    };

    // Full UI sync helper (rebuilds left sidebar layouts list + header + system info)
    let sync_slot: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let sync_ui: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sync_slot_inner = Rc::clone(&sync_slot);
        let rebuilding_sidebar = Rc::clone(&rebuilding_sidebar);
        let populate_inspector = Rc::clone(&populate_inspector);
        let update_output_limit_buttons = Rc::clone(&update_output_limit_buttons);
        let subtitle_lbl = subtitle_lbl.clone();
        let test_section_box = test_section_box.clone();
        let test_title_lbl = test_title_lbl.clone();
        let svc_title_lbl = svc_title_lbl.clone();
        let svc_sub_lbl = svc_sub_lbl.clone();
        let svc_controls = svc_controls.clone();
        let boot_controls = boot_controls.clone();
        let boot_sub_lbl = boot_sub_lbl.clone();
        let lbl_units_status = lbl_units_status.clone();
        let lbl_udev_status = lbl_udev_status.clone();
        let lbl_bins_status = lbl_bins_status.clone();
        let lbl_kmod_status = lbl_kmod_status.clone();
        let lbl_cfg_sync_status = lbl_cfg_sync_status.clone();
        let btn_sync_system = btn_sync_system.clone();
        let btn_sys_sync_cfg = btn_sys_sync_cfg.clone();
        let gdm_section_box = gdm_section_box.clone();
        let gdm_sub_lbl = gdm_sub_lbl.clone();
        let btn_gdm_clear = btn_gdm_clear.clone();
        let layouts_sidebar_list = layouts_sidebar_list.clone();
        let canvas = canvas.clone();
        let sidebar_row_map = Rc::clone(&sidebar_row_map);
        let system_sidebar_list_for_add = system_sidebar_list.clone();
        let stack_for_add = stack.clone();
        let window_for_unmanage = window.clone();

        Rc::new(move || {
            // Snapshot state and release the RefCell borrow before running D-Bus probes
            // or mutating GTK widgets (prevents re-entrant RefCell borrow panics).
            let (subtitle_text, sidebar_groups, phys_gpus, isolated_cards, explicit_cfg_cards, selected_display_id, editing_layout, phys_w, phys_h, selected_mon, draft_count, max_outputs, system_config_synced, daemon_online) = {
                let st = state.borrow();
                let sidebar_groups = st.build_sidebar_groups();
                let phys_gpus = st.physical_gpus.clone();
                let mut isolated_cards: HashSet<String> = HashSet::new();
                let mut explicit_cfg_cards: HashSet<String> = HashSet::new();
                for d in &st.available_displays {
                    if let Some(b) = card_basename(&d.card) {
                        isolated_cards.insert(b.to_string());
                    }
                }
                if let Some(ref cfg) = st.cached_config {
                    for d in &cfg.displays {
                        if let Some(b) = card_basename(&d.card) {
                            isolated_cards.insert(b.to_string());
                            explicit_cfg_cards.insert(b.to_string());
                        }
                    }
                }
                let subtitle_text = if st.last_error.is_some() {
                    "Configuration or daemon issue detected".to_string()
                } else if let Some(item) = st.selected_display_item() {
                    format!(
                        "{} • {}×{} @ {}Hz • Active: {}",
                        item.connector,
                        st.phys_width,
                        st.phys_height,
                        st.phys_refresh_hz,
                        st.active_layout
                    )
                } else if let Some(ref ds) = st.daemon_status {
                    format!(
                        "{} • {}×{} @ {}Hz • Active: {}",
                        ds.physical_connector,
                        ds.physical_width,
                        ds.physical_height,
                        ds.physical_refresh_hz,
                        ds.active_layout
                    )
                } else {
                    "Daemon offline (draft mode)".to_string()
                };
                let daemon_online = st.daemon_status.is_some();
                let selected_mon = st
                    .selected_idx
                    .and_then(|idx| st.draft_monitors.get(idx).cloned());
                (
                    subtitle_text,
                    sidebar_groups,
                    phys_gpus,
                    isolated_cards,
                    explicit_cfg_cards,
                    st.selected_display_id.clone(),
                    st.editing_layout.clone(),
                    st.phys_width,
                    st.phys_height,
                    selected_mon,
                    st.draft_monitors.len(),
                    st.max_outputs,
                    st.system_config_synced,
                    daemon_online,
                )
            };

            subtitle_lbl.set_text(&subtitle_text);
            // Keep HeaderBar strictly single-line; expose full refresh error as tooltip.
            let refresh_err_to_show = {
                let st = state.borrow();
                st.last_error.clone()
            };
            if let Some(err_text) = refresh_err_to_show {
                subtitle_lbl.set_tooltip_text(Some(&err_text));
            } else {
                subtitle_lbl.set_tooltip_text(None);
            }

            let inst = systemd::InstallationStatus::probe();
            let active_svc = systemd::query_presenter_service().ok();
            let perm_running = active_svc
                .as_ref()
                .map(|s| s.unit_name == systemd::PROD_UNIT && s.active_state == "active")
                .unwrap_or(false);
            let test_running = active_svc
                .as_ref()
                .map(|s| s.unit_name == systemd::TEST_UNIT && s.active_state == "active")
                .unwrap_or(false);
            let perm_enabled = inst.unit_file_state == "enabled";

            // Only show the Try Safely section when permanent mode is NOT running or enabled.
            test_section_box.set_visible(!perm_running && !perm_enabled);
            test_title_lbl.set_text(if test_running {
                "Non-Persistent Session Test — Active (RAM-only)"
            } else {
                "Non-Persistent Session Test — Inactive"
            });

            // Service Lifecycle strictly reflects the permanent `vmon-presenter.service`.
            svc_title_lbl.set_text(systemd::PROD_UNIT);
            svc_controls.set_sensitive(inst.units_installed);
            boot_controls.set_sensitive(inst.units_installed);
            if !inst.units_installed {
                svc_sub_lbl.set_text(
                    "Not installed yet. Use 'Install Permanently' below after testing.",
                );
            } else if perm_running {
                svc_sub_lbl.set_text(&format!(
                    "Active (running) • System config: {}",
                    systemd::SYSTEM_CONFIG_PATH
                ));
            } else {
                svc_sub_lbl.set_text(&format!(
                    "Installed (inactive) • System config: {}",
                    systemd::SYSTEM_CONFIG_PATH
                ));
            }

            boot_sub_lbl.set_text(&format!("Boot state: {}", inst.unit_file_state));
            lbl_units_status.set_text(if inst.units_installed {
                "Installed"
            } else {
                "Not installed"
            });
            lbl_udev_status.set_text(if inst.udev_permanent {
                "Installed"
            } else if inst.udev_ram_only {
                "RAM-only (test)"
            } else {
                "Not installed"
            });
            lbl_bins_status.set_text(
                if inst.binaries_installed && inst.system_config_installed {
                    "Installed"
                } else if inst.binaries_installed {
                    "Binaries only"
                } else {
                    "Not installed"
                },
            );
            let user_cfg_exists = VmonConfig::user_config_path()
                .map(|p| p.exists())
                .unwrap_or(false);
            let show_sync_btn = !systemd::is_root() && user_cfg_exists;
            btn_sync_system.set_visible(show_sync_btn);
            btn_sync_system.set_sensitive(show_sync_btn && !system_config_synced);
            if show_sync_btn && !system_config_synced {
                btn_sync_system.add_css_class("suggested-action");
            } else {
                btn_sync_system.remove_css_class("suggested-action");
            }
            lbl_cfg_sync_status.set_text(if systemd::is_root() || !user_cfg_exists {
                "Using system config"
            } else if system_config_synced {
                "Synced"
            } else {
                "Out of sync"
            });
            btn_sys_sync_cfg.set_visible(show_sync_btn);
            btn_sys_sync_cfg.set_sensitive(show_sync_btn && !system_config_synced);
            let _ = daemon_online;

            lbl_kmod_status.set_text(
                if inst.hermes_module_installed && inst.hermes_module_loaded {
                    "Installed (DKMS) & Loaded"
                } else if inst.hermes_module_installed {
                    "Installed (DKMS)"
                } else if inst.hermes_module_loaded {
                    "Loaded in RAM only (not persistent)"
                } else {
                    "Not installed"
                },
            );

            let gdm = systemd::gdm_monitors_status();
            gdm_section_box.set_visible(gdm.available);
            if gdm.available {
                let target = gdm
                    .target_path
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                btn_gdm_clear.set_sensitive(gdm.synced);
                if gdm.synced {
                    gdm_sub_lbl.set_text(&format!(
                        "Synced ({target}). Affects GDM login screen only; other users and desktops are unaffected."
                    ));
                } else {
                    gdm_sub_lbl.set_text(&format!(
                        "Not synced. Copies ~/.config/monitors.xml to {target} so monitor order matches on first boot (GDM only)."
                    ));
                }
            }

            // Rebuild GPU -> connector -> layouts tree in left sidebar
            rebuilding_sidebar.set(true);
            while let Some(child) = layouts_sidebar_list.first_child() {
                layouts_sidebar_list.remove(&child);
            }
            sidebar_row_map.borrow_mut().clear();

            let mut selected_row: Option<ListBoxRow> = None;
            let mut row_counter = 0usize;
            let mut rendered_group_ids: HashSet<String> = HashSet::new();

            // Helper: append one connector group (header + mode toggle + layout rows)
            let mut render_connector_group =
                |group: &SidebarGroup, indent_px: i32, rendered: &mut HashSet<String>| {
                    let disp = &group.display;
                    rendered.insert(disp.id.clone());

                let hdr_box = GtkBox::new(Orientation::Horizontal, 4);
                hdr_box.set_margin_top(6);
                hdr_box.set_margin_bottom(3);
                hdr_box.set_margin_start(indent_px);
                hdr_box.set_margin_end(8);
                hdr_box.add_css_class("sidebar-group-header");

                let hdr_text = GtkBox::new(Orientation::Vertical, 2);
                hdr_text.set_hexpand(true);

                let title_row = GtkBox::new(Orientation::Horizontal, 5);
                let conn_lbl = Label::new(Some(&disp.connector));
                conn_lbl.set_halign(Align::Start);
                conn_lbl.add_css_class("sidebar-heading");
                title_row.append(&conn_lbl);

                if disp.width > 0 && disp.height > 0 && disp.refresh_hz > 0 {
                    let meta_lbl = Label::new(Some(&format!(
                        "{}×{}@{}Hz",
                        disp.width, disp.height, disp.refresh_hz
                    )));
                    meta_lbl.set_halign(Align::Start);
                    meta_lbl.add_css_class("dim-label");
                    meta_lbl.add_css_class("caption");
                    title_row.append(&meta_lbl);
                }
                if disp.cpu_fallback_active {
                    let fb = Label::new(Some("CPU"));
                    fb.add_css_class("unsynced-pill");
                    fb.set_tooltip_text(Some("Mixed-vendor multi-GPU linear RAM-copy fallback active"));
                    title_row.append(&fb);
                }
                hdr_text.append(&title_row);

                // Clear mode toggle button: Split <-> Passthrough (1:1)
                let mode_row = GtkBox::new(Orientation::Horizontal, 6);
                let toggle_btn = if disp.passthrough {
                    let b = Button::with_label("Passthrough (1:1)");
                    b.add_css_class("pill-btn");
                    b.set_tooltip_text(Some(
                        "Single full-screen virtual monitor matching native resolution/Hz (so another screen on the same GPU stays on). Click to enable splitting.",
                    ));
                    b
                } else {
                    let b = Button::with_label("Split");
                    b.add_css_class("pill-btn");
                    b.add_css_class("suggested-action");
                    b.set_tooltip_text(Some(
                        "Active connector for virtual monitors. Click to switch to 1:1 passthrough (single full-screen display).",
                    ));
                    b
                };
                toggle_btn.set_halign(Align::Start);
                {
                    let card_p = disp.card.clone();
                    let conn_n = disp.connector.clone();
                    let target_pt = !disp.passthrough;
                    let st_t = Rc::clone(&state);
                    let sync_t = Rc::clone(&sync_slot_inner);
                    let win_t = window_for_unmanage.clone();
                    let sub_t = subtitle_lbl.clone();
                    toggle_btn.connect_clicked(move |_| {
                        let res = st_t.borrow_mut().set_connector_mode(&card_p, &conn_n, target_pt);
                        if let Some(f) = sync_t.borrow().as_ref().cloned() {
                            f();
                        }
                        match res {
                            Ok(msg) => sub_t.set_text(&msg),
                            Err(e) => show_error_dialog(&win_t, "Mode Switch Failed", &e),
                        }
                    });
                }
                mode_row.append(&toggle_btn);
                hdr_text.append(&mode_row);
                hdr_box.append(&hdr_text);

                if !disp.passthrough {
                    let btn_add = Button::from_icon_name("list-add-symbolic");
                    btn_add.add_css_class("flat");
                    btn_add.set_valign(Align::Center);
                    btn_add.set_tooltip_text(Some(&format!(
                        "Create new layout for {}",
                        disp.connector
                    )));
                    let disp_id = disp.id.clone();
                    let st_add = Rc::clone(&state);
                    let sync_add = Rc::clone(&sync_slot_inner);
                    let sys_list = system_sidebar_list_for_add.clone();
                    let stack_ref = stack_for_add.clone();
                    btn_add.connect_clicked(move |_| {
                        {
                            let mut st = st_add.borrow_mut();
                            if st.selected_display_id.as_deref() != Some(disp_id.as_str()) {
                                st.selected_display_id = Some(disp_id.clone());
                                st.dirty = false;
                                st.draft_monitors.clear();
                                st.selected_idx = None;
                                st.refresh_from_daemon();
                            }
                            let new_name = st.next_new_layout_name();
                            let single_mon = VirtualMonitorRect {
                                name: "main".to_string(),
                                x: 0,
                                y: 0,
                                width: st.phys_width,
                                height: st.phys_height,
                                refresh_hz: 0,
                            };
                            let prof = LayoutProfile {
                                description: "Custom layout".to_string(),
                                monitors: vec![single_mon.clone()],
                            };
                            st.preset_profiles.insert(new_name.clone(), prof);
                            st.layout_order.push(new_name.clone());
                            st.editing_layout = new_name;
                            st.draft_monitors = vec![single_mon];
                            st.selected_idx = Some(0);
                            st.dirty = true;
                        }
                        sys_list.unselect_all();
                        stack_ref.set_visible_child_name("displays");
                        if let Some(f) = sync_add.borrow().as_ref().cloned() {
                            f();
                        }
                    });
                    hdr_box.append(&btn_add);
                }

                let hdr_row = ListBoxRow::new();
                hdr_row.set_selectable(false);
                hdr_row.set_activatable(false);
                hdr_row.set_child(Some(&hdr_box));
                layouts_sidebar_list.append(&hdr_row);

                // Layout rows strictly under this connector
                let can_reorder = group.layouts.len() > 1;
                for (name, mon_count, is_active, sync_tag) in &group.layouts {
                    let row_box = GtkBox::new(Orientation::Horizontal, 6);
                    row_box.set_margin_top(6);
                    row_box.set_margin_bottom(6);
                    row_box.set_margin_start(if can_reorder {
                        indent_px + 4
                    } else {
                        indent_px + 26
                    });
                    row_box.set_margin_end(10);

                    if can_reorder {
                        let drag_handle = Image::from_icon_name("list-drag-handle-symbolic");
                        drag_handle.add_css_class("drag-handle");
                        drag_handle.set_valign(Align::Center);
                        drag_handle.set_cursor_from_name(Some("grab"));
                        drag_handle.set_tooltip_text(Some("Drag to reorder layout"));
                        row_box.append(&drag_handle);
                    }

                    row_box.append(&Image::from_icon_name("video-display-symbolic"));

                    let text_col = GtkBox::new(Orientation::Vertical, 1);
                    text_col.set_hexpand(true);
                    text_col.set_margin_start(2);
                    let name_lbl = Label::new(Some(name));
                    name_lbl.set_halign(Align::Start);
                    name_lbl.add_css_class("row-title");
                    let count_lbl = Label::new(Some(&format!(
                        "{mon_count} monitor{}",
                        if *mon_count == 1 { "" } else { "s" }
                    )));
                    count_lbl.set_halign(Align::Start);
                    count_lbl.add_css_class("dim-label");
                    count_lbl.add_css_class("caption");
                    text_col.append(&name_lbl);
                    text_col.append(&count_lbl);
                    row_box.append(&text_col);

                    if let Some(tag) = sync_tag {
                        let badge = Label::new(Some(tag));
                        badge.add_css_class(if *tag == "System" {
                            "system-pill"
                        } else {
                            "unsynced-pill"
                        });
                        badge.set_valign(Align::Center);
                        row_box.append(&badge);
                    }

                    if *is_active {
                        let badge = Label::new(Some("Active"));
                        badge.add_css_class("active-pill");
                        badge.set_valign(Align::Center);
                        row_box.append(&badge);
                    }

                    let row_key = format!("lrow-{row_counter}");
                    row_counter += 1;
                    sidebar_row_map
                        .borrow_mut()
                        .insert(row_key.clone(), (disp.id.clone(), name.clone()));

                    let row = ListBoxRow::new();
                    row.set_widget_name(&row_key);
                    row.set_child(Some(&row_box));

                    if can_reorder {
                        let drag_src = DragSource::new();
                        drag_src.set_actions(DragAction::MOVE);
                        let drag_payload = format!("{}\x1f{}", disp.id, name);
                        drag_src.connect_prepare(move |_src, _x, _y| {
                            Some(ContentProvider::for_value(&drag_payload.to_value()))
                        });
                        let row_for_begin = row.clone();
                        drag_src.connect_drag_begin(move |_src, _drag| {
                            row_for_begin.add_css_class("dragging-row");
                        });
                        let row_for_end = row.clone();
                        drag_src.connect_drag_end(move |_src, _drag, _delete| {
                            row_for_end.remove_css_class("dragging-row");
                        });
                        row.add_controller(drag_src);

                        let drop_tgt = DropTarget::new(glib::Type::STRING, DragAction::MOVE);
                        drop_tgt.set_preload(true);
                        let check_same_disp = {
                            let target_disp = disp.id.clone();
                            move |tgt: &DropTarget| -> Option<bool> {
                                tgt.value()
                                    .and_then(|v| v.get::<String>().ok())
                                    .and_then(|p| p.split_once('\x1f').map(|(d, _)| d == target_disp))
                            }
                        };
                        let check_enter = check_same_disp.clone();
                        let row_for_enter = row.clone();
                        drop_tgt.connect_enter(move |tgt, _x, _y| {
                            match check_enter(tgt) {
                                Some(true) => {
                                    row_for_enter.add_css_class("drop-target-row");
                                    DragAction::MOVE
                                }
                                Some(false) => {
                                    row_for_enter.remove_css_class("drop-target-row");
                                    DragAction::empty()
                                }
                                None => DragAction::MOVE,
                            }
                        });
                        let check_motion = check_same_disp;
                        let row_for_motion = row.clone();
                        drop_tgt.connect_motion(move |tgt, _x, _y| {
                            match check_motion(tgt) {
                                Some(true) => {
                                    row_for_motion.add_css_class("drop-target-row");
                                    DragAction::MOVE
                                }
                                Some(false) => {
                                    row_for_motion.remove_css_class("drop-target-row");
                                    DragAction::empty()
                                }
                                None => DragAction::MOVE,
                            }
                        });
                        let row_for_leave = row.clone();
                        drop_tgt.connect_leave(move |_tgt| {
                            row_for_leave.remove_css_class("drop-target-row");
                        });
                        let target_disp = disp.id.clone();
                        let target_name = name.clone();
                        let st_drop = Rc::clone(&state);
                        let sync_drop = Rc::clone(&sync_slot_inner);
                        let win_drop = window_for_unmanage.clone();
                        let row_for_drop = row.clone();
                        drop_tgt.connect_drop(move |_tgt, val, _x, _y| {
                            row_for_drop.remove_css_class("drop-target-row");
                            if let Ok(payload) = val.get::<String>() {
                                if let Some((from_disp, from_name)) = payload.split_once('\x1f') {
                                    if from_disp != target_disp {
                                        return false;
                                    }
                                    let res = {
                                        let mut st = st_drop.borrow_mut();
                                        if st.selected_display_id.as_deref() != Some(from_disp) {
                                            st.selected_display_id = Some(from_disp.to_string());
                                            st.dirty = false;
                                            st.draft_monitors.clear();
                                            st.selected_idx = None;
                                            st.refresh_from_daemon();
                                        }
                                        st.reorder_layout(from_name, &target_name)
                                    };
                                    match res {
                                        Ok(true) => {
                                            if let Some(f) = sync_drop.borrow().as_ref().cloned() {
                                                f();
                                            }
                                            return true;
                                        }
                                        Ok(false) => {}
                                        Err(e) => {
                                            show_error_dialog(&win_drop, "Reorder Failed", &e);
                                        }
                                    }
                                }
                            }
                            false
                        });
                        row.add_controller(drop_tgt);
                    }

                    layouts_sidebar_list.append(&row);

                    if selected_display_id.as_deref() == Some(disp.id.as_str())
                        && *name == editing_layout
                    {
                        selected_row = Some(row);
                    }
                }
            };

            if phys_gpus.is_empty() {
                for group in &sidebar_groups {
                    render_connector_group(group, 12, &mut rendered_group_ids);
                }
            } else {
                for (gpu_idx, gpu) in phys_gpus.iter().enumerate() {
                    let is_isolated = isolated_cards.contains(&gpu.card_name);

                    // Top-level GPU card header: model name prominent, cardX secondary, toggle Switch
                    let gpu_col = GtkBox::new(Orientation::Vertical, 1);
                    gpu_col.set_margin_top(if gpu_idx == 0 { 10 } else { 14 });
                    gpu_col.set_margin_bottom(4);
                    gpu_col.set_margin_start(12);
                    gpu_col.set_margin_end(10);

                    let gpu_top = GtkBox::new(Orientation::Horizontal, 8);
                    let gpu_model_lbl = Label::new(Some(&gpu.label));
                    gpu_model_lbl.set_halign(Align::Start);
                    gpu_model_lbl.set_hexpand(true);
                    gpu_model_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                    gpu_model_lbl.set_tooltip_text(Some(&gpu.label));
                    gpu_model_lbl.add_css_class("gpu-heading");
                    gpu_top.append(&gpu_model_lbl);

                    let gpu_switch = Switch::new();
                    gpu_switch.set_active(is_isolated);
                    gpu_switch.set_valign(Align::Center);
                    gpu_switch.set_tooltip_text(Some(if is_isolated {
                        "Managed by vmon — turn off to return this GPU to your desktop compositor"
                    } else {
                        "Unmanaged (native desktop) — turn on to manage this GPU with vmon"
                    }));
                    {
                        let cname = gpu.card_name.clone();
                        let cpath = gpu.card_path.clone();
                        let clabel = gpu.label.clone();
                        let first_conn = gpu
                            .connectors
                            .iter()
                            .find(|c| c.connected)
                            .map(|c| c.name.clone());
                        let in_cfg = explicit_cfg_cards.contains(&gpu.card_name);
                        let is_last_card = !in_cfg || explicit_cfg_cards.len() <= 1;
                        let win = window_for_unmanage.clone();
                        let st_s = Rc::clone(&state);
                        let sync_s = Rc::clone(&sync_slot_inner);
                        let win_s = window_for_unmanage.clone();
                        let sub_s = subtitle_lbl.clone();
                        let sys_list = system_sidebar_list_for_add.clone();
                        let stack_ref = stack_for_add.clone();

                        gpu_switch.connect_state_set(move |sw, want_managed| {
                            if want_managed == is_isolated {
                                return glib::Propagation::Proceed;
                            }
                            if want_managed {
                                let Some(ref conn_name) = first_conn else {
                                    sw.set_active(false);
                                    show_error_dialog(
                                        &win_s,
                                        &format!("Cannot Manage {cname}"),
                                        &format!(
                                            "No monitor is connected to {cname} — plug one in first to manage it."
                                        ),
                                    );
                                    return glib::Propagation::Stop;
                                };
                                let res = st_s
                                    .borrow_mut()
                                    .set_connector_mode(&cpath, conn_name, false);
                                if let Some(f) = sync_s.borrow().as_ref().cloned() {
                                    f();
                                }
                                match res {
                                    Ok(msg) => sub_s.set_text(&msg),
                                    Err(e) => show_error_dialog(
                                        &win_s,
                                        &format!("Failed to Manage {cname}"),
                                        &e,
                                    ),
                                }
                                glib::Propagation::Stop
                            } else if is_last_card {
                                sw.set_active(true);
                                let sys_list_i = sys_list.clone();
                                let stack_i = stack_ref.clone();
                                show_last_gpu_dialog(&win, &cname, move || {
                                    let _ = sys_list_i.first_child().map(|_| {
                                        if let Some(row) = sys_list_i.row_at_index(0) {
                                            sys_list_i.select_row(Some(&row));
                                        }
                                    });
                                    stack_i.set_visible_child_name("system");
                                });
                                glib::Propagation::Stop
                            } else {
                                sw.set_active(true);
                                let cname_i = cname.clone();
                                let st_i = Rc::clone(&st_s);
                                let sync_i = Rc::clone(&sync_s);
                                let sub_i = sub_s.clone();
                                let win_i = win_s.clone();
                                confirm_unmanage_gpu(&win, &cname, &clabel, move || {
                                    let res = st_i.borrow_mut().unmanage_gpu(&cname_i);
                                    if let Some(f) = sync_i.borrow().as_ref().cloned() {
                                        f();
                                    }
                                    match res {
                                        Ok(msg) => sub_i.set_text(&msg),
                                        Err(e) => show_error_dialog(
                                            &win_i,
                                            &format!("Unmanage {cname_i} Failed"),
                                            &e,
                                        ),
                                    }
                                });
                                glib::Propagation::Stop
                            }
                        });
                    }
                    gpu_top.append(&gpu_switch);
                    gpu_col.append(&gpu_top);

                    let gpu_card_lbl = Label::new(Some(&gpu.card_name));
                    gpu_card_lbl.set_halign(Align::Start);
                    gpu_card_lbl.add_css_class("caption");
                    gpu_card_lbl.add_css_class("dim-label");
                    gpu_col.append(&gpu_card_lbl);

                    let gpu_row = ListBoxRow::new();
                    gpu_row.set_selectable(false);
                    gpu_row.set_activatable(false);
                    if gpu_idx > 0 {
                        gpu_row.add_css_class("gpu-section-sep");
                    }
                    gpu_row.set_child(Some(&gpu_col));
                    layouts_sidebar_list.append(&gpu_row);

                    let mut disconnected_names = Vec::new();
                    for conn in &gpu.connectors {
                        if !conn.connected {
                            disconnected_names.push(conn.name.as_str());
                            continue;
                        }
                        if let Some(group) = sidebar_groups.iter().find(|g| {
                            card_basename(&g.display.card) == Some(gpu.card_name.as_str())
                                && g.display.connector == conn.name
                        }) {
                            render_connector_group(group, 14, &mut rendered_group_ids);
                        } else {
                            // Connected monitor on an unisolated (Native) GPU — let user opt it in!
                            let nbox = GtkBox::new(Orientation::Horizontal, 6);
                            nbox.set_margin_top(5);
                            nbox.set_margin_bottom(5);
                            nbox.set_margin_start(14);
                            nbox.set_margin_end(8);

                            let clbl = Label::new(Some(&conn.name));
                            clbl.set_halign(Align::Start);
                            clbl.set_hexpand(true);
                            clbl.add_css_class("row-title");
                            nbox.append(&clbl);

                            let npill = Label::new(Some("Unmanaged"));
                            npill.add_css_class("system-pill");
                            npill.set_tooltip_text(Some(
                                "Driven directly by your desktop compositor (not managed by vmon)",
                            ));
                            nbox.append(&npill);

                            let use_btn = Button::with_label("Split");
                            use_btn.add_css_class("pill-btn");
                            use_btn.set_tooltip_text(Some(&format!(
                                "Manage {} and use {} for virtual monitors",
                                gpu.card_name, conn.name
                            )));
                            let card_p = gpu.card_path.clone();
                            let conn_n = conn.name.clone();
                            let st_n = Rc::clone(&state);
                            let sync_n = Rc::clone(&sync_slot_inner);
                            let sub_n = subtitle_lbl.clone();
                            use_btn.connect_clicked(move |_| {
                                let res = st_n.borrow_mut().set_connector_mode(&card_p, &conn_n, false);
                                if let Some(f) = sync_n.borrow().as_ref().cloned() {
                                    f();
                                }
                                match res {
                                    Ok(msg) => sub_n.set_text(&msg),
                                    Err(e) => sub_n.set_text(&format!("Failed: {e}")),
                                }
                            });
                            nbox.append(&use_btn);

                            let nrow = ListBoxRow::new();
                            nrow.set_selectable(false);
                            nrow.set_activatable(false);
                            nrow.set_child(Some(&nbox));
                            layouts_sidebar_list.append(&nrow);
                        }
                    }

                    if !disconnected_names.is_empty() {
                        let dbox = GtkBox::new(Orientation::Horizontal, 0);
                        dbox.set_margin_top(2);
                        dbox.set_margin_bottom(4);
                        dbox.set_margin_start(14);
                        dbox.set_margin_end(10);
                        let dlbl = Label::new(Some(&format!(
                            "{} disconnected",
                            disconnected_names.join(", ")
                        )));
                        dlbl.set_halign(Align::Start);
                        dlbl.set_wrap(true);
                        dlbl.add_css_class("dim-label");
                        dlbl.add_css_class("caption");
                        dbox.append(&dlbl);
                        let drow = ListBoxRow::new();
                        drow.set_selectable(false);
                        drow.set_activatable(false);
                        drow.set_child(Some(&dbox));
                        layouts_sidebar_list.append(&drow);
                    }
                }

                // Append any configured display group that wasn't matched to a sysfs GPU (e.g. "auto" offline)
                for group in &sidebar_groups {
                    if !rendered_group_ids.contains(&group.display.id) {
                        render_connector_group(group, 14, &mut rendered_group_ids);
                    }
                }
            }
            if let Some(row) = selected_row {
                layouts_sidebar_list.select_row(Some(&row));
            }
            rebuilding_sidebar.set(false);

            // Populate inspector from the detached snapshot without holding any state borrow.
            let mut snap_state = AppState {
                client: VmonClient::default(),
                config_path: PathBuf::new(),
                selected_display_id: None,
                available_displays: Vec::new(),
                physical_gpus: Vec::new(),
                cached_config: None,
                all_daemon_layouts: BTreeMap::new(),
                phys_width: phys_w,
                phys_height: phys_h,
                phys_refresh_hz: 0,
                max_outputs: 0,
                active_layout: String::new(),
                editing_layout,
                daemon_status: None,
                preset_profiles: BTreeMap::new(),
                saved_profiles: BTreeMap::new(),
                daemon_layouts: BTreeMap::new(),
                system_config_synced: true,
                layout_order: Vec::new(),
                draft_monitors: selected_mon.into_iter().collect(),
                selected_idx: Some(0),
                dirty: false,
                last_error: None,
            };
            if snap_state.draft_monitors.is_empty() {
                snap_state.selected_idx = None;
            }
            populate_inspector(&snap_state);
            update_output_limit_buttons(draft_count, max_outputs);
            canvas.queue_draw();
        })
    };
    *sync_slot.borrow_mut() = Some(Rc::clone(&sync_ui));

    // Sidebar: selecting a layout (under any display group) switches to that display & layout
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let rebuilding_sidebar = Rc::clone(&rebuilding_sidebar);
        let populate_inspector = Rc::clone(&populate_inspector);
        let update_output_limit_buttons = Rc::clone(&update_output_limit_buttons);
        let system_sidebar_list = system_sidebar_list.clone();
        let stack = stack.clone();
        let canvas = canvas.clone();
        let sidebar_row_map = Rc::clone(&sidebar_row_map);
        layouts_sidebar_list.connect_row_selected(move |_list, maybe_row| {
            if rebuilding_sidebar.get() {
                return;
            }
            let Some(row) = maybe_row else {
                return;
            };
            let key = row.widget_name().to_string();
            let Some((disp_id, name)) = sidebar_row_map.borrow().get(&key).cloned() else {
                return;
            };
            system_sidebar_list.unselect_all();
            let switched_display = {
                let mut st = state.borrow_mut();
                let different_display = st.selected_display_id.as_deref() != Some(disp_id.as_str());
                if different_display {
                    st.selected_display_id = Some(disp_id);
                    st.dirty = false;
                    st.draft_monitors.clear();
                    st.selected_idx = None;
                    st.refresh_from_daemon();
                }
                if let Some(prof) = st.preset_profiles.get(&name).cloned() {
                    st.editing_layout = name;
                    st.draft_monitors = prof.monitors;
                    st.selected_idx = if st.draft_monitors.is_empty() {
                        None
                    } else {
                        Some(0)
                    };
                    st.dirty = st
                        .saved_profiles
                        .get(&st.editing_layout)
                        .map(|saved| saved.monitors != st.draft_monitors)
                        .unwrap_or(true);
                    if !different_display {
                        populate_inspector(&st);
                        update_output_limit_buttons(st.draft_monitors.len(), st.max_outputs);
                        canvas.queue_draw();
                    }
                }
                different_display
            };
            stack.set_visible_child_name("displays");
            if switched_display {
                sync_ui();
            }
        });
    }

    // Sidebar: selecting "Daemon & System" switches right pane to system settings
    {
        let layouts_sidebar_list = layouts_sidebar_list.clone();
        let rebuilding_sidebar = Rc::clone(&rebuilding_sidebar);
        let stack = stack.clone();
        system_sidebar_list.connect_row_selected(move |_list, maybe_row| {
            if rebuilding_sidebar.get() || maybe_row.is_none() {
                return;
            }
            rebuilding_sidebar.set(true);
            layouts_sidebar_list.unselect_all();
            rebuilding_sidebar.set(false);
            stack.set_visible_child_name("system");
        });
    }

    // Live-commit helper when user edits monitor Name / X / Y / Width / Height
    let commit_inspector_edit: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let updating_inputs = Rc::clone(&updating_inputs);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        let entry_name = entry_name.clone();
        let spin_x = spin_x.clone();
        let spin_y = spin_y.clone();
        let spin_w = spin_w.clone();
        let spin_h = spin_h.clone();
        Rc::new(move || {
            if updating_inputs.get() {
                return;
            }
            let mut st = state.borrow_mut();
            let Some(idx) = st.selected_idx else {
                return;
            };
            let (pw, ph) = (st.phys_width, st.phys_height);
            if let Some(mon) = st.draft_monitors.get_mut(idx) {
                mon.name = entry_name.text().trim().to_string();
                mon.x = spin_x.value() as u32;
                mon.y = spin_y.value() as u32;
                mon.width = spin_w.value() as u32;
                mon.height = spin_h.value() as u32;
                clamp_to_physical(mon, pw, ph);
            }
            // Trim exact overlapped pixels from any neighbor pane this monitor ate into.
            resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
            let editing = st.editing_layout.clone();
            let mons = st.draft_monitors.clone();
            if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                prof.monitors = mons;
            }
            st.dirty = true;
            populate_inspector(&st);
            canvas_ref.queue_draw();
        })
    };

    // Per-row rollback reset handlers
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        btn_reset_layout.connect_clicked(move |_| {
            {
                let mut st = state.borrow_mut();
                let editing = st.editing_layout.clone();
                if let Some(saved) = st.saved_profiles.get(&editing).cloned() {
                    st.draft_monitors = saved.monitors.clone();
                    st.preset_profiles.insert(editing, saved);
                    st.selected_idx = if st.draft_monitors.is_empty() {
                        None
                    } else {
                        Some(0)
                    };
                    st.dirty = false;
                }
            }
            sync_ui();
        });
    }
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        btn_reset_name.connect_clicked(move |_| {
            let mut st = state.borrow_mut();
            let editing = st.editing_layout.clone();
            let Some(idx) = st.selected_idx else { return };
            let saved_name = st
                .saved_profiles
                .get(&editing)
                .and_then(|p| p.monitors.get(idx))
                .map(|m| m.name.clone());
            if let Some(name) = saved_name {
                if let Some(mon) = st.draft_monitors.get_mut(idx) {
                    mon.name = name;
                }
                let mons = st.draft_monitors.clone();
                if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                    prof.monitors = mons;
                }
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        btn_reset_pos.connect_clicked(move |_| {
            let mut st = state.borrow_mut();
            let editing = st.editing_layout.clone();
            let Some(idx) = st.selected_idx else { return };
            let saved_xy = st
                .saved_profiles
                .get(&editing)
                .and_then(|p| p.monitors.get(idx))
                .map(|m| (m.x, m.y));
            if let Some((x, y)) = saved_xy {
                let (pw, ph) = (st.phys_width, st.phys_height);
                if let Some(mon) = st.draft_monitors.get_mut(idx) {
                    mon.x = x;
                    mon.y = y;
                }
                resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
                let mons = st.draft_monitors.clone();
                if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                    prof.monitors = mons;
                }
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        btn_reset_size.connect_clicked(move |_| {
            let mut st = state.borrow_mut();
            let editing = st.editing_layout.clone();
            let Some(idx) = st.selected_idx else { return };
            let saved_wh = st
                .saved_profiles
                .get(&editing)
                .and_then(|p| p.monitors.get(idx))
                .map(|m| (m.width, m.height));
            if let Some((w, h)) = saved_wh {
                let (pw, ph) = (st.phys_width, st.phys_height);
                if let Some(mon) = st.draft_monitors.get_mut(idx) {
                    mon.width = w;
                    mon.height = h;
                }
                resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
                let mons = st.draft_monitors.clone();
                if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                    prof.monitors = mons;
                }
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        btn_reset_aspect.connect_clicked(move |_| {
            let mut st = state.borrow_mut();
            let editing = st.editing_layout.clone();
            let Some(idx) = st.selected_idx else { return };
            let saved_rect = st
                .saved_profiles
                .get(&editing)
                .and_then(|p| p.monitors.get(idx))
                .cloned();
            if let Some(saved) = saved_rect {
                let (pw, ph) = (st.phys_width, st.phys_height);
                if let Some(mon) = st.draft_monitors.get_mut(idx) {
                    mon.x = saved.x;
                    mon.y = saved.y;
                    mon.width = saved.width;
                    mon.height = saved.height;
                }
                resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
                let mons = st.draft_monitors.clone();
                if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                    prof.monitors = mons;
                }
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
    }
    {
        let ratio_scale = ratio_scale.clone();
        btn_reset_ratio.connect_clicked(move |_| {
            ratio_scale.set_value(50.0);
        });
    }

    // Name editing: update monitor name & canvas directly without calling entry_name.set_text()
    {
        let state = Rc::clone(&state);
        let updating_inputs = Rc::clone(&updating_inputs);
        let canvas_ref = canvas.clone();
        let subtitle_lbl = subtitle_lbl.clone();
        entry_name.connect_changed(move |entry| {
            if updating_inputs.get() {
                return;
            }
            let mut st = state.borrow_mut();
            let Some(idx) = st.selected_idx else { return };
            if let Some(mon) = st.draft_monitors.get_mut(idx) {
                mon.name = entry.text().trim().to_string();
            }
            let name_err = validate_monitor_names(&st.draft_monitors).err();
            let editing = st.editing_layout.clone();
            let mons = st.draft_monitors.clone();
            if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                prof.monitors = mons;
            }
            st.dirty = true;
            drop(st);
            match name_err {
                None => {
                    entry.remove_css_class("error");
                }
                Some(msg) => {
                    entry.add_css_class("error");
                    subtitle_lbl.set_text(&msg);
                }
            }
            canvas_ref.queue_draw();
        });
    }
    for spin in [&spin_x, &spin_y, &spin_w, &spin_h] {
        let cb = Rc::clone(&commit_inspector_edit);
        spin.connect_value_changed(move |_| cb());
    }

    // Ratio slider label update
    {
        let ratio_val_lbl = ratio_val_lbl.clone();
        ratio_scale.connect_value_changed(move |s| {
            ratio_val_lbl.set_text(&format!("{:.0}%", s.value()));
        });
    }

    // Canvas drawing
    {
        let state = Rc::clone(&state);
        canvas.set_draw_func(move |_area, cr, width, height| {
            let st = state.borrow();
            draw_layout_canvas(cr, width as f64, height as f64, &st);
        });
    }

    // Canvas click-to-select monitor
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        let click = GestureClick::new();
        click.connect_pressed(move |_gesture, _n, click_x, click_y| {
            let w = canvas_ref.width() as f64;
            let h = canvas_ref.height() as f64;
            let hit = {
                let st = state.borrow();
                hit_test_canvas(w, h, click_x, click_y, &st)
            };
            if let Some(idx) = hit {
                let mut st = state.borrow_mut();
                st.selected_idx = Some(idx);
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
        canvas.add_controller(click);
    }

    // Refresh & Reload buttons
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let window = window.clone();
        refresh_btn.connect_clicked(move |_| {
            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let do_refresh = move || {
                {
                    let mut st = state_c.borrow_mut();
                    st.dirty = false;
                    st.refresh_from_daemon();
                }
                sync_c();
            };
            if state.borrow().dirty {
                confirm_discard_unsaved(&window, "Refreshing", do_refresh);
            } else {
                do_refresh();
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let window = window.clone();
        reload_btn.connect_clicked(move |_| {
            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let win_c = window.clone();
            let do_reload = move || {
                let client = state_c.borrow().client.clone();
                let reload_err = client.reload_config().err();
                {
                    let mut st = state_c.borrow_mut();
                    st.dirty = false;
                    st.refresh_from_daemon();
                }
                sync_c();
                if let Some(err) = reload_err {
                    show_error_dialog(&win_c, "Reload Failed", &err.to_string());
                }
            };
            if state.borrow().dirty {
                confirm_discard_unsaved(&window, "Reloading", do_reload);
            } else {
                do_reload();
            }
        });
    }

    // Split Top/Bottom and Left/Right buttons
    for (btn, dir) in [
        (btn_split_h.clone(), SplitDirection::Horizontal),
        (btn_split_v.clone(), SplitDirection::Vertical),
    ] {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let ratio_scale = ratio_scale.clone();
        let window_split = window.clone();
        btn.connect_clicked(move |_| {
            let ratio = (ratio_scale.value() / 100.0) as f32;
            let mut st = state.borrow_mut();
            let Some(idx) = st.selected_idx else {
                return;
            };
            let target = idx.to_string();
            let max_outputs = st.max_outputs;
            match split_monitor_in_list(&st.draft_monitors, &target, dir, ratio, max_outputs) {
                Ok((_, next_monitors)) => {
                    st.draft_monitors = next_monitors.clone();
                    let editing = st.editing_layout.clone();
                    if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                        prof.monitors = next_monitors;
                    }
                    st.dirty = true;
                    drop(st);
                    sync_ui();
                }
                Err(err) => {
                    drop(st);
                    show_error_dialog(&window_split, "Split Failed", &err.to_string());
                }
            }
        });
    }

    // Fill available gaps around the selected monitor without moving or overlapping others
    {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        btn_fill_gaps.connect_clicked(move |_| {
            let mut st = state.borrow_mut();
            let Some(idx) = st.selected_idx else {
                return;
            };
            let (pw, ph) = (st.phys_width, st.phys_height);
            if fill_gaps(&mut st.draft_monitors, idx, pw, ph) {
                let editing = st.editing_layout.clone();
                let mons = st.draft_monitors.clone();
                if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                    prof.monitors = mons;
                }
                st.dirty = true;
                populate_inspector(&st);
                canvas_ref.queue_draw();
            }
        });
    }

    // Aspect ratio quick-resize pills
    for (btn, aw, ah) in aspect_buttons {
        let state = Rc::clone(&state);
        let populate_inspector = Rc::clone(&populate_inspector);
        let canvas_ref = canvas.clone();
        let toggle_lock_h = toggle_lock_h.clone();
        btn.connect_clicked(move |_| {
            let lock = if toggle_lock_h.is_active() {
                AspectLock::Height
            } else {
                AspectLock::Width
            };
            let mut st = state.borrow_mut();
            let Some(idx) = st.selected_idx else {
                return;
            };
            let (pw, ph) = (st.phys_width, st.phys_height);
            if let Some(mon) = st.draft_monitors.get_mut(idx) {
                resize_to_aspect(mon, aw, ah, lock, pw, ph);
            }
            resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
            let editing = st.editing_layout.clone();
            let mons = st.draft_monitors.clone();
            if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                prof.monitors = mons;
            }
            st.dirty = true;
            populate_inspector(&st);
            canvas_ref.queue_draw();
        });
    }

    // Add / Remove monitor
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let subtitle_lbl = subtitle_lbl.clone();
        btn_add_mon.connect_clicked(move |_| {
            let cap_err = {
                let mut st = state.borrow_mut();
                let max_outputs = st.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS as usize);
                if st.draft_monitors.len() >= max_outputs {
                    Some(format!(
                        "Cannot add monitor: limit of {max_outputs} reached (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card)."
                    ))
                } else {
                    let n = st.draft_monitors.len();
                    let mut suffix = n;
                    let mon_name = loop {
                        let candidate = format!("mon-{suffix}");
                        if !st.draft_monitors.iter().any(|m| m.name == candidate) {
                            break candidate;
                        }
                        suffix += 1;
                    };
                    let mut mon = VirtualMonitorRect {
                        name: mon_name,
                        x: 0,
                        y: 0,
                        width: (st.phys_width / 2).max(64),
                        height: st.phys_height.max(64),
                        refresh_hz: 0,
                    };
                    clamp_to_physical(&mut mon, st.phys_width, st.phys_height);
                    st.draft_monitors.push(mon);
                    let editing = st.editing_layout.clone();
                    let mons = st.draft_monitors.clone();
                    if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                        prof.monitors = mons;
                    }
                    st.selected_idx = Some(n);
                    st.dirty = true;
                    None
                }
            };
            if let Some(msg) = cap_err {
                subtitle_lbl.set_text(&msg);
                return;
            }
            sync_ui();
        });
    }
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        btn_del_mon.connect_clicked(move |_| {
            {
                let mut st = state.borrow_mut();
                if st.draft_monitors.len() <= 1 {
                    return;
                }
                if let Some(idx) = st.selected_idx {
                    if idx < st.draft_monitors.len() {
                        st.draft_monitors.remove(idx);
                        let editing = st.editing_layout.clone();
                        let mons = st.draft_monitors.clone();
                        if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                            prof.monitors = mons;
                        }
                        st.selected_idx = Some(idx.saturating_sub(1));
                        st.dirty = true;
                    }
                }
            }
            sync_ui();
        });
    }

    // Save layout profile to per-user XDG config (~/.config/vmon/config.toml) with zero root needed
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let entry_layout_name = entry_layout_name.clone();
        let subtitle_lbl = subtitle_lbl.clone();
        let win_save = window.clone();
        btn_save_layout.connect_clicked(move |_| {
            let new_name = entry_layout_name.text().trim().to_string();
            if new_name.is_empty() {
                subtitle_lbl.set_text("Layout name cannot be empty.");
                return;
            }
            let (read_path, old_name, monitors, max_outputs) = {
                let st = state.borrow();
                (
                    st.config_path.clone(),
                    st.editing_layout.clone(),
                    st.draft_monitors.clone(),
                    st.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS as usize),
                )
            };
            if monitors.len() > max_outputs {
                subtitle_lbl.set_text(&format!(
                    "Cannot save: {count} monitors exceed limit of {max_outputs} (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card).",
                    count = monitors.len()
                ));
                return;
            }
            if let Err(err) = validate_monitor_names(&monitors) {
                subtitle_lbl.set_text(&err);
                return;
            }
            // Always persist user edits into $XDG_CONFIG_HOME/vmon/config.toml when non-root
            let write_path = if !systemd::is_root() {
                VmonConfig::user_config_path().unwrap_or_else(|| read_path.clone())
            } else {
                read_path.clone()
            };
            let base_cfg = VmonConfig::from_file(&write_path)
                .or_else(|_| VmonConfig::from_file(&read_path));
            match base_cfg {
                Ok(mut cfg) => {
                    let target_item = state.borrow().selected_display_item().cloned();
                    let order = state.borrow().layout_order.clone();
                    let saved_prof = LayoutProfile {
                        description: format!("{} monitors", monitors.len()),
                        monitors: monitors.clone(),
                    };
                    let mut final_order = order;
                    if old_name != new_name {
                        for item in &mut final_order {
                            if *item == old_name {
                                *item = new_name.clone();
                            }
                        }
                    }
                    if !final_order.contains(&new_name) {
                        final_order.push(new_name.clone());
                    }
                    {
                        let disp = if let Some(ref item) = target_item {
                            cfg.find_or_insert_display_mut(
                                &item.card,
                                &item.connector,
                                Some(&item.id),
                            )
                        } else {
                            cfg.displays.first_mut().expect("validated non-empty displays")
                        };
                        if old_name != new_name {
                            disp.layouts.remove(&old_name);
                            if disp.default_layout == old_name {
                                disp.default_layout = new_name.clone();
                            }
                        }
                        disp.layouts.insert(new_name.clone(), saved_prof.clone());
                        disp.layout_order = final_order.clone();
                    }
                    let order = final_order;
                    match cfg.save_to_file(&write_path) {
                        Ok(()) => {
                            let is_sys_write = write_path == Path::new(systemd::SYSTEM_CONFIG_PATH);
                            let reload_err = if is_sys_write {
                                state.borrow().client.reload_config().err()
                            } else {
                                None
                            };
                            let synced = if systemd::is_root() || is_sys_write {
                                true
                            } else {
                                VmonConfig::user_and_system_layouts_match(
                                    &write_path,
                                    Path::new(systemd::SYSTEM_CONFIG_PATH),
                                )
                            };
                            {
                                let mut st = state.borrow_mut();
                                st.config_path = write_path.clone();
                                if old_name != new_name {
                                    st.preset_profiles.remove(&old_name);
                                    st.saved_profiles.remove(&old_name);
                                }
                                st.preset_profiles
                                    .insert(new_name.clone(), saved_prof.clone());
                                st.saved_profiles.insert(new_name.clone(), saved_prof);
                                st.layout_order = order;
                                st.sync_layout_order();
                                st.system_config_synced = synced;
                                st.editing_layout = new_name.clone();
                                st.draft_monitors = monitors;
                                st.dirty = false;
                            }
                            sync_ui();
                            if let Some(err) = reload_err {
                                show_error_dialog(
                                    &win_save,
                                    &format!("Saved '{new_name}' — Reload Failed"),
                                    &err.to_string(),
                                );
                            } else if !synced {
                                subtitle_lbl.set_text(&format!(
                                    "Saved '{new_name}' — click Sync to System to persist"
                                ));
                            } else {
                                subtitle_lbl.set_text(&format!(
                                    "Saved '{new_name}' to {}",
                                    write_path.display()
                                ));
                            }
                        }
                        Err(e) => show_error_dialog(&win_save, "Save Failed", &e.to_string()),
                    }
                }
                Err(e) => show_error_dialog(&win_save, "Failed Reading Config", &e.to_string()),
            }
        });
    }

    // Delete layout profile from user config & sidebar (with destructive confirmation)
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let subtitle_lbl = subtitle_lbl.clone();
        let window = window.clone();
        btn_delete_layout.connect_clicked(move |_| {
            let (read_path, target_name, total_layouts) = {
                let st = state.borrow();
                (
                    st.config_path.clone(),
                    st.editing_layout.clone(),
                    st.preset_profiles.len(),
                )
            };
            if total_layouts <= 1 {
                subtitle_lbl.set_text("Cannot delete the last remaining layout.");
                return;
            }

            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let sub_c = subtitle_lbl.clone();
            let tname_c = target_name.clone();
            let win_del = window.clone();
            confirm_destructive_action(
                &window,
                &format!("Delete layout '{target_name}'?"),
                &format!("Permanently remove '{target_name}' from this connector's saved layouts?"),
                "Delete",
                move || {
                    let target_name = tname_c.clone();
                    let subtitle_lbl = sub_c.clone();
                    let state = Rc::clone(&state_c);
                    let sync_ui = Rc::clone(&sync_c);
                    let win_del = win_del.clone();
                    let write_path = if !systemd::is_root() {
                        VmonConfig::user_config_path().unwrap_or_else(|| read_path.clone())
                    } else {
                        read_path.clone()
                    };

                    let base_cfg = VmonConfig::from_file(&write_path)
                        .or_else(|_| VmonConfig::from_file(&read_path));
                    let mut cfg = match base_cfg {
                        Ok(c) => c,
                        Err(e) => {
                            show_error_dialog(&win_del, "Delete Failed", &format!("Could not read config:\n{e}"));
                            return;
                        }
                    };
                    let target_item = state.borrow().selected_display_item().cloned();
                    let disp_idx = target_item
                        .as_ref()
                        .and_then(|item| cfg.find_display_index(&item.id).ok())
                        .or_else(|| (cfg.displays.len() == 1).then_some(0));
                    let mut deleted_on_disk = false;
                    if let Some(d_idx) = disp_idx {
                        let disp = &mut cfg.displays[d_idx];
                        if disp.layouts.contains_key(&target_name) {
                            if target_name == disp.default_layout {
                                if let Some(next_def) = disp
                                    .ordered_layout_names()
                                    .into_iter()
                                    .find(|n| n != &target_name)
                                {
                                    disp.default_layout = next_def;
                                } else {
                                    subtitle_lbl
                                        .set_text("Cannot delete the last remaining layout.");
                                    return;
                                }
                            }
                            disp.layouts.remove(&target_name);
                            disp.layout_order.retain(|n| n != &target_name);
                            deleted_on_disk = true;
                        }
                    }
                    if deleted_on_disk {
                        if let Err(e) = cfg.save_to_file(&write_path) {
                            show_error_dialog(&win_del, "Delete Failed", &e.to_string());
                            return;
                        }
                        if write_path == Path::new(systemd::SYSTEM_CONFIG_PATH) {
                            if let Err(err) = state.borrow().client.reload_config() {
                                show_error_dialog(
                                    &win_del,
                                    &format!("Deleted '{target_name}' — Reload Failed"),
                                    &err.to_string(),
                                );
                            }
                        }
                    }

                    let synced = if systemd::is_root() {
                        true
                    } else {
                        VmonConfig::user_and_system_layouts_match(
                            &write_path,
                            Path::new(systemd::SYSTEM_CONFIG_PATH),
                        )
                    };
                    {
                        let mut st = state.borrow_mut();
                        st.config_path = write_path;
                        st.preset_profiles.remove(&target_name);
                        st.saved_profiles.remove(&target_name);
                        st.layout_order.retain(|n| n != &target_name);
                        st.sync_layout_order();
                        st.system_config_synced = synced;
                        if let Some(next_name) = st.layout_order.first().cloned() {
                            if let Some(prof) = st.preset_profiles.get(&next_name).cloned() {
                                st.editing_layout = next_name;
                                st.draft_monitors = prof.monitors;
                                st.selected_idx = if st.draft_monitors.is_empty() {
                                    None
                                } else {
                                    Some(0)
                                };
                            }
                        }
                        st.dirty = false;
                    }
                    sync_ui();
                    if !synced {
                        subtitle_lbl.set_text(&format!(
                            "Deleted '{target_name}' from user config — click Sync to System to update {}",
                            systemd::SYSTEM_CONFIG_PATH
                        ));
                    } else {
                        subtitle_lbl.set_text(&format!("Deleted layout '{target_name}'."));
                    }
                },
            );
        });
    }

    // Sync user config (~/.config/vmon/config.toml) -> /etc/vmon/config.toml and reload daemon
    let do_sync_system_config: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let subtitle_lbl = subtitle_lbl.clone();
        let install_result_lbl = install_result_lbl.clone();
        let win_sync = window.clone();
        Rc::new(move || {
            let src_path = VmonConfig::user_config_path()
                .unwrap_or_else(|| state.borrow().config_path.clone());
            let src_str = match resolve_privileged_file_path(&src_path) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("Config sync failed: {e}");
                    install_result_lbl.set_text(&msg);
                    show_error_dialog(&win_sync, "Config Sync Failed", &e);
                    return;
                }
            };
            let res = if systemd::is_root() {
                systemd::sync_system_config(Path::new(&src_str))
            } else {
                systemd::run_self_privileged(&["--privileged-sync-config", &src_str])
            };
            match res {
                Ok(sync_msg) => {
                    let client = state.borrow().client.clone();
                    let reload_err = if state.borrow().daemon_status.is_some() {
                        client.reload_config().err()
                    } else {
                        None
                    };
                    state.borrow_mut().refresh_from_daemon();
                    sync_ui();
                    if let Some(err) = reload_err {
                        let detail = format!("{sync_msg}\n\nLive reload failed (reboot to activate the new daemon/config):\n{err}");
                        install_result_lbl.set_text(&sync_msg);
                        show_error_dialog(&win_sync, "Synced — Reload Failed", &detail);
                    } else {
                        subtitle_lbl.set_text(&sync_msg);
                        install_result_lbl.set_text(&sync_msg);
                    }
                }
                Err(e) => {
                    let msg = format!("Config sync failed: {e}");
                    install_result_lbl.set_text(&msg);
                    show_error_dialog(&win_sync, "Config Sync Failed", &e.to_string());
                }
            }
        })
    };
    {
        let cb = Rc::clone(&do_sync_system_config);
        btn_sync_system.connect_clicked(move |_| cb());
    }
    {
        let cb = Rc::clone(&do_sync_system_config);
        btn_sys_sync_cfg.connect_clicked(move |_| cb());
    }

    // Apply live button (HeaderBar primary button): activates the currently edited layout
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let subtitle_lbl = subtitle_lbl.clone();
        let win_apply = window.clone();
        btn_apply_live.connect_clicked(move |_| {
            let (client, disp_id, layout_name, monitors, is_dirty, matches_daemon, max_outputs) = {
                let st = state.borrow();
                let matches_daemon = st
                    .daemon_layouts
                    .get(&st.editing_layout)
                    .map(|d| d.monitors == st.draft_monitors)
                    .unwrap_or(false);
                (
                    st.client.clone(),
                    st.selected_display_id.clone(),
                    st.editing_layout.clone(),
                    st.draft_monitors.clone(),
                    st.dirty,
                    matches_daemon,
                    st.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS as usize),
                )
            };
            if monitors.len() > max_outputs {
                show_error_dialog(
                    &win_apply,
                    "Apply Failed",
                    &format!(
                        "{count} monitors exceed limit of {max_outputs} (Hermes-KMS max: {MAX_VIRTUAL_OUTPUTS} per card).",
                        count = monitors.len()
                    ),
                );
                return;
            }
            if let Err(err) = validate_monitor_names(&monitors) {
                show_error_dialog(&win_apply, "Invalid Monitor Name", &err);
                return;
            }
            let used_user_fallback = is_dirty || !matches_daemon;
            let res = if !used_user_fallback {
                client.set_layout_for(&layout_name, disp_id.as_deref())
            } else {
                client.apply_custom_for(monitors.clone(), Some(&layout_name), disp_id.as_deref())
            };
            match res {
                Ok(_) => {
                    {
                        let mut st = state.borrow_mut();
                        st.dirty = false;
                        st.refresh_from_daemon();
                    }
                    sync_ui();
                    if used_user_fallback && !systemd::is_root() {
                        subtitle_lbl.set_text(&format!(
                            "Applied '{layout_name}' — click Sync to System to persist"
                        ));
                    }
                }
                Err(e) => show_error_dialog(&win_apply, "Apply Failed", &e.to_string()),
            }
        });
    }

    // RAM-Only Test Mode Start / Stop buttons (detached via /usr/bin/pkexec when non-root)
    {
        let state = Rc::clone(&state);
        let test_sub_lbl = test_sub_lbl.clone();
        btn_test_start.connect_clicked(move |_| {
            let cfg_path = state.borrow().config_path.clone();
            let (dir_str, cfg_str) = match resolve_privileged_paths(&cfg_path) {
                Ok(pair) => pair,
                Err(e) => {
                    test_sub_lbl.set_text(&format!("Failed to start test mode: {e}"));
                    return;
                }
            };
            if systemd::is_root() {
                match systemd::start_ram_test(Path::new(&dir_str), Path::new(&cfg_str)) {
                    Ok(msg) => test_sub_lbl.set_text(&msg),
                    Err(e) => test_sub_lbl.set_text(&format!("Failed to start test mode: {e}")),
                }
            } else {
                test_sub_lbl.set_text("Waiting for authorization…");
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let res = systemd::spawn_self_privileged_detached(&[
                        "--privileged-test-start",
                        &dir_str,
                        &cfg_str,
                    ]);
                    let _ = tx.send(res);
                });
                let lbl = test_sub_lbl.clone();
                glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    match rx.try_recv() {
                        Ok(Ok(msg)) => {
                            lbl.set_text(&msg);
                            glib::ControlFlow::Break
                        }
                        Ok(Err(e)) => {
                            lbl.set_text(&format!("Failed to start test mode: {e}"));
                            glib::ControlFlow::Break
                        }
                        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                        Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                    }
                });
            }
        });
    }
    {
        let test_sub_lbl = test_sub_lbl.clone();
        btn_test_stop.connect_clicked(move |_| {
            if systemd::is_root() {
                match systemd::stop_ram_test() {
                    Ok(msg) => test_sub_lbl.set_text(&msg),
                    Err(e) => test_sub_lbl.set_text(&format!("Failed to stop test mode: {e}")),
                }
            } else {
                test_sub_lbl.set_text("Waiting for authorization…");
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let res = systemd::spawn_self_privileged_detached(&["--privileged-test-stop"]);
                    let _ = tx.send(res);
                });
                let lbl = test_sub_lbl.clone();
                glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    match rx.try_recv() {
                        Ok(Ok(msg)) => {
                            lbl.set_text(&msg);
                            glib::ControlFlow::Break
                        }
                        Ok(Err(e)) => {
                            lbl.set_text(&format!("Failed to stop test mode: {e}"));
                            glib::ControlFlow::Break
                        }
                        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                        Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                    }
                });
            }
        });
    }

    // Permanent Service D-Bus buttons (strictly target vmon-presenter.service; Polkit auth only when required)
    for (btn, action) in [
        (btn_svc_start, "start"),
        (btn_svc_restart, "restart"),
        (btn_svc_stop, "stop"),
    ] {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let svc_sub_lbl = svc_sub_lbl.clone();
        btn.connect_clicked(move |_| match systemd::control_unit(systemd::PROD_UNIT, action) {
            Ok(msg) => {
                svc_sub_lbl.set_text(&msg);
                let st_ref = Rc::clone(&state);
                let sync_ref = Rc::clone(&sync_ui);
                glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                    st_ref.borrow_mut().refresh_from_daemon();
                    sync_ref();
                });
            }
            Err(e) => svc_sub_lbl.set_text(&format!("Service {action} failed: {e}")),
        });
    }

    // Boot Enable / Disable + Daemon Reload (pure D-Bus + Polkit)
    {
        let sync_ui = Rc::clone(&sync_ui);
        let boot_sub_lbl = boot_sub_lbl.clone();
        btn_boot_enable.connect_clicked(move |_| match systemd::enable_unit(systemd::PROD_UNIT) {
            Ok(msg) => {
                sync_ui();
                boot_sub_lbl.set_text(&msg);
            }
            Err(e) => boot_sub_lbl.set_text(&format!("Enable failed: {e}")),
        });
    }
    {
        let sync_ui = Rc::clone(&sync_ui);
        let boot_sub_lbl = boot_sub_lbl.clone();
        btn_boot_disable.connect_clicked(
            move |_| match systemd::disable_unit(systemd::PROD_UNIT) {
                Ok(msg) => {
                    sync_ui();
                    boot_sub_lbl.set_text(&msg);
                }
                Err(e) => boot_sub_lbl.set_text(&format!("Disable failed: {e}")),
            },
        );
    }
    {
        let sync_ui = Rc::clone(&sync_ui);
        let boot_sub_lbl = boot_sub_lbl.clone();
        btn_daemon_reload.connect_clicked(move |_| match systemd::reload_daemon() {
            Ok(msg) => {
                sync_ui();
                boot_sub_lbl.set_text(&msg);
            }
            Err(e) => boot_sub_lbl.set_text(&format!("Daemon reload failed: {e}")),
        });
    }

    // Permanent Install & Uninstall (escalates via pkexec self-invocation only when non-root)
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let install_result_lbl = install_result_lbl.clone();
        btn_install_perm.connect_clicked(move |_| {
            let cfg_path = state.borrow().config_path.clone();
            let (dir_str, cfg_str) = match resolve_privileged_paths(&cfg_path) {
                Ok(pair) => pair,
                Err(e) => {
                    install_result_lbl.set_text(&format!("Install failed: {e}"));
                    return;
                }
            };
            let res = if systemd::is_root() {
                systemd::install_system_files(Path::new(&dir_str), Some(Path::new(&cfg_str)), true)
            } else {
                systemd::run_self_privileged(&["--privileged-install", &dir_str, &cfg_str])
            };
            match res {
                Ok(msg) => {
                    state.borrow_mut().refresh_from_daemon();
                    sync_ui();
                    install_result_lbl.set_text(&msg);
                }
                Err(e) => install_result_lbl.set_text(&format!("Install failed: {e}")),
            }
        });
    }
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let install_result_lbl = install_result_lbl.clone();
        btn_uninstall_perm.connect_clicked(move |_| {
            let res = if systemd::is_root() {
                systemd::uninstall_system_files()
            } else {
                systemd::run_self_privileged(&["--privileged-uninstall"])
            };
            match res {
                Ok(msg) => {
                    state.borrow_mut().refresh_from_daemon();
                    sync_ui();
                    install_result_lbl.set_text(&msg);
                }
                Err(e) => install_result_lbl.set_text(&format!("Uninstall failed: {e}")),
            }
        });
    }

    // GDM-only monitors.xml sync / remove buttons
    {
        let sync_ui = Rc::clone(&sync_ui);
        let gdm_sub_lbl = gdm_sub_lbl.clone();
        btn_gdm_sync.connect_clicked(move |_| {
            let Some(src_path) = systemd::user_monitors_xml_path() else {
                gdm_sub_lbl.set_text("Could not determine ~/.config/monitors.xml path.");
                return;
            };
            let src_str = match resolve_privileged_file_path(&src_path) {
                Ok(s) => s,
                Err(e) => {
                    gdm_sub_lbl.set_text(&format!(
                        "Arrange your displays in GNOME Settings first ({e})."
                    ));
                    return;
                }
            };
            let res = if systemd::is_root() {
                systemd::sync_gdm_monitors_xml(Path::new(&src_str))
            } else {
                systemd::run_self_privileged(&["--privileged-sync-gdm-monitors", &src_str])
            };
            match res {
                Ok(msg) => {
                    sync_ui();
                    gdm_sub_lbl.set_text(&msg);
                }
                Err(e) => gdm_sub_lbl.set_text(&format!("GDM sync failed: {e}")),
            }
        });
    }
    {
        let sync_ui = Rc::clone(&sync_ui);
        let gdm_sub_lbl = gdm_sub_lbl.clone();
        btn_gdm_clear.connect_clicked(move |_| {
            let res = if systemd::is_root() {
                systemd::remove_gdm_monitors_xml()
            } else {
                systemd::run_self_privileged(&["--privileged-clear-gdm-monitors"])
            };
            match res {
                Ok(msg) => {
                    sync_ui();
                    gdm_sub_lbl.set_text(&msg);
                }
                Err(e) => gdm_sub_lbl.set_text(&format!("Remove failed: {e}")),
            }
        });
    }

    // Ctrl+S shortcut saves the active layout profile
    {
        let btn_save_ref = btn_save_layout.clone();
        let stack_ref = stack.clone();
        let key_ctrl = EventControllerKey::new();
        key_ctrl.connect_key_pressed(move |_ctrl, key, _keycode, mods| {
            if mods.contains(ModifierType::CONTROL_MASK)
                && matches!(key, Key::s | Key::S)
                && stack_ref.visible_child_name().as_deref() == Some("displays")
            {
                btn_save_ref.emit_clicked();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(key_ctrl);
    }

    sync_ui();
    window.present();
}

fn compute_canvas_transform(area_w: f64, area_h: f64, st: &AppState) -> (f64, f64, f64) {
    let pad = 22.0;
    let avail_w = (area_w - 2.0 * pad).max(1.0);
    let avail_h = (area_h - 2.0 * pad).max(1.0);
    let scale = (avail_w / st.phys_width as f64).min(avail_h / st.phys_height as f64);
    let drawn_w = st.phys_width as f64 * scale;
    let drawn_h = st.phys_height as f64 * scale;
    let ox = (area_w - drawn_w) * 0.5;
    let oy = (area_h - drawn_h) * 0.5;
    (ox, oy, scale)
}

fn hit_test_canvas(area_w: f64, area_h: f64, cx: f64, cy: f64, st: &AppState) -> Option<usize> {
    let (ox, oy, scale) = compute_canvas_transform(area_w, area_h, st);
    for (i, m) in st.draft_monitors.iter().enumerate() {
        let rx = ox + m.x as f64 * scale;
        let ry = oy + m.y as f64 * scale;
        let rw = m.width as f64 * scale;
        let rh = m.height as f64 * scale;
        if cx >= rx && cx <= rx + rw && cy >= ry && cy <= ry + rh {
            return Some(i);
        }
    }
    None
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

fn draw_layout_canvas(cr: &cairo::Context, area_w: f64, area_h: f64, st: &AppState) {
    let (ox, oy, scale) = compute_canvas_transform(area_w, area_h, st);
    let pw = st.phys_width as f64 * scale;
    let ph = st.phys_height as f64 * scale;

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.14);
    let _ = cr.paint();

    rounded_rect(cr, ox - 3.0, oy - 3.0, pw + 6.0, ph + 6.0, 10.0);
    cr.set_source_rgba(0.14, 0.15, 0.18, 0.95);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.16);
    cr.set_line_width(1.5);
    let _ = cr.stroke();

    for (i, m) in st.draft_monitors.iter().enumerate() {
        let rx = ox + m.x as f64 * scale + 3.0;
        let ry = oy + m.y as f64 * scale + 3.0;
        let rw = (m.width as f64 * scale - 6.0).max(8.0);
        let rh = (m.height as f64 * scale - 6.0).max(8.0);
        let is_selected = st.selected_idx == Some(i);

        rounded_rect(cr, rx, ry, rw, rh, 8.0);
        if is_selected {
            cr.set_source_rgba(0.208, 0.518, 0.894, 0.88);
        } else {
            cr.set_source_rgba(0.26, 0.28, 0.33, 0.92);
        }
        let _ = cr.fill_preserve();

        if is_selected {
            cr.set_source_rgba(0.60, 0.78, 1.0, 0.95);
            cr.set_line_width(2.0);
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.20);
            cr.set_line_width(1.0);
        }
        let _ = cr.stroke();

        let _ = cr.save();
        rounded_rect(cr, rx, ry, rw, rh, 8.0);
        cr.clip();

        let cx = rx + rw * 0.5;
        let cy = ry + rh * 0.5;

        let line1 = format!("{}  {}", i + 1, m.name);
        let line2 = format!("{}×{}", m.width, m.height);
        let line3 = format_aspect_ratio(m.width, m.height);

        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
        cr.set_font_size(14.0);
        if let Ok(ext) = cr.text_extents(&line1) {
            cr.move_to(cx - ext.width() * 0.5, cy - 10.0);
            let _ = cr.show_text(&line1);
        }

        cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        cr.set_font_size(12.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.90);
        if let Ok(ext) = cr.text_extents(&line2) {
            cr.move_to(cx - ext.width() * 0.5, cy + 9.0);
            let _ = cr.show_text(&line2);
        }

        cr.set_font_size(11.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.75);
        if let Ok(ext) = cr.text_extents(&line3) {
            cr.move_to(cx - ext.width() * 0.5, cy + 25.0);
            let _ = cr.show_text(&line3);
        }
        let _ = cr.restore();
    }
}

fn install_css() {
    let provider = CssProvider::new();
    provider.load_from_data(
        "
        .heading {
            font-weight: 700;
            font-size: 13pt;
        }
        .sidebar-heading {
            font-weight: 700;
            font-size: 9.5pt;
        }
        .gpu-heading {
            font-weight: 700;
            font-size: 10pt;
        }
        .gpu-section-sep {
            border-top: 1px solid alpha(currentColor, 0.10);
        }
        .drag-handle {
            opacity: 0.45;
            transition: opacity 150ms ease;
        }
        row:hover .drag-handle {
            opacity: 0.90;
        }
        .dragging-row {
            opacity: 0.45;
        }
        .drop-target-row {
            box-shadow: inset 0 2px 0 0 #3584e4;
            background-color: alpha(#3584e4, 0.10);
        }
        .row-title {
            font-weight: 500;
        }
        .caption {
            font-size: 9.5pt;
        }
        .card {
            border-radius: 12px;
            border: 1px solid alpha(currentColor, 0.14);
            background-color: alpha(currentColor, 0.04);
        }
        list.boxed-list {
            border-radius: 12px;
            border: 1px solid alpha(currentColor, 0.14);
        }
        .sidebar-group-header {
            padding-top: 2px;
        }
        .sidebar-pane {
            background-color: alpha(currentColor, 0.03);
        }
        .active-pill {
            font-size: 8.5pt;
            font-weight: 700;
            padding: 2px 7px;
            border-radius: 99px;
            background-color: alpha(#3584e4, 0.22);
            color: #62a0ea;
        }
        .unsynced-pill {
            font-size: 8.5pt;
            font-weight: 700;
            padding: 2px 7px;
            border-radius: 99px;
            background-color: alpha(#e5a50a, 0.22);
            color: #f6d32d;
        }
        .system-pill {
            font-size: 8.5pt;
            font-weight: 700;
            padding: 2px 7px;
            border-radius: 99px;
            background-color: alpha(currentColor, 0.12);
            color: alpha(currentColor, 0.72);
        }
        button.pill-btn {
            padding: 3px 9px;
            min-height: 24px;
            font-size: 9.5pt;
        }
        ",
    );
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
