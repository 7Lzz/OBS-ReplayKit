// windows entry for the normal (non-headless) run: ensure the evergreen webview2 runtime (webview2_runtime::ensure downloads it when missing), then hand off to setup_window.
use crate::setup_instance;
use crate::setup_locale::{self, Text};
use crate::setup_window::SetupWindow;
use crate::webview2_runtime;
use crate::win32;
use std::path::Path;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
use windows::core::PCWSTR;

// shared shape for a running install/cleanup progress view: PageProgress for the setup and uninstall windows, update::CleanupProgress for the headless modes and the log-only one of obs_downloader, so the apply flow and cleanup::run_cleanup run from any caller
pub trait InstallProgress {
    fn set_total_steps(&mut self, n: usize);
    fn issues(&self) -> &[String];
    fn render(&mut self, completed: usize, title: &Text, detail: &Text, state: &str);
    fn log_line(&mut self, message: &str);
    fn add_issue(&mut self, message: &Text);
    // fine-grained progress inside the step currently being rendered, fraction 0..1 -- lets the bar move during the one long step (the OBS download) instead of sitting still. no-op for the headless reporters.
    fn sub_progress(&mut self, fraction: f64, detail: &str);
}

pub fn run() -> i32 {
    let Some(_instance) = setup_instance::try_take() else {
        setup_instance::show_open_window();
        return 0;
    };
    if !webview2_runtime::ensure(None) {
        show_fatal_error(
            &setup_locale::message("setup.obsReplaykitSetupNeedsTheMicrosoft", &[]),
            None,
        );
        return 1;
    }
    SetupWindow::run_modal()
}

pub fn show_fatal_error(_details: &str, log_path: Option<&Path>) {
    let mut msg = setup_locale::message("setup.obsReplaykitSetupHitAnUnexpected", &[]);
    if let Some(lp) = log_path
        && !lp.as_os_str().is_empty()
    {
        msg.push_str("\n\n");
        msg.push_str(&setup_locale::message(
            "setup.detailsWereWrittenToPath",
            &[("path", &lp.display().to_string())],
        ));
    }
    let title = setup_locale::message("setup.windowTitle", &[]);
    let wmsg = win32::wide(&msg);
    let wtitle = win32::wide(&title);
    unsafe {
        let _ = MessageBoxW(
            Some(HWND::default()),
            PCWSTR(wmsg.as_ptr()),
            PCWSTR(wtitle.as_ptr()),
            MB_ICONERROR,
        );
    }
}
