use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk4::gdk::{ContentProvider, DragAction, Key, ModifierType};
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, DragSource, DrawingArea, DropDown,
    DropTarget, Entry, EventControllerKey, GestureClick, HeaderBar, Image, Label, ListBox,
    ListBoxRow, Orientation, PolicyType, Scale, ScrolledWindow, SelectionMode, Separator,
    SpinButton, Stack, StackTransitionType, StringList, Switch, ToggleButton,
};

use vmon_core::client::VmonClient;
use vmon_core::config::{
    card_basename, LayoutProfile, VirtualMonitorRect, VmonConfig, MAX_VIRTUAL_OUTPUTS,
};
use vmon_core::ipc::SplitDirection;
use vmon_core::layout::{
    clamp_to_physical, fill_gaps, resize_to_aspect, resolve_overlaps, split_monitor_in_list,
    AspectLock,
};
use vmon_core::systemd;

use crate::canvas::{draw_layout_canvas, hit_test_canvas};
use crate::dialogs::{
    confirm_destructive_action, confirm_discard_unsaved, confirm_discard_unsaved_with_cancel,
    confirm_unmanage_gpu, install_css, run_async, show_error_dialog, show_last_gpu_dialog,
};
use crate::state::{
    find_config_display_index, resolve_privileged_file_path, resolve_privileged_paths,
    validate_monitor_names, AppState, DisplaySettings, SidebarGroup, SystemProbeSnapshot,
};
use crate::APP_ID;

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

