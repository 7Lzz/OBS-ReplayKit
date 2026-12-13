#![recursion_limit = "512"]
// entry point: a normal launch binds the loopback listener and runs the accept loop; hidden CLI modes (--host-info, --prepare-theme, --relaunch-obs, --restart-obs, --playback-wake, --transcode-poll, --update-watchdog, --update-startup-check, --update-window) run one job and exit. exports RunHelper for both the thin OBSReplayKit.exe stub and the OBS role host.
#[allow(dead_code)]
pub use replaykit_shared::values as shared_values;

pub mod audio;
pub mod clips;
pub mod config;
pub mod discord;
pub mod done_popups;
pub mod editor;
pub mod fonts;
pub mod games;
pub mod hooks;
pub mod http;
pub mod locales;
pub mod log;
pub mod notifications;
pub mod obs_process;
pub mod obs_request;
pub mod parent_watchdog;
pub mod pipe_client;
pub mod playback_wake;
pub mod process_args;
pub mod process_host;
pub mod quick_actions;
pub mod sdk;
pub mod settings;
pub use replaykit_shared as shared;
pub mod state;
pub mod storage;
pub mod update;
pub mod upload;
pub mod win32;
pub mod winhttp;

use chrono::Utc;
use serde_json::json;
use shared::state_layout;
use replaykit_shared::helper_endpoint;
use state::{constants, state};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Once;
use std::sync::atomic::Ordering;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Shell::CommandLineToArgvW;
use windows::core::PCWSTR;

fn install_crash_reporter() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log::write_crash_report("helper_unhandled_panic", &info.to_string(), true);
            prev(info);
        }));
    });
}

fn parse_wide_command_line(cmd: *const u16) -> Vec<String> {
    if cmd.is_null() {
        return Vec::new();
    }
    let mut argc: i32 = 0;
    let argv = unsafe { CommandLineToArgvW(PCWSTR(cmd), &mut argc) };
    if argv.is_null() || argc <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(argc as usize);
    for i in 0..(argc as usize) {
        let p = unsafe { *argv.add(i) };
        if p.is_null() {
            continue;
        }
        let mut len = 0usize;
        unsafe {
            while *p.0.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(p.0, len);
            out.push(OsString::from_wide(slice).to_string_lossy().into_owned());
        }
    }
    unsafe {
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(argv as _)));
    }
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn RunHelper(command_line: *const u16) -> i32 {
    let args = parse_wide_command_line(command_line);
    run_args(&args)
}

pub fn get_named_arg<'a>(args: &'a [String], name: &str) -> &'a str {
    for i in 0..args.len().saturating_sub(1) {
        if args[i].eq_ignore_ascii_case(name) {
            return &args[i + 1];
        }
    }
    ""
}

pub fn run_args(args: &[String]) -> i32 {
    install_crash_reporter();
    let mut rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let hosted = rest.first().is_some_and(|a| a == "--replaykit-helper");
    process_host::set_hosted(hosted);
    if hosted {
        rest = &rest[1..];
    }

    if rest.len() == 1 && rest[0] == "--host-info" {
        let info = json!({
            "hosted": process_host::hosted(),
            "helperRoot": constants::helper_root().to_string_lossy().to_string(),
            "grouped": process_host::grouped(),
            "assembly": process_host::helper_executable().to_string_lossy().to_string(),
            "command": process_host::command_line(&["--host-info"]),
            "runtime": "rust",
        });
        println!("{info}");
        return 0;
    }

    if rest.len() == 1 && rest[0].eq_ignore_ascii_case("--prepare-theme") {
        let mut cfg = serde_json::Map::new();
        cfg.insert("scriptDir".into(), json!(constants::helper_root().to_string_lossy().to_string()));
        state().config.lock().unwrap_or_else(|e| e.into_inner()).config = cfg;
        let raw = serde_json::Value::Object(config::read_settings_raw());
        settings::themes_prepare_for_launch(&raw);
        return 0;
    }

    if !rest.is_empty() && rest[0] == obs_process::RELAUNCH_MODE {
        let mut cfg = serde_json::Map::new();
        cfg.insert("scriptDir".into(), json!(constants::helper_root().to_string_lossy().to_string()));
        state().config.lock().unwrap_or_else(|e| e.into_inner()).config = cfg;
        return obs_process::run_relauncher(get_named_arg(rest, "-ObsPath"), get_named_arg(rest, "-ObsPid"));
    }

    if !rest.is_empty() && rest[0] == obs_process::RESTART_MODE {
        let mut cfg = serde_json::Map::new();
        cfg.insert("scriptDir".into(), json!(constants::helper_root().to_string_lossy().to_string()));
        state().config.lock().unwrap_or_else(|e| e.into_inner()).config = cfg;
        return obs_process::run_restart(
            get_named_arg(rest, "-ObsPid"),
            get_named_arg(rest, "-ObsWindow"),
            get_named_arg(rest, "-ObsStarted"),
            get_named_arg(rest, "-CloseTicket"),
        );
    }

    if rest.len() == 1 && rest[0] == playback_wake::MODE {
        return playback_wake::run_holder();
    }

    if !rest.is_empty() && rest[0].eq_ignore_ascii_case("--transcode-poll") {
        return upload::run_transcode_poll(rest);
    }

    if !rest.is_empty() && rest[0].eq_ignore_ascii_case("--update-watchdog") {
        return update::run_update_watchdog(rest);
    }

    if !rest.is_empty() && rest[0].eq_ignore_ascii_case("--update-startup-check") {
        return run_update_startup_check();
    }

    if !rest.is_empty() && rest[0].eq_ignore_ascii_case("--update-window") {
        // the port is the one the running helper wrote; older callers may still pass -Port, which is accepted and ignored
        return update::run_update_prompt_window(
            get_named_arg(rest, "-Version"),
            helper_endpoint::current_port(),
            get_named_arg(rest, "-BgColor"),
        );
    }

    run_server(rest)
}

