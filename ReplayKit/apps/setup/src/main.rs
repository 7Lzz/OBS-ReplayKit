// OBS ReplayKit setup entry point
#![windows_subsystem = "windows"]

mod apply;
mod asset_bundle;
mod audio;
mod audio_helper;
mod authenticode;
mod bongo_cat;
mod builtin_page;
mod bundled_files;
mod cleanup;
mod config;
mod config_backups;
mod defaults_migration;
mod detached_spawn;
mod display;
mod dock;
mod download;
mod error;
mod fast_exit;
mod ffmpeg_install;
mod gpu_adapters;
mod helper_port;
mod input_overlay;
mod installer;
mod installer_window;
mod keybind;
mod native_plugin;
mod obs;
mod obs_downloader;
mod obs_update_lock;
mod obs_versions;
mod page_progress;
mod path_rewrite;
mod prefs;
mod process_host;
mod recording;
mod runtime_transaction;
mod scheduled_task;
mod setup_cache;
mod setup_instance;
mod setup_locale;
mod setup_log;
mod setup_window;
mod shader_filter;
mod share_window_install;
mod shortcuts;
mod sleep_override;
mod startup;
mod transform;
mod tray_pin;
mod uninstall_window;
mod update;
mod vb_cable;
mod version_info;
mod virtual_display_driver;
mod voicemeeter;
mod webview2_runtime;
mod webview_host;
mod websocket_config;
mod win32;
mod win32_args;
mod win_capture;
mod window_theme;

use std::fs;
use std::panic;

// the modes that run without a setup window or console
fn is_headless_mode(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--update"
            || a == "--cleanup"
            || a == config_backups::CLEAR_FLAG
            || a == "--install-discord-screenshare"
            || a == "--uninstall-discord-screenshare"
    })
}

fn run(args: &[String]) -> i32 {
    if let Some(update_rc) = update::try_run_update_from_argv(args) {
        return update_rc;
    }
    installer_window::run()
}

fn main() {
    win32::harden_dll_search();

    let args: Vec<String> = std::env::args().skip(1).collect();
    // headless dock-button / auto-updater modes detach from any inherited console so a dying parent cant kill them partway thru an install (see fast_exit::detach_from_console); the normal run is a windows app with no console at all.
    if is_headless_mode(&args) {
        fast_exit::detach_from_console();
    }

    let headless = is_headless_mode(&args);
    let rc = match panic::catch_unwind(panic::AssertUnwindSafe(|| run(&args))) {
        Ok(code) => code,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unexpected panic".to_string()
            };
            setup_log::line(&format!("FATAL: {msg}"));
            let mut log_path = None;
            if let Some(dir) = win32::current_exe_path().parent() {
                let candidate = dir.join("OBSReplayKit-error.log");
                if fs::write(&candidate, msg.as_bytes()).is_ok() {
                    log_path = Some(candidate);
                }
            }
            if log_path.is_none() {
                log_path = Some(setup_log::path());
            }
            // headless modes have no ui and their record is the log file; the windowed run surfaces the failure in a dialog.
            if !headless {
                installer_window::show_fatal_error(&msg, log_path.as_deref());
            }
            1
        }
    };

    asset_bundle::cleanup();
    fast_exit::fast_exit_now(rc);
}
