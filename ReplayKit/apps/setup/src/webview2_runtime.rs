// the modern setup window (setup_window.rs) needs the evergreen webview2 runtime. it ships on every win11 and most win10 boxes; when it is missing this downloads microsofts ~1.8 mb evergreen bootstrapper and runs it silently, the same "fetch a dependency during setup" shape obs_downloader uses for obs itself. nothing is bundled.
use crate::authenticode;
use crate::download;
use crate::win32;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
use webview2_com::take_pwstr;
use windows::core::{PCWSTR, PWSTR};

// microsofts stable evergreen bootstrapper link -- redirects to the current MicrosoftEdgeWebview2Setup.exe.
const BOOTSTRAPPER_URL: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
const MAX_BOOTSTRAPPER_BYTES: i64 = 16 * 1024 * 1024;
const INSTALL_TIMEOUT_SECS: u64 = 5 * 60;
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn is_available() -> bool {
    let mut ver = PWSTR::null();
    let res = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut ver) };
    if res.is_ok() && !ver.is_null() {
        !take_pwstr(ver).is_empty()
    } else {
        false
    }
}

// returns true once the runtime is present. log_sink is optional (None before the window exists).
pub fn ensure(mut log_sink: Option<&mut dyn FnMut(&str)>) -> bool {
    let mut log = |m: &str| {
        if let Some(ref mut sink) = log_sink {
            sink(m);
        }
    };
    if is_available() {
        return true;
    }

    log("WebView2 runtime not found; downloading it from Microsoft...");
    let work_dir = match win32::create_temp_subdirectory("ReplayKit-webview2-") {
        Ok(d) => d,
        Err(e) => {
            log(&format!("Could not install the WebView2 runtime: {e}"));
            return false;
        }
    };
    let bootstrapper = work_dir.join("MicrosoftEdgeWebview2Setup.exe");
    let ok = (|| -> bool {
        if !download_bootstrapper(BOOTSTRAPPER_URL, &bootstrapper, &mut log) {
            return false;
        }
        if !authenticode::is_microsoft_signed(&bootstrapper, Some(&mut log)) {
            return false;
        }
        if !run_silent(&bootstrapper, &mut log) {
            return false;
        }
        let available = is_available();
        log(if available {
            "WebView2 runtime installed."
        } else {
            "WebView2 runtime install finished but the runtime is still not detected."
        });
        available
    })();
    let _ = fs::remove_dir_all(&work_dir);
    ok
}

fn download_bootstrapper(url: &str, dst: &Path, log: &mut dyn FnMut(&str)) -> bool {
    match download::save(
        url,
        dst,
        MAX_BOOTSTRAPPER_BYTES,
        Duration::from_secs(5 * 60),
        0,
        None,
        None,
    ) {
        Ok(()) => {
            let done = fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
            log(&format!(
                "WebView2 bootstrapper downloaded ({} KB).",
                done / 1024
            ));
            true
        }
        Err(e) => {
            log(&format!("Could not install the WebView2 runtime: {e}"));
            false
        }
    }
}

// the bootstrapper is a signed microsoft binary from a microsoft link; /silent /install pulls + installs the per-machine runtime (the setup exe is already elevated, app.manifest).
fn run_silent(bootstrapper: &Path, log: &mut dyn FnMut(&str)) -> bool {
    let mut cmd = Command::new(bootstrapper);
    cmd.args(["/silent", "/install"])
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(dir) = bootstrapper.parent() {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(&format!("Could not start the WebView2 runtime installer: {e}"));
            return false;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(INSTALL_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code().unwrap_or(0);
                if code != 0 {
                    log(&format!("WebView2 runtime installer exit code {code}"));
                }
                return true;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    log("WebView2 runtime installer did not finish within 5 minutes.");
                    return false;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                log(&format!("Could not start the WebView2 runtime installer: {e}"));
                return false;
            }
        }
    }
}
