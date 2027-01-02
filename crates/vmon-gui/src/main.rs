mod canvas;
mod dialogs;
mod state;
mod ui;

use std::ffi::OsString;
use std::path::PathBuf;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::Application;

use vmon_core::config::VmonConfig;
use vmon_core::systemd;

pub const APP_ID: &str = "io.github.wayland_virtual_monitors.VmonGui";

fn run_privileged_cli(args: &[OsString]) -> Option<glib::ExitCode> {
    let cmd = args.get(1)?.to_str()?;
    if cmd == "--version" || cmd == "-V" {
        println!("vmon-gui {}", env!("CARGO_PKG_VERSION"));
        return Some(glib::ExitCode::SUCCESS);
    }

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
                    return Some(glib::ExitCode::FAILURE);
                }
            },
        };
        let cfg_path = args.get(3).map(PathBuf::from);
        if !bin_dir.is_absolute() || !bin_dir.is_dir() {
            eprintln!("invalid binary directory: {}", bin_dir.display());
            return Some(glib::ExitCode::FAILURE);
        }
        if let Some(ref cp) = cfg_path {
            if !cp.is_absolute() || !cp.is_file() {
                eprintln!("invalid config path: {}", cp.display());
                return Some(glib::ExitCode::FAILURE);
            }
        }
        return Some(
            match systemd::install_system_files(&bin_dir, cfg_path.as_deref(), true) {
                Ok(msg) => {
                    println!("{msg}");
                    glib::ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    glib::ExitCode::FAILURE
                }
            },
        );
    }

    if cmd == "--privileged-uninstall" {
        return Some(match systemd::uninstall_system_files() {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    if cmd == "--privileged-test-start" {
        let bin_dir = match args.get(2) {
            Some(s) => PathBuf::from(s),
            None => match std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            {
                Some(d) => d,
                None => {
                    eprintln!("missing binary directory and could not resolve current_exe");
                    return Some(glib::ExitCode::FAILURE);
                }
            },
        };
        let cfg_path = args
            .get(3)
            .map(PathBuf::from)
            .unwrap_or_else(VmonConfig::find_default_path);
        if !bin_dir.is_absolute() || !bin_dir.is_dir() {
            eprintln!("invalid binary directory: {}", bin_dir.display());
            return Some(glib::ExitCode::FAILURE);
        }
        if !cfg_path.is_absolute() || !cfg_path.is_file() {
            eprintln!("invalid config path: {}", cfg_path.display());
            return Some(glib::ExitCode::FAILURE);
        }
        return Some(match systemd::start_ram_test(&bin_dir, &cfg_path) {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    if cmd == "--privileged-test-stop" {
        return Some(match systemd::stop_ram_test() {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    if cmd == "--privileged-sync-config" {
        let Some(src_arg) = args.get(2) else {
            eprintln!("missing source config.toml path");
            return Some(glib::ExitCode::FAILURE);
        };
        let src_path = PathBuf::from(src_arg);
        if !src_path.is_absolute() || !src_path.is_file() {
            eprintln!("invalid config.toml path: {}", src_path.display());
            return Some(glib::ExitCode::FAILURE);
        }
        return Some(match systemd::sync_system_config(&src_path) {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    if cmd == "--privileged-sync-gdm-monitors" {
        let Some(src_arg) = args.get(2) else {
            eprintln!("missing source monitors.xml path");
            return Some(glib::ExitCode::FAILURE);
        };
        let src_path = PathBuf::from(src_arg);
        if !src_path.is_absolute() || !src_path.is_file() {
            eprintln!("invalid monitors.xml path: {}", src_path.display());
            return Some(glib::ExitCode::FAILURE);
        }
        return Some(match systemd::sync_gdm_monitors_xml(&src_path) {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    if cmd == "--privileged-clear-gdm-monitors" {
        return Some(match systemd::remove_gdm_monitors_xml() {
            Ok(msg) => {
                println!("{msg}");
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                glib::ExitCode::FAILURE
            }
        });
    }

    None
}

fn main() -> glib::ExitCode {
    // Use `args_os()` so non-UTF-8 arguments never panic before GTK handles them.
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = run_privileged_cli(&args) {
        return code;
    }

    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(ui::build_ui);
    app.run()
}
