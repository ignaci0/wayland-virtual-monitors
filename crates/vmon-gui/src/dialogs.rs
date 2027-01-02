use std::sync::mpsc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CssProvider, Label, Orientation, PolicyType,
    ScrolledWindow,
};

/// Run blocking work (Polkit/pkexec, D-Bus, modinfo, lspci) on a background OS thread and deliver
/// the result back onto the GTK4 main loop without freezing the UI.
pub fn run_async<T, F, C>(work: F, on_done: C)
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
    C: FnOnce(T) + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    let mut on_done = Some(on_done);
    glib::timeout_add_local(Duration::from_millis(35), move || match rx.try_recv() {
        Ok(val) => {
            if let Some(cb) = on_done.take() {
                cb(val);
            }
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
    });
}

pub fn show_error_dialog(parent: &ApplicationWindow, title: &str, details: &str) {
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
    dialog.set_default_widget(Some(&close_btn));
    GtkWindowExt::set_focus(&dialog, Some(&close_btn));
    {
        let close_for_map = close_btn.clone();
        let msg_for_map = msg.clone();
        dialog.connect_map(move |_| {
            close_for_map.grab_focus();
            msg_for_map.select_region(0, 0);
        });
    }
    dialog.present();
    close_btn.grab_focus();
    msg.select_region(0, 0);
}

pub fn confirm_destructive_action(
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

pub fn confirm_unmanage_gpu(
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

pub fn show_last_gpu_dialog(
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

pub fn confirm_discard_unsaved(
    parent: &ApplicationWindow,
    action_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    confirm_discard_unsaved_with_cancel(parent, action_label, on_confirm, || {});
}

pub fn confirm_discard_unsaved_with_cancel(
    parent: &ApplicationWindow,
    action_label: &str,
    on_confirm: impl Fn() + 'static,
    on_cancel: impl Fn() + 'static,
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
    cancel_btn.connect_clicked(move |_| {
        dlg_cancel.close();
        on_cancel();
    });

    let dlg_ok = dialog.clone();
    discard_btn.connect_clicked(move |_| {
        dlg_ok.close();
        on_confirm();
    });

    dialog.set_child(Some(&vbox));
    dialog.present();
}

pub fn install_css() {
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