pub fn build_ui(app: &Application) {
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

    // Split shell: Left Sidebar (GPU tree + Layouts + Daemon & System) | Right Stack
    let shell = GtkBox::new(Orientation::Horizontal, 0);
    shell.set_vexpand(true);
    shell.set_hexpand(true);

    let sidebar_box = GtkBox::new(Orientation::Vertical, 0);
    sidebar_box.set_width_request(280);
    sidebar_box.add_css_class("sidebar-pane");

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

    // Right content stack
    let stack = Stack::new();
    stack.set_transition_type(StackTransitionType::Crossfade);
    stack.set_transition_duration(140);
    stack.set_vexpand(true);
    stack.set_hexpand(true);

    // ── Page 1: Layout Profile + Display Arrangement + Selected Monitor ──────
    let page_displays = GtkBox::new(Orientation::Vertical, 14);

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

    page_displays.append(&make_section_heading("Display & Driver Settings"));

    let settings_list = ListBox::new();
    settings_list.set_selection_mode(SelectionMode::None);
    settings_list.add_css_class("boxed-list");

    let settings_layout_names: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let dropdown_default_layout = DropDown::from_strings(&[]);
    dropdown_default_layout.set_width_request(180);
    settings_list.append(&make_pref_row(
        "Default Layout",
        Some("Layout activated automatically when vmon-presenter starts"),
        &dropdown_default_layout,
    ));

    let phys_mode_box = GtkBox::new(Orientation::Horizontal, 6);
    let spin_phys_w = SpinButton::with_range(0.0, 15360.0, 10.0);
    let spin_phys_h = SpinButton::with_range(0.0, 8640.0, 10.0);
    let spin_phys_hz = SpinButton::with_range(0.0, 500.0, 1.0);
    phys_mode_box.append(&spin_phys_w);
    phys_mode_box.append(&Label::new(Some("×")));
    phys_mode_box.append(&spin_phys_h);
    phys_mode_box.append(&Label::new(Some("@")));
    phys_mode_box.append(&spin_phys_hz);
    phys_mode_box.append(&Label::new(Some("Hz")));
    settings_list.append(&make_pref_row(
        "Physical Mode",
        Some("Target width, height, and refresh rate (0 = auto-detect preferred mode)"),
        &phys_mode_box,
    ));

    let spin_max_outputs = SpinButton::with_range(1.0, MAX_VIRTUAL_OUTPUTS as f64, 1.0);
    settings_list.append(&make_pref_row(
        "Max Virtual Outputs",
        Some("Hermes-KMS virtual connectors allocated for this display (1–8)"),
        &spin_max_outputs,
    ));

    let switch_hdr = Switch::new();
    settings_list.append(&make_pref_row(
        "10-bit HDR10",
        Some("Enable HDR10 EDID capabilities and 10-bit virtual outputs"),
        &switch_hdr,
    ));

    let switch_auto_mm = Switch::new();
    settings_list.append(&make_pref_row(
        "Auto Physical Size (EDID mm)",
        Some("Scale virtual monitor physical dimensions proportionally from panel EDID"),
        &switch_auto_mm,
    ));

    let entry_monitor_name = Entry::new();
    entry_monitor_name.set_max_length(12);
    entry_monitor_name.set_width_chars(14);
    entry_monitor_name.set_placeholder_text(Some("Default (Hermes)"));
    settings_list.append(&make_pref_row(
        "Virtual Monitor Name",
        Some("EDID product name shown in desktop settings (max 12 ASCII chars)"),
        &entry_monitor_name,
    ));

    let entry_output_prefix = Entry::new();
    entry_output_prefix.set_max_length(20);
    entry_output_prefix.set_width_chars(16);
    entry_output_prefix.set_placeholder_text(Some("Default (e.g. VMON)"));
    settings_list.append(&make_pref_row(
        "Virtual Output Prefix",
        Some("Sysfs/configfs output prefix ([A-Za-z0-9_-], max 20 chars)"),
        &entry_output_prefix,
    ));

    let switch_auto_passthrough = Switch::new();
    settings_list.append(&make_pref_row(
        "Auto-Passthrough Sibling Screens",
        Some("Global: automatically expose other connected monitors on managed GPUs as 1:1 passthrough"),
        &switch_auto_passthrough,
    ));

    let btn_save_settings = Button::with_label("Save Settings");
    btn_save_settings.add_css_class("suggested-action");
    settings_list.append(&make_pref_row(
        "Apply Display & Driver Changes",
        Some("Saves to config; click Sync to System and reload/restart to apply driver options"),
        &btn_save_settings,
    ));

    page_displays.append(&settings_list);
    stack.add_named(&wrap_in_scroll_page(&page_displays), Some("displays"));

    // ── Page 2: Daemon & System ──────────────────────────────────────────────
    let page_system = GtkBox::new(Orientation::Vertical, 14);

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
            if validate_monitor_names(&st.draft_monitors).is_ok() {
                entry_name.remove_css_class("error");
            }
            updating_inputs.set(false);
        })
    };

    // Populate Display & Driver Settings controls cleanly
    type DisplaySettingsPopulator = Rc<dyn Fn(Option<&DisplaySettings>)>;
    let populate_display_settings: DisplaySettingsPopulator = {
        let updating_inputs = Rc::clone(&updating_inputs);
        let settings_layout_names = Rc::clone(&settings_layout_names);
        let dropdown_default_layout = dropdown_default_layout.clone();
        let spin_phys_w = spin_phys_w.clone();
        let spin_phys_h = spin_phys_h.clone();
        let spin_phys_hz = spin_phys_hz.clone();
        let spin_max_outputs = spin_max_outputs.clone();
        let switch_hdr = switch_hdr.clone();
        let switch_auto_mm = switch_auto_mm.clone();
        let entry_monitor_name = entry_monitor_name.clone();
        let entry_output_prefix = entry_output_prefix.clone();
        let switch_auto_passthrough = switch_auto_passthrough.clone();
        let btn_save_settings = btn_save_settings.clone();
        Rc::new(move |maybe_settings: Option<&DisplaySettings>| {
            updating_inputs.set(true);
            if let Some(ds) = maybe_settings {
                let refs: Vec<&str> = ds.layout_names.iter().map(|s| s.as_str()).collect();
                let model = StringList::new(&refs);
                dropdown_default_layout.set_model(Some(&model));
                let sel_idx = ds
                    .layout_names
                    .iter()
                    .position(|n| n == &ds.default_layout)
                    .unwrap_or(0) as u32;
                if !ds.layout_names.is_empty() {
                    dropdown_default_layout.set_selected(sel_idx);
                }
                *settings_layout_names.borrow_mut() = ds.layout_names.clone();
                spin_phys_w.set_value(ds.width as f64);
                spin_phys_h.set_value(ds.height as f64);
                spin_phys_hz.set_value(ds.refresh_hz as f64);
                spin_max_outputs.set_value(ds.max_outputs.clamp(1, MAX_VIRTUAL_OUTPUTS) as f64);
                switch_hdr.set_active(ds.hdr_enable);
                switch_auto_mm.set_active(ds.auto_physical_mm);
                entry_monitor_name.set_text(&ds.monitor_name);
                entry_output_prefix.set_text(&ds.output_prefix);
                switch_auto_passthrough.set_active(ds.auto_passthrough_siblings);
                btn_save_settings.set_sensitive(true);
            } else {
                dropdown_default_layout.set_model(Some(&StringList::new(&[])));
                settings_layout_names.borrow_mut().clear();
                btn_save_settings.set_sensitive(false);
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

    // Full UI sync helper (reads cached SystemProbeSnapshot; never blocks the GTK main loop!)
    type UiSyncSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let sync_slot: UiSyncSlot = Rc::new(RefCell::new(None));
    let sync_ui: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sync_slot_inner = Rc::clone(&sync_slot);
        let rebuilding_sidebar = Rc::clone(&rebuilding_sidebar);
        let populate_inspector = Rc::clone(&populate_inspector);
        let populate_display_settings = Rc::clone(&populate_display_settings);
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
            let (
                subtitle_text,
                refresh_err_to_show,
                sidebar_groups,
                phys_gpus,
                system_probe,
                isolated_cards,
                explicit_cfg_cards,
                has_auto_entry,
                selected_display_id,
                editing_layout,
                phys_w,
                phys_h,
                selected_mon,
                draft_count,
                max_outputs,
                system_config_synced,
                current_settings,
            ) = {
                let st = state.borrow();
                let sidebar_groups = st.build_sidebar_groups();
                let phys_gpus = st.physical_gpus.clone();
                let system_probe = st.system_probe.clone();
                let mut isolated_cards: HashSet<String> = HashSet::new();
                let mut explicit_cfg_cards: HashSet<String> = HashSet::new();
                let mut has_auto_entry = false;
                for d in &st.available_displays {
                    if let Some(b) = card_basename(&d.card) {
                        isolated_cards.insert(b.to_string());
                    }
                }
                if let Some(ref cfg) = st.cached_config {
                    for d in &cfg.displays {
                        if d.card == "auto" {
                            has_auto_entry = true;
                        }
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
                    if ds.physical_connector.is_empty() {
                        "Daemon running (waiting for connected display)".to_string()
                    } else {
                        format!(
                            "{} • {}×{} @ {}Hz • Active: {}",
                            ds.physical_connector,
                            ds.physical_width,
                            ds.physical_height,
                            ds.physical_refresh_hz,
                            ds.active_layout
                        )
                    }
                } else {
                    "Daemon offline (draft mode)".to_string()
                };
                let selected_mon = st
                    .selected_idx
                    .and_then(|idx| st.draft_monitors.get(idx).cloned());
                let current_settings = st.current_display_settings();
                (
                    subtitle_text,
                    st.last_error.clone(),
                    sidebar_groups,
                    phys_gpus,
                    system_probe,
                    isolated_cards,
                    explicit_cfg_cards,
                    has_auto_entry,
                    st.selected_display_id.clone(),
                    st.editing_layout.clone(),
                    st.phys_width,
                    st.phys_height,
                    selected_mon,
                    st.draft_monitors.len(),
                    st.max_outputs,
                    st.system_config_synced,
                    current_settings,
                )
            };

            subtitle_lbl.set_text(&subtitle_text);
            if let Some(err_text) = refresh_err_to_show {
                subtitle_lbl.set_tooltip_text(Some(&err_text));
            } else {
                subtitle_lbl.set_tooltip_text(None);
            }

            if let Some(probe) = system_probe {
                let inst = &probe.inst;
                let perm_running = probe
                    .active_svc
                    .as_ref()
                    .map(|s| s.unit_name == systemd::PROD_UNIT && s.active_state == "active")
                    .unwrap_or(false);
                let test_running = probe
                    .active_svc
                    .as_ref()
                    .map(|s| s.unit_name == systemd::TEST_UNIT && s.active_state == "active")
                    .unwrap_or(false);
                let perm_enabled = inst.unit_file_state == "enabled";

                test_section_box.set_visible(!perm_running && !perm_enabled);
                test_title_lbl.set_text(if test_running {
                    "Non-Persistent Session Test — Active (RAM-only)"
                } else {
                    "Non-Persistent Session Test — Inactive"
                });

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

                let gdm = &probe.gdm;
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
            } else {
                gdm_section_box.set_visible(false);
            }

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

            // Rebuild GPU -> connector -> layouts tree in left sidebar
            rebuilding_sidebar.set(true);
            while let Some(child) = layouts_sidebar_list.first_child() {
                layouts_sidebar_list.remove(&child);
            }
            sidebar_row_map.borrow_mut().clear();

            let mut selected_row: Option<ListBoxRow> = None;
            let mut row_counter = 0usize;
            let mut rendered_group_ids: HashSet<String> = HashSet::new();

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
                        fb.set_tooltip_text(Some(
                            "Mixed-vendor multi-GPU linear RAM-copy fallback active",
                        ));
                        title_row.append(&fb);
                    }
                    hdr_text.append(&title_row);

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
                            let card_p = card_p.clone();
                            let conn_n = conn_n.clone();
                            let st_c = Rc::clone(&st_t);
                            let sync_c = Rc::clone(&sync_t);
                            let win_c = win_t.clone();
                            let sub_c = sub_t.clone();
                            let do_toggle = move || {
                                let res = st_c
                                    .borrow_mut()
                                    .set_connector_mode(&card_p, &conn_n, target_pt);
                                if let Some(f) = sync_c.borrow().as_ref().cloned() {
                                    f();
                                }
                                match res {
                                    Ok(msg) => sub_c.set_text(&msg),
                                    Err(e) => show_error_dialog(&win_c, "Mode Switch Failed", &e),
                                }
                            };
                            if st_t.borrow().dirty {
                                confirm_discard_unsaved(
                                    &win_t,
                                    "Switching display mode",
                                    do_toggle,
                                );
                            } else {
                                do_toggle();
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
                        let win_add = window_for_unmanage.clone();
                        btn_add.connect_clicked(move |_| {
                            let disp_id_c = disp_id.clone();
                            let st_c = Rc::clone(&st_add);
                            let sync_c = Rc::clone(&sync_add);
                            let sys_c = sys_list.clone();
                            let stack_c = stack_ref.clone();
                            let do_add = move || {
                                {
                                    let mut st = st_c.borrow_mut();
                                    if st.selected_display_id.as_deref() != Some(disp_id_c.as_str())
                                    {
                                        st.selected_display_id = Some(disp_id_c.clone());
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
                                sys_c.unselect_all();
                                stack_c.set_visible_child_name("displays");
                                if let Some(f) = sync_c.borrow().as_ref().cloned() {
                                    f();
                                }
                            };
                            let (diff_disp, is_dirty) = {
                                let st = st_add.borrow();
                                (
                                    st.selected_display_id.as_deref() != Some(disp_id.as_str()),
                                    st.dirty,
                                )
                            };
                            if diff_disp && is_dirty {
                                confirm_discard_unsaved(
                                    &win_add,
                                    "Creating a layout on another display",
                                    do_add,
                                );
                            } else {
                                do_add();
                            }
                        });
                        hdr_box.append(&btn_add);
                    }

                    let hdr_row = ListBoxRow::new();
                    hdr_row.set_selectable(false);
                    hdr_row.set_activatable(false);
                    hdr_row.set_child(Some(&hdr_box));
                    layouts_sidebar_list.append(&hdr_row);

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
                                        .and_then(|p| {
                                            p.split_once('\x1f').map(|(d, _)| d == target_disp)
                                        })
                                }
                            };
                            let check_enter = check_same_disp.clone();
                            let row_for_enter = row.clone();
                            drop_tgt.connect_enter(move |tgt, _x, _y| match check_enter(tgt) {
                                Some(true) => {
                                    row_for_enter.add_css_class("drop-target-row");
                                    DragAction::MOVE
                                }
                                Some(false) => {
                                    row_for_enter.remove_css_class("drop-target-row");
                                    DragAction::empty()
                                }
                                None => DragAction::MOVE,
                            });
                            let check_motion = check_same_disp;
                            let row_for_motion = row.clone();
                            drop_tgt.connect_motion(move |tgt, _x, _y| match check_motion(tgt) {
                                Some(true) => {
                                    row_for_motion.add_css_class("drop-target-row");
                                    DragAction::MOVE
                                }
                                Some(false) => {
                                    row_for_motion.remove_css_class("drop-target-row");
                                    DragAction::empty()
                                }
                                None => DragAction::MOVE,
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
                                    if let Some((from_disp, from_name)) = payload.split_once('\x1f')
                                    {
                                        if from_disp != target_disp {
                                            return false;
                                        }
                                        let from_disp_s = from_disp.to_string();
                                        let from_name_s = from_name.to_string();
                                        let target_name_s = target_name.clone();
                                        let st_c = Rc::clone(&st_drop);
                                        let sync_c = Rc::clone(&sync_drop);
                                        let win_c = win_drop.clone();
                                        let (diff_disp, is_dirty) = {
                                            let st = st_drop.borrow();
                                            (
                                                st.selected_display_id.as_deref()
                                                    != Some(from_disp),
                                                st.dirty,
                                            )
                                        };
                                        let do_reorder = move || -> bool {
                                            let res = {
                                                let mut st = st_c.borrow_mut();
                                                if st.selected_display_id.as_deref()
                                                    != Some(from_disp_s.as_str())
                                                {
                                                    st.selected_display_id =
                                                        Some(from_disp_s.clone());
                                                    st.dirty = false;
                                                    st.draft_monitors.clear();
                                                    st.selected_idx = None;
                                                    st.refresh_from_daemon();
                                                }
                                                st.reorder_layout(&from_name_s, &target_name_s)
                                            };
                                            match res {
                                                Ok(true) => {
                                                    if let Some(f) =
                                                        sync_c.borrow().as_ref().cloned()
                                                    {
                                                        f();
                                                    }
                                                    true
                                                }
                                                Ok(false) => false,
                                                Err(e) => {
                                                    show_error_dialog(
                                                        &win_c,
                                                        "Reorder Failed",
                                                        &e,
                                                    );
                                                    false
                                                }
                                            }
                                        };
                                        if diff_disp && is_dirty {
                                            confirm_discard_unsaved(
                                                &win_drop,
                                                "Reordering layouts on another display",
                                                move || {
                                                    let _ = do_reorder();
                                                },
                                            );
                                            return false;
                                        }
                                        return do_reorder();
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
                    let in_cfg = explicit_cfg_cards.contains(&gpu.card_name);
                    let in_daemon_only = is_isolated && !in_cfg && !has_auto_entry;
                    let effective_managed = in_cfg || (is_isolated && has_auto_entry);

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
                    gpu_switch.set_active(effective_managed);
                    gpu_switch.set_valign(Align::Center);
                    gpu_switch.set_tooltip_text(Some(if in_daemon_only {
                        "Removed from user config — click Sync to System and reboot to release to your desktop compositor. Turn on to re-manage."
                    } else if effective_managed {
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
                        let is_last_card = (in_cfg && explicit_cfg_cards.len() <= 1 && !has_auto_entry)
                            || (!in_cfg && has_auto_entry);
                        let win = window_for_unmanage.clone();
                        let st_s = Rc::clone(&state);
                        let sync_s = Rc::clone(&sync_slot_inner);
                        let win_s = window_for_unmanage.clone();
                        let sub_s = subtitle_lbl.clone();
                        let sys_list = system_sidebar_list_for_add.clone();
                        let stack_ref = stack_for_add.clone();

                        gpu_switch.connect_state_set(move |sw, want_managed| {
                            if want_managed == effective_managed {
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
                                let cpath_c = cpath.clone();
                                let conn_c = conn_name.clone();
                                let cname_c = cname.clone();
                                let st_c = Rc::clone(&st_s);
                                let sync_c = Rc::clone(&sync_s);
                                let sub_c = sub_s.clone();
                                let win_c = win_s.clone();
                                let do_manage = move || {
                                    let res = st_c
                                        .borrow_mut()
                                        .set_connector_mode(&cpath_c, &conn_c, false);
                                    if let Some(f) = sync_c.borrow().as_ref().cloned() {
                                        f();
                                    }
                                    match res {
                                        Ok(msg) => sub_c.set_text(&msg),
                                        Err(e) => show_error_dialog(
                                            &win_c,
                                            &format!("Failed to Manage {cname_c}"),
                                            &e,
                                        ),
                                    }
                                };
                                if st_s.borrow().dirty {
                                    sw.set_active(false);
                                    confirm_discard_unsaved(
                                        &win_s,
                                        &format!("Managing {cname}"),
                                        do_manage,
                                    );
                                } else {
                                    do_manage();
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

                    let gpu_meta_row = GtkBox::new(Orientation::Horizontal, 6);
                    let gpu_card_lbl = Label::new(Some(&gpu.card_name));
                    gpu_card_lbl.set_halign(Align::Start);
                    gpu_card_lbl.add_css_class("caption");
                    gpu_card_lbl.add_css_class("dim-label");
                    gpu_meta_row.append(&gpu_card_lbl);
                    if in_daemon_only {
                        let pend = Label::new(Some("Reboot to release"));
                        pend.add_css_class("unsynced-pill");
                        pend.set_tooltip_text(Some(
                            "Removed from user config; click Sync to System and reboot to release this GPU to your desktop compositor",
                        ));
                        gpu_meta_row.append(&pend);
                    }
                    gpu_col.append(&gpu_meta_row);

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
                            let win_n = window_for_unmanage.clone();
                            use_btn.connect_clicked(move |_| {
                                let card_p_c = card_p.clone();
                                let conn_n_c = conn_n.clone();
                                let st_c = Rc::clone(&st_n);
                                let sync_c = Rc::clone(&sync_n);
                                let sub_c = sub_n.clone();
                                let win_c = win_n.clone();
                                let do_use = move || {
                                    let res = st_c
                                        .borrow_mut()
                                        .set_connector_mode(&card_p_c, &conn_n_c, false);
                                    if let Some(f) = sync_c.borrow().as_ref().cloned() {
                                        f();
                                    }
                                    match res {
                                        Ok(msg) => sub_c.set_text(&msg),
                                        Err(e) => {
                                            show_error_dialog(&win_c, "Mode Switch Failed", &e)
                                        }
                                    }
                                };
                                if st_n.borrow().dirty {
                                    confirm_discard_unsaved(
                                        &win_n,
                                        &format!("Managing {conn_n}"),
                                        do_use,
                                    );
                                } else {
                                    do_use();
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

            let mut snap_state = AppState {
                client: VmonClient::default(),
                config_path: PathBuf::new(),
                selected_display_id: None,
                available_displays: Vec::new(),
                physical_gpus: Vec::new(),
                system_probe: None,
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
            populate_display_settings(current_settings.as_ref());
            update_output_limit_buttons(draft_count, max_outputs);
            canvas.queue_draw();
        })
    };
    *sync_slot.borrow_mut() = Some(Rc::clone(&sync_ui));

    // Async background system/GPU probe so modinfo, lspci, and D-Bus never stall GTK4.
    let refresh_system_probe_async: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        Rc::new(move || {
            let st_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            run_async(SystemProbeSnapshot::collect, move |probe| {
                st_c.borrow_mut().apply_system_probe(probe);
                sync_c();
            });
        })
    };

    // Sidebar: selecting a layout switches to that display & layout (prompting if switching display while dirty)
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
        let window_sel = window.clone();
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

            let (different_display, is_dirty) = {
                let st = state.borrow();
                (
                    st.selected_display_id.as_deref() != Some(disp_id.as_str()),
                    st.dirty,
                )
            };

            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let pop_c = Rc::clone(&populate_inspector);
            let upd_c = Rc::clone(&update_output_limit_buttons);
            let sys_c = system_sidebar_list.clone();
            let stack_c = stack.clone();
            let canvas_c = canvas.clone();
            let apply_selection = move || {
                sys_c.unselect_all();
                let switched_display = {
                    let mut st = state_c.borrow_mut();
                    let diff = st.selected_display_id.as_deref() != Some(disp_id.as_str());
                    if diff {
                        st.selected_display_id = Some(disp_id.clone());
                        st.dirty = false;
                        st.draft_monitors.clear();
                        st.selected_idx = None;
                        st.refresh_from_daemon();
                    }
                    if let Some(prof) = st.preset_profiles.get(&name).cloned() {
                        st.editing_layout = name.clone();
                        st.draft_monitors = prof.monitors;
                        st.selected_idx = if st.draft_monitors.is_empty() {
                            None
                        } else {
                            Some(0)
                        };
                        st.recompute_dirty();
                        if !diff {
                            pop_c(&st);
                            upd_c(st.draft_monitors.len(), st.max_outputs);
                            canvas_c.queue_draw();
                        }
                    }
                    diff
                };
                stack_c.set_visible_child_name("displays");
                if switched_display {
                    sync_c();
                }
            };

            if different_display && is_dirty {
                let sync_cancel = Rc::clone(&sync_ui);
                confirm_discard_unsaved_with_cancel(
                    &window_sel,
                    "Switching displays",
                    apply_selection,
                    move || sync_cancel(),
                );
            } else {
                apply_selection();
            }
        });
    }

    // Sidebar: selecting "Daemon & System" switches right pane to system settings
    {
        let layouts_sidebar_list = layouts_sidebar_list.clone();
        let rebuilding_sidebar = Rc::clone(&rebuilding_sidebar);
        let stack = stack.clone();
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        system_sidebar_list.connect_row_selected(move |_list, maybe_row| {
            if rebuilding_sidebar.get() || maybe_row.is_none() {
                return;
            }
            rebuilding_sidebar.set(true);
            layouts_sidebar_list.unselect_all();
            rebuilding_sidebar.set(false);
            stack.set_visible_child_name("system");
            refresh_probe();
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
            resolve_overlaps(&mut st.draft_monitors, idx, pw, ph);
            let editing = st.editing_layout.clone();
            let mons = st.draft_monitors.clone();
            if let Some(prof) = st.preset_profiles.get_mut(&editing) {
                prof.monitors = mons;
            }
            st.recompute_dirty();
            populate_inspector(&st);
            canvas_ref.queue_draw();
        })
    };

    // Per-row rollback reset handlers (all recompute `dirty` accurately)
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
                st.recompute_dirty();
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
                st.recompute_dirty();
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
                st.recompute_dirty();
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
                st.recompute_dirty();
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

    // Name editing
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
            st.recompute_dirty();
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
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let window = window.clone();
        refresh_btn.connect_clicked(move |_| {
            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let do_refresh = move || {
                {
                    let mut st = state_c.borrow_mut();
                    st.dirty = false;
                    st.refresh_from_daemon();
                }
                sync_c();
                probe_c();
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
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let subtitle_lbl = subtitle_lbl.clone();
        let window = window.clone();
        reload_btn.connect_clicked(move |_| {
            let state_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let sub_c = subtitle_lbl.clone();
            let win_c = window.clone();
            let do_reload = move || {
                let client = state_c.borrow().client.clone();
                let st_done = Rc::clone(&state_c);
                let sync_done = Rc::clone(&sync_c);
                let probe_done = Rc::clone(&probe_c);
                let sub_done = sub_c.clone();
                let win_done = win_c.clone();
                run_async(move || client.reload_config(), move |reload_res| {
                    {
                        let mut st = st_done.borrow_mut();
                        st.dirty = false;
                        st.refresh_from_daemon();
                    }
                    sync_done();
                    probe_done();
                    match reload_res {
                        Ok(msg) => sub_done.set_text(&msg),
                        Err(err) => show_error_dialog(&win_done, "Reload Failed", &err.to_string()),
                    }
                });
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
                    st.recompute_dirty();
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

    // Fill available gaps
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
                st.recompute_dirty();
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
            st.recompute_dirty();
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
            let res = state.borrow_mut().add_monitor();
            if let Err(msg) = res {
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
                        st.recompute_dirty();
                    }
                }
            }
            sync_ui();
        });
    }

    // Save layout profile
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
            let write_path = if !systemd::is_root() {
                VmonConfig::user_config_path().unwrap_or_else(|| read_path.clone())
            } else {
                read_path.clone()
            };
            let base_cfg =
                VmonConfig::from_file(&write_path).or_else(|_| VmonConfig::from_file(&read_path));
            match base_cfg {
                Ok(mut cfg) => {
                    let (target_item, order) = {
                        let st = state.borrow();
                        st.materialize_auto_in_config(&mut cfg);
                        (st.selected_display_item().cloned(), st.layout_order.clone())
                    };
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
                            let reload_res = if is_sys_write {
                                Some(state.borrow().client.reload_config())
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
                                st.cached_config = Some(cfg);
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
                            if let Some(Err(err)) = reload_res {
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

    // Delete layout profile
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
                            show_error_dialog(
                                &win_del,
                                "Delete Failed",
                                &format!("Could not read config:\n{e}"),
                            );
                            return;
                        }
                    };
                    let target_item = state.borrow().selected_display_item().cloned();
                    let disp_idx = target_item
                        .as_ref()
                        .and_then(|item| find_config_display_index(&cfg, item))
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
                        st.cached_config = Some(cfg);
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

    // Sync user config -> /etc/vmon/config.toml & reload daemon (async so Polkit never freezes UI)
    let do_sync_system_config: Rc<dyn Fn()> = {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let subtitle_lbl = subtitle_lbl.clone();
        let install_result_lbl = install_result_lbl.clone();
        let btn_sync_a = btn_sync_system.clone();
        let btn_sync_b = btn_sys_sync_cfg.clone();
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
            btn_sync_a.set_sensitive(false);
            btn_sync_b.set_sensitive(false);
            subtitle_lbl.set_text("Syncing config to system…");
            install_result_lbl.set_text("Waiting for authorization…");

            let client = state.borrow().client.clone();
            let daemon_online = state.borrow().daemon_status.is_some();
            let st_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let sub_c = subtitle_lbl.clone();
            let inst_c = install_result_lbl.clone();
            let win_c = win_sync.clone();

            run_async(
                move || {
                    let sync_res = if systemd::is_root() {
                        systemd::sync_system_config(Path::new(&src_str))
                    } else {
                        systemd::run_self_privileged(&["--privileged-sync-config", &src_str])
                    };
                    match sync_res {
                        Ok(sync_msg) => {
                            let reload_res = if daemon_online {
                                Some(client.reload_config())
                            } else {
                                None
                            };
                            Ok((sync_msg, reload_res))
                        }
                        Err(e) => Err(e.to_string()),
                    }
                },
                move |res| match res {
                    Ok((sync_msg, reload_res)) => {
                        st_c.borrow_mut().refresh_from_daemon();
                        sync_c();
                        probe_c();
                        match reload_res {
                            Some(Err(err)) => {
                                let detail = format!(
                                    "{sync_msg}\n\nLive reload failed (reboot to activate the new daemon/config):\n{err}"
                                );
                                inst_c.set_text(&sync_msg);
                                show_error_dialog(&win_c, "Synced — Reload Failed", &detail);
                            }
                            Some(Ok(reload_msg)) => {
                                let combined = format!("{sync_msg} ({reload_msg})");
                                sub_c.set_text(&combined);
                                inst_c.set_text(&combined);
                            }
                            None => {
                                sub_c.set_text(&sync_msg);
                                inst_c.set_text(&sync_msg);
                            }
                        }
                    }
                    Err(e) => {
                        sync_c();
                        let msg = format!("Config sync failed: {e}");
                        inst_c.set_text(&msg);
                        show_error_dialog(&win_c, "Config Sync Failed", &e);
                    }
                },
            );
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

    // Apply live button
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

    // RAM-Only Test Mode Start / Stop buttons (async)
    {
        let state = Rc::clone(&state);
        let test_sub_lbl = test_sub_lbl.clone();
        let btn_self = btn_test_start.clone();
        btn_test_start.connect_clicked(move |_| {
            let cfg_path = state.borrow().config_path.clone();
            let (dir_str, cfg_str) = match resolve_privileged_paths(&cfg_path) {
                Ok(pair) => pair,
                Err(e) => {
                    test_sub_lbl.set_text(&format!("Failed to start test mode: {e}"));
                    return;
                }
            };
            btn_self.set_sensitive(false);
            test_sub_lbl.set_text("Waiting for authorization…");
            let lbl = test_sub_lbl.clone();
            let btn_done = btn_self.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::start_ram_test(Path::new(&dir_str), Path::new(&cfg_str))
                    } else {
                        systemd::spawn_self_privileged_detached(&[
                            "--privileged-test-start",
                            &dir_str,
                            &cfg_str,
                        ])
                    }
                },
                move |res| {
                    btn_done.set_sensitive(true);
                    match res {
                        Ok(msg) => lbl.set_text(&msg),
                        Err(e) => lbl.set_text(&format!("Failed to start test mode: {e}")),
                    }
                },
            );
        });
    }
    {
        let test_sub_lbl = test_sub_lbl.clone();
        let btn_self = btn_test_stop.clone();
        btn_test_stop.connect_clicked(move |_| {
            btn_self.set_sensitive(false);
            test_sub_lbl.set_text("Waiting for authorization…");
            let lbl = test_sub_lbl.clone();
            let btn_done = btn_self.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::stop_ram_test()
                    } else {
                        systemd::spawn_self_privileged_detached(&["--privileged-test-stop"])
                    }
                },
                move |res| {
                    btn_done.set_sensitive(true);
                    match res {
                        Ok(msg) => lbl.set_text(&msg),
                        Err(e) => lbl.set_text(&format!("Failed to stop test mode: {e}")),
                    }
                },
            );
        });
    }

    // Permanent Service D-Bus buttons (async so Polkit prompts never freeze GTK)
    for (btn, action) in [
        (btn_svc_start, "start"),
        (btn_svc_restart, "restart"),
        (btn_svc_stop, "stop"),
    ] {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let svc_sub_lbl = svc_sub_lbl.clone();
        let svc_controls_c = svc_controls.clone();
        btn.connect_clicked(move |_| {
            svc_controls_c.set_sensitive(false);
            svc_sub_lbl.set_text(&format!("Running service {action}…"));
            let st_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = svc_sub_lbl.clone();
            let ctrls = svc_controls_c.clone();
            run_async(
                move || systemd::control_unit(systemd::PROD_UNIT, action),
                move |res| {
                    ctrls.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            lbl.set_text(&msg);
                            glib::timeout_add_local_once(
                                std::time::Duration::from_millis(600),
                                move || {
                                    st_c.borrow_mut().refresh_from_daemon();
                                    sync_c();
                                    probe_c();
                                },
                            );
                        }
                        Err(e) => lbl.set_text(&format!("Service {action} failed: {e}")),
                    }
                },
            );
        });
    }

    // Boot Enable / Disable + Daemon Reload (async D-Bus + Polkit)
    {
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let boot_sub_lbl = boot_sub_lbl.clone();
        let boot_controls_c = boot_controls.clone();
        btn_boot_enable.connect_clicked(move |_| {
            boot_controls_c.set_sensitive(false);
            boot_sub_lbl.set_text("Enabling on boot…");
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = boot_sub_lbl.clone();
            let ctrls = boot_controls_c.clone();
            run_async(
                move || systemd::enable_unit(systemd::PROD_UNIT),
                move |res| {
                    ctrls.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            lbl.set_text(&msg);
                            probe_c();
                        }
                        Err(e) => lbl.set_text(&format!("Enable failed: {e}")),
                    }
                },
            );
        });
    }
    {
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let boot_sub_lbl = boot_sub_lbl.clone();
        let boot_controls_c = boot_controls.clone();
        btn_boot_disable.connect_clicked(move |_| {
            boot_controls_c.set_sensitive(false);
            boot_sub_lbl.set_text("Disabling boot start…");
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = boot_sub_lbl.clone();
            let ctrls = boot_controls_c.clone();
            run_async(
                move || systemd::disable_unit(systemd::PROD_UNIT),
                move |res| {
                    ctrls.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            lbl.set_text(&msg);
                            probe_c();
                        }
                        Err(e) => lbl.set_text(&format!("Disable failed: {e}")),
                    }
                },
            );
        });
    }
    {
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let boot_sub_lbl = boot_sub_lbl.clone();
        let boot_controls_c = boot_controls.clone();
        btn_daemon_reload.connect_clicked(move |_| {
            boot_controls_c.set_sensitive(false);
            boot_sub_lbl.set_text("Reloading systemd…");
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = boot_sub_lbl.clone();
            let ctrls = boot_controls_c.clone();
            run_async(systemd::reload_daemon, move |res| {
                ctrls.set_sensitive(true);
                match res {
                    Ok(msg) => {
                        lbl.set_text(&msg);
                        probe_c();
                    }
                    Err(e) => lbl.set_text(&format!("Daemon reload failed: {e}")),
                }
            });
        });
    }

    // Permanent Install & Uninstall (async so pkexec & DKMS never freeze GTK)
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let install_result_lbl = install_result_lbl.clone();
        let btn_inst = btn_install_perm.clone();
        let btn_uninst = btn_uninstall_perm.clone();
        btn_install_perm.connect_clicked(move |_| {
            let cfg_path = state.borrow().config_path.clone();
            let (dir_str, cfg_str) = match resolve_privileged_paths(&cfg_path) {
                Ok(pair) => pair,
                Err(e) => {
                    install_result_lbl.set_text(&format!("Install failed: {e}"));
                    return;
                }
            };
            btn_inst.set_sensitive(false);
            btn_uninst.set_sensitive(false);
            install_result_lbl.set_text("Installing permanent files & verifying DKMS…");
            let st_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = install_result_lbl.clone();
            let bi = btn_inst.clone();
            let bu = btn_uninst.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::install_system_files(
                            Path::new(&dir_str),
                            Some(Path::new(&cfg_str)),
                            true,
                        )
                    } else {
                        systemd::run_self_privileged(&["--privileged-install", &dir_str, &cfg_str])
                    }
                },
                move |res| {
                    bi.set_sensitive(true);
                    bu.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            st_c.borrow_mut().refresh_from_daemon();
                            sync_c();
                            probe_c();
                            lbl.set_text(&msg);
                        }
                        Err(e) => lbl.set_text(&format!("Install failed: {e}")),
                    }
                },
            );
        });
    }
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let install_result_lbl = install_result_lbl.clone();
        let btn_inst = btn_install_perm.clone();
        let btn_uninst = btn_uninstall_perm.clone();
        btn_uninstall_perm.connect_clicked(move |_| {
            btn_inst.set_sensitive(false);
            btn_uninst.set_sensitive(false);
            install_result_lbl.set_text("Uninstalling permanent services…");
            let st_c = Rc::clone(&state);
            let sync_c = Rc::clone(&sync_ui);
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = install_result_lbl.clone();
            let bi = btn_inst.clone();
            let bu = btn_uninst.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::uninstall_system_files()
                    } else {
                        systemd::run_self_privileged(&["--privileged-uninstall"])
                    }
                },
                move |res| {
                    bi.set_sensitive(true);
                    bu.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            st_c.borrow_mut().refresh_from_daemon();
                            sync_c();
                            probe_c();
                            lbl.set_text(&msg);
                        }
                        Err(e) => lbl.set_text(&format!("Uninstall failed: {e}")),
                    }
                },
            );
        });
    }

    // GDM-only monitors.xml sync / remove buttons (async)
    {
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let gdm_sub_lbl = gdm_sub_lbl.clone();
        let gdm_controls_c = gdm_controls.clone();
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
            gdm_controls_c.set_sensitive(false);
            gdm_sub_lbl.set_text("Syncing GDM monitors.xml…");
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = gdm_sub_lbl.clone();
            let ctrls = gdm_controls_c.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::sync_gdm_monitors_xml(Path::new(&src_str))
                    } else {
                        systemd::run_self_privileged(&["--privileged-sync-gdm-monitors", &src_str])
                    }
                },
                move |res| {
                    ctrls.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            lbl.set_text(&msg);
                            probe_c();
                        }
                        Err(e) => lbl.set_text(&format!("GDM sync failed: {e}")),
                    }
                },
            );
        });
    }
    {
        let refresh_probe = Rc::clone(&refresh_system_probe_async);
        let gdm_sub_lbl = gdm_sub_lbl.clone();
        let gdm_controls_c = gdm_controls.clone();
        btn_gdm_clear.connect_clicked(move |_| {
            gdm_controls_c.set_sensitive(false);
            gdm_sub_lbl.set_text("Removing GDM monitors.xml…");
            let probe_c = Rc::clone(&refresh_probe);
            let lbl = gdm_sub_lbl.clone();
            let ctrls = gdm_controls_c.clone();
            run_async(
                move || {
                    if systemd::is_root() {
                        systemd::remove_gdm_monitors_xml()
                    } else {
                        systemd::run_self_privileged(&["--privileged-clear-gdm-monitors"])
                    }
                },
                move |res| {
                    ctrls.set_sensitive(true);
                    match res {
                        Ok(msg) => {
                            lbl.set_text(&msg);
                            probe_c();
                        }
                        Err(e) => lbl.set_text(&format!("Remove failed: {e}")),
                    }
                },
            );
        });
    }

    // Save Display & Driver Settings
    {
        let state = Rc::clone(&state);
        let sync_ui = Rc::clone(&sync_ui);
        let settings_layout_names = Rc::clone(&settings_layout_names);
        let dropdown_default_layout = dropdown_default_layout.clone();
        let spin_phys_w = spin_phys_w.clone();
        let spin_phys_h = spin_phys_h.clone();
        let spin_phys_hz = spin_phys_hz.clone();
        let spin_max_outputs = spin_max_outputs.clone();
        let switch_hdr = switch_hdr.clone();
        let switch_auto_mm = switch_auto_mm.clone();
        let entry_monitor_name = entry_monitor_name.clone();
        let entry_output_prefix = entry_output_prefix.clone();
        let switch_auto_passthrough = switch_auto_passthrough.clone();
        let subtitle_lbl = subtitle_lbl.clone();
        let win_settings = window.clone();
        btn_save_settings.connect_clicked(move |_| {
            let names = settings_layout_names.borrow().clone();
            let sel = dropdown_default_layout.selected() as usize;
            let default_layout = names.get(sel).cloned().unwrap_or_default();
            let settings = DisplaySettings {
                default_layout,
                layout_names: names,
                width: spin_phys_w.value().round() as u32,
                height: spin_phys_h.value().round() as u32,
                refresh_hz: spin_phys_hz.value().round() as u32,
                max_outputs: spin_max_outputs.value().round() as u32,
                hdr_enable: switch_hdr.is_active(),
                auto_physical_mm: switch_auto_mm.is_active(),
                monitor_name: entry_monitor_name.text().to_string(),
                output_prefix: entry_output_prefix.text().to_string(),
                auto_passthrough_siblings: switch_auto_passthrough.is_active(),
            };
            let res = state.borrow_mut().save_display_settings(settings);
            sync_ui();
            match res {
                Ok(msg) => subtitle_lbl.set_text(&msg),
                Err(e) => show_error_dialog(&win_settings, "Save Settings Failed", &e),
            }
        });
    }

    // Warn on window close if there are unsaved layout edits
    {
        let state = Rc::clone(&state);
        let force_close = Rc::new(Cell::new(false));
        window.connect_close_request(move |win| {
            if force_close.get() || !state.borrow().dirty {
                return glib::Propagation::Proceed;
            }
            let force_c = Rc::clone(&force_close);
            let win_c = win.clone();
            confirm_discard_unsaved(win, "Closing the window", move || {
                force_c.set(true);
                win_c.close();
            });
            glib::Propagation::Stop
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
    refresh_system_probe_async();
    window.present();
}