// named system mutex held for this process's lifetime so a second helper bails out immediately instead of fighting over the port; the OS releases the mutex automatically on process exit either way
struct SingletonMutex(HANDLE);

impl SingletonMutex {
    fn acquire() -> Result<Option<Self>, String> {
        let name = win32::to_wide(r"Local\OBSReplayKit_Helper_Singleton");
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
            .map_err(|_| locales::message("helper.cannotEstablishExclusiveHelperOwnership", &[]))?;
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        let owned = wait.0 == 0 || wait.0 == 0x00000080; // WAIT_OBJECT_0 | WAIT_ABANDONED
        if !owned {
            unsafe { let _ = CloseHandle(handle); }
            log::write("Another helper owns the singleton; leaving that instance running.");
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}

impl Drop for SingletonMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn write_startup_status(config_path: &str, status: &str, message: &str) {
    if config_path.trim().is_empty() {
        return;
    }
    // diagnosis only and read by nothing, so it lives with the logs and not in the install folder
    let dir = constants::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("helper_startup_status.json");
    let data = json!({
        "state": status,
        "message": message,
        "pid": std::process::id(),
        "parentPid": parent_watchdog::get_parent_pid(),
        "parentName": parent_watchdog::parent_name(),
        "at": Utc::now().to_rfc3339(),
    });
    let _ = std::fs::write(&path, data.to_string());
}

// true unless the user has explicitly turned the setting off -- read fresh so a toggle takes effect within one sweep interval, no restart. fail-safe to true (suppress) if the settings file is momentarily unreadable.
fn crash_popup_suppressed() -> bool {
    config::read_settings_raw()
        .get("disableObsCrashPopup")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

fn run_update_startup_check() -> i32 {
    for attempt in 0..6 {
        // read again on every attempt, since this check can start before the helper has bound its port
        let origin = helper_endpoint::origin(helper_endpoint::current_port());
        let check_url = format!("{origin}/update/startup-check");
        match winhttp::request("GET", &check_url, &[("Origin", &origin)], None, 30_000) {
            Ok(resp) if resp.status < 400 => {
                if let Ok(data) = serde_json::from_str::<serde_json::Value>(&resp.text()) {
                    if data.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
                        || data.get("prompt").and_then(serde_json::Value::as_bool) != Some(true)
                    {
                        return 0;
                    }
                    // the update route retains the download-size, GitHub HTTPS, and SHA-256 verification gates; the startup worker only skips the Install/Later prompt before invoking it
                    let apply_url = format!("{origin}/update/apply?automatic=1");
                    match winhttp::request("POST", &apply_url, &[("Origin", &origin)], None, 180_000) {
                        Ok(aresp) if aresp.status < 400 => {
                            if let Ok(res) = serde_json::from_str::<serde_json::Value>(&aresp.text()) {
                                if res.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                                    let msg = res.get("message").and_then(serde_json::Value::as_str).unwrap_or("unknown error");
                                    log::write(&format!("Automatic update did not start: {msg}"));
                                }
                                return 0;
                            }
                            log::write(&format!("Startup update check attempt {} failed: invalid apply response JSON", attempt + 1));
                        }
                        Ok(aresp) => log::write(&format!("Startup update check attempt {} apply HTTP {}", attempt + 1, aresp.status)),
                        Err(e) => log::write(&format!("Startup update check attempt {} apply failed: {e}", attempt + 1)),
                    }
                } else {
                    log::write(&format!("Startup update check attempt {} failed: invalid JSON", attempt + 1));
                }
            }
            Ok(resp) => log::write(&format!("Startup update check attempt {} HTTP {}", attempt + 1, resp.status)),
            Err(e) => log::write(&format!("Startup update check attempt {} failed: {e}", attempt + 1)),
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    1
}

fn run_server(args: &[String]) -> i32 {
    let config_path = get_named_arg(args, "-ConfigPath");
    if config_path.trim().is_empty() {
        eprintln!("Missing required -ConfigPath argument.");
        return 1;
    }
    let _singleton = match SingletonMutex::acquire() {
        Ok(Some(m)) => m,
        Ok(None) => return 0,
        Err(e) => {
            write_startup_status(config_path, "failed", &e);
            log::write_crash_report("helper_failure", &e, true);
            return 1;
        }
    };

    write_startup_status(config_path, "starting", "");
    state().config.lock().unwrap_or_else(|e| e.into_inner()).config_path = PathBuf::from(config_path);
    config::load_config();
    config::clear_logs_at_startup();

    state_layout::run(&config::get_replaykit_root(), log::write);
    settings::keep_legacy_default_clip_dir();
    upload::clear_stale_compressed_temp_files();
    editor::voiceover_remove_abandoned_takes();
    update::clear_stale_update_folders();

    let (listener, port) = match http::server::bind_first_free() {
        Ok(bound) => bound,
        Err(e) => {
            let msg = e.to_string();
            write_startup_status(config_path, "failed", &msg);
            log::write_crash_report("helper_failure", &msg, true);
            return 1;
        }
    };
    // the plugin finds the helper only through this file, so a helper that cannot write it stops with the reason instead of listening where nothing looks
    let endpoint = helper_endpoint::Endpoint { port, pid: std::process::id() };
    if let Err(e) = helper_endpoint::write_endpoint(endpoint) {
        let msg = format!("Cannot write the helper port file {}: {e}", helper_endpoint::port_file().display());
        write_startup_status(config_path, "failed", &msg);
        log::write_crash_report("helper_failure", &msg, true);
        return 1;
    }
    write_startup_status(config_path, "ready", "");
    log::write(&format!("ReplayKit helper listening on http://{}:{port}", constants::HOST_ADDR));

    pipe_client::start();
    if games::recognition_on() {
        games::refresh_steam_games();
    }

    let is_admin = win32::is_admin();
    parent_watchdog::resolve();
    log::write(&format!(
        "Helper PID={} admin={} parent={} ({})",
        std::process::id(),
        is_admin,
        parent_watchdog::get_parent_pid(),
        parent_watchdog::parent_name()
    ));
    parent_watchdog::open_handle();
    notifications::forget("obs-close-timeout");

    let job = win32::create_kill_on_close_job();
    if job != 0 {
        log::write("Job object created (kill-on-close); workers will be auto-terminated on helper exit.");
    } else {
        log::write("warn: CreateJobObject returned NULL -- worker cleanup will rely on parent-PID watchdog only.");
    }

    // accept requests immediately while startup chores run in the background
    let accept_handle = std::thread::Builder::new()
        .name("accept".into())
        .spawn(move || {
            let r = http::server::run_accept_loop(listener, port, true);
            state().shutdown.store(true, Ordering::Relaxed);
            r
        })
        .ok();

    discord::discord_projector_start_keep_alive();
    upload::restore_auth_at_startup();
    settings::apply_app_icon_at_startup();
    settings::ensure_obs_recording_folder_at_startup();
    settings::ensure_obs_video_matches_settings_at_startup();
    settings::ensure_recording_audio_programs_at_startup();
    settings::check_bongo_cat_at_startup();
    upload::resume_transcode_polls_at_startup();
    upload::ensure_toast_registered();
    settings::themes_ensure_obs_in_sync(&settings::read_settings());

    // OBS's "did not properly shut down" prompt fires from a leftover .sentinel\run_* before any module or this helper loads, so the current launch can't be caught -- but sweeping the file while we run means a hard crash / power loss leaves nothing behind and the next launch is clean. OBS writes its sentinel once at startup and never recreates it, so the 30s repeat is insurance for a helper that started before OBS wrote the file.
    std::thread::spawn(|| {
        if crash_popup_suppressed() {
            obs_process::clear_crash_sentinel();
        }
        while !state().is_shutdown() {
            for _ in 0..30 {
                if state().is_shutdown() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            if crash_popup_suppressed() {
                obs_process::clear_crash_sentinel();
            }
        }
    });

    update::setup_exe_check_at_startup();
    update::start_polling();
    update::obs_update_start();
    clips::clip_folder_worker_start();
    clips::deleted_history_start();
    clips::saved_clip_worker_start();
    discord::discord_presence_start();
    discord::discord_stream_start();

    // the probe of the encoders waits until OBS and its pages have started, since its test encodes compete with them for the machine; a compress or save that needs the encoders before then runs the probe itself
    let _ = std::thread::Builder::new()
        .name("encoder-probe".into())
        .spawn(|| {
            for _ in 0..15 {
                if state().is_shutdown() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            if !state().is_shutdown() {
                let _ = storage::get_helper_capabilities();
            }
        });

    let res = accept_handle
        .and_then(|h| h.join().ok())
        .unwrap_or(Ok(()));

    update::stop_polling();
    pipe_client::stop();
    clips::stop_clip_folder_watcher();
    audio::mic_test_stop();
    playback_wake::release_all();
    if parent_watchdog::parent_died() && crash_popup_suppressed() {
        obs_process::clear_crash_sentinel();
    }
    if job != 0 {
        win32::close_handle(job);
    }
    match res {
        Ok(()) => 0,
        Err(e) => {
            let msg = format!("{}: {e}", locales::message("helper.helperAcceptLoopFailed", &[]));
            log::write_crash_report("helper_accept_loop", &msg, true);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn shared_values_loaded() {
        assert_eq!(shared_values::HELPER_ENDPOINT_HOST, "127.0.0.1");
        assert_eq!(shared_values::HELPER_ENDPOINT_PORT, 8767);
        assert_eq!(shared_values::IPC_PIPE_NAME, "OBSReplayKitIpc");
        assert!(shared_values::SUPPORTED_LOCALES.contains(&"en-US"));
        assert!(!shared_values::STATE_OLD_PLACES.is_empty());
    }

    #[test]
    fn host_and_origin_gate_enforced() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((stream, _)) = listener.accept() {
                    http::connection::handle_connection(stream, port);
                }
            }
        });

        let send = |raw: &str| -> String {
            let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            s.write_all(raw.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            resp
        };

        let r1 = send("GET /status HTTP/1.1\r\nHost: evil.example\r\n\r\n");
        assert!(r1.starts_with("HTTP/1.1 403 Forbidden"));

        let r2 = send(&format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: same-site\r\n\r\n"
        ));
        assert!(r2.starts_with("HTTP/1.1 403 Forbidden"));

        let r3 = send(&format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\r\n"
        ));
        assert!(r3.starts_with("HTTP/1.1 200 OK"));
        assert!(r3.contains("\"streamableSignedIn\""));

        srv.join().unwrap();
    }

    #[test]
    fn quick_actions_validation() {
        let bad = quick_actions::set("nope", "{}");
        assert_eq!(bad["ok"], false);
        let ok = quick_actions::set(
            "clips",
            r#"{"actions":[{"id":"render","label":"Render","icon":"action/save","disabled":false}]}"#,
        );
        assert_eq!(ok["ok"], true);
        let list = quick_actions::get("clips");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["id"], "render");
    }

    #[test]
    fn process_args_quoting() {
        assert_eq!(process_args::quote("simple"), "simple");
        assert_eq!(process_args::quote("a b"), "\"a b\"");
        assert_eq!(process_args::quote(r#"C:\path with space\"#), r#""C:\path with space\\""#);
    }

    #[test]
    fn dpapi_roundtrip() {
        let plain = b"replaykit-secret-test-123";
        let enc = win32::dpapi_protect(plain).unwrap();
        assert_ne!(enc.as_slice(), plain);
        let dec = win32::dpapi_unprotect(&enc).unwrap();
        assert_eq!(dec.as_slice(), plain);
    }
}
