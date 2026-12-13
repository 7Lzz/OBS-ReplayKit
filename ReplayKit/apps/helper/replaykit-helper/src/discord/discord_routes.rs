// http routes for discord share preview, projector, cover card and driver install
use crate::discord::{discord_projector, discord_stream_worker, share_cover, share_window};
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::log;
use crate::obs_request;
use crate::process_args;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, REPLAYKIT_FOLDER_SETUP_EXE,
};
use crate::state::constants;
use crate::win32;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    if path.starts_with("/share/cover") {
        return handle_cover(r, &path);
    }

    match path.as_str() {
        "/share-preview" => {
            if r.method() == "GET" {
                let state_val = if r.q("quick", "") == "1" {
                    crate::discord::get_share_preview_flags_compat()
                } else {
                    get_share_preview_state(true)
                };
                response::send_json(r.stream, 200, &state_val);
                return Some(false);
            }
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let body = r.body().trim();
            if body.is_empty() {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("screenshare.missingSharePreviewBody", &[]) }),
                );
                return Some(false);
            }
            let incoming = match serde_json::from_str::<Value>(body) {
                Ok(v) => v,
                Err(e) => {
                    response::send_json(r.stream, 400, &json!({ "ok": false, "message": e.to_string() }));
                    return Some(false);
                }
            };
            let Some(enabled) = incoming.get("enabled").and_then(Value::as_bool) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("screenshare.sharePreviewEnabledMustBeA", &[]) }),
                );
                return Some(false);
            };
            let result = set_share_preview_enabled(enabled);
            let code = if result.get("ok").and_then(Value::as_bool) == Some(true) { 200 } else { 503 };
            response::send_json(r.stream, code, &result);
            Some(false)
        }
        "/projector-inspect" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &discord_projector::inspect(None, ""));
            Some(false)
        }
        "/projector-repark" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &discord_projector::repark(None, ""));
            Some(false)
        }
        "/install-discord-screenshare" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match run_discord_screenshare_mode(true) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(msg) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg })),
            }
            Some(false)
        }
        "/uninstall-discord-screenshare" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            match run_discord_screenshare_mode(false) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(msg) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg })),
            }
            Some(false)
        }
        _ => None,
    }
}

fn images_and_videos_filter() -> String {
    format!(
        "{}|*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.mp4;*.m4v;*.mov;*.mkv;*.webm|{}|*.*",
        locales::message("common.imagesAndVideos", &[]),
        locales::message("helper.allFiles", &[])
    )
}

fn audio_filter() -> String {
    format!(
        "{}|*.mp3;*.wav;*.ogg;*.oga;*.opus;*.flac;*.m4a;*.aac;*.wma;*.aif;*.aiff;*.mka;*.mp2;*.ac3;*.amr;*.au;*.caf;*.webm;*.mp4;*.mov;*.mkv|{}|*.*",
        locales::message("helper.audioFiles", &[]),
        locales::message("helper.allFiles", &[])
    )
}

fn handle_cover(r: &mut RouteRequest<'_>, path: &str) -> Option<bool> {
    if path == "/share/cover/state" && r.method() == "GET" {
        response::send_json(r.stream, 200, &share_cover::status());
        return Some(false);
    }
    if path == "/share/cover/image.png" && r.method() == "GET" {
        let img = share_cover::image_path();
        if !img.is_file() {
            response::send_plain(r.stream, 404, "no image picked");
            return Some(false);
        }
        let headers = response::no_store_headers(&[
            ("Content-Type", "image/png"),
            ("Cache-Control", "no-store"),
        ]);
        let _ = response::send_file(r.stream, 200, "OK", &headers, &img);
        return Some(false);
    }
    if path == "/share/cover/video.mp4" && r.method() == "GET" {
        let vid = share_cover::current_video_path();
        return Some(response::serve_ranged_file(r.stream, r.req, vid.as_deref(), "video/mp4"));
    }
    if r.method() != "POST" {
        response::send_plain(r.stream, 405, "POST required");
        return Some(false);
    }

    let mut result = match path {
        "/share/cover/media" => {
            let picked = crate::hooks::pick_path(false, &images_and_videos_filter(), "");
            if picked.is_empty() {
                response::send_json(r.stream, 200, &json!({ "ok": true, "changed": false }));
                return Some(false);
            }
            let mut res = share_cover::import_media(std::path::Path::new(&picked));
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                let bg = res
                    .get("background")
                    .and_then(Value::as_str)
                    .unwrap_or("theme")
                    .to_string();
                match set_cover_setting("share_cover_background", &bg, &[]) {
                    Ok(saved) => {
                        if let Some(obj) = res.as_object_mut() {
                            obj.insert("settings".into(), saved);
                        }
                    }
                    Err(e) => {
                        response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                        return Some(false);
                    }
                }
            }
            res
        }
        "/share/cover/media/remove" => {
            share_cover::remove(&share_cover::image_path());
            if let Err(e) = share_cover::remove_video() {
                response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                return Some(false);
            }
            match set_cover_setting("share_cover_background", "theme", &["image", "video"]) {
                Ok(saved) => json!({ "ok": true, "settings": saved }),
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                    return Some(false);
                }
            }
        }
        "/share/cover/sound" => {
            let picked = crate::hooks::pick_path(false, &audio_filter(), "");
            if picked.is_empty() {
                response::send_json(r.stream, 200, &json!({ "ok": true, "changed": false }));
                return Some(false);
            }
            let mut res = share_cover::import_sound(std::path::Path::new(&picked));
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                match set_cover_setting("share_cover_sound", "custom", &[]) {
                    Ok(saved) => {
                        if let Some(obj) = res.as_object_mut() {
                            obj.insert("settings".into(), saved);
                        }
                    }
                    Err(e) => {
                        response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                        return Some(false);
                    }
                }
            }
            res
        }
        "/share/cover/sound/remove" => {
            share_cover::remove(&share_cover::sound_path());
            match set_cover_setting("share_cover_sound", "default", &["custom"]) {
                Ok(saved) => json!({ "ok": true, "settings": saved }),
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                    return Some(false);
                }
            }
        }
        "/share/cover/show" => {
            let flags = crate::discord::get_share_preview_flags_compat();
            if flags.get("enabled").and_then(Value::as_bool) != Some(true) {
                json!({
                    "ok": false,
                    "message": locales::message("screenshare.turnOnSharePreviewFirst", &[]),
                })
            } else {
                if let Ok(settings) = crate::discord::read_settings_compat() {
                    share_cover::apply(&settings, false);
                }
                share_window::send("SHOWCARD 10", 500)
            }
        }
        _ => return None,
    };

    if let Some(obj) = result.as_object_mut() {
        obj.insert("cover".into(), share_cover::status());
    }
    response::send_json(r.stream, 200, &result);
    Some(false)
}

fn write_settings_disk(settings: &Value) -> Result<(), String> {
    crate::settings::schema::write_settings(settings)
}

fn set_cover_setting(key: &str, value: &str, only_from: &[&str]) -> Result<Value, String> {
    crate::settings::store::with_save_apply_lock(|| {
        let settings = crate::settings::store::with_gate(|| -> Result<Value, String> {
            let mut settings = crate::discord::read_settings_compat()?;
            let cur = settings.get(key).and_then(Value::as_str).unwrap_or("");
            if only_from.is_empty() || only_from.contains(&cur) {
                if let Some(obj) = settings.as_object_mut() {
                    obj.insert(key.into(), Value::String(value.to_string()));
                }
                settings = crate::discord::normalize_compat(&settings)?;
                write_settings_disk(&settings)?;
            }
            Ok(settings)
        })?;
        share_cover::apply(&settings, true);
        Ok(settings)
    })
}

fn get_input_monitor_type(input_name: &str) -> Result<String, String> {
    let verify = obs_request::invoke(
        "GetInputAudioMonitorType",
        Some(&json!({ "inputName": input_name })),
        3000,
    );
    if !verify.ok {
        return Err(verify.message);
    }
    if let Some(m) = verify
        .data
        .as_ref()
        .and_then(|d| d.get("monitorType").or_else(|| d.get("inputAudioMonitorType")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(m.to_string());
    }
    Err(locales::message("settings.obsDidNotReturnAnInput", &[]))
}

fn set_desktop_audio_monitor_type(input_name: &str, monitor_type: &str) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 1..=6u64 {
        if let Ok(cur) = get_input_monitor_type(input_name)
            && cur == monitor_type
        {
            return Ok(());
        }
        let res = obs_request::invoke(
            "SetInputAudioMonitorType",
            Some(&json!({ "inputName": input_name, "monitorType": monitor_type })),
            3000,
        );
        if !res.ok {
            last_err = res.message;
        }
        std::thread::sleep(Duration::from_millis((150 * attempt).min(1000)));
        if let Ok(cur) = get_input_monitor_type(input_name)
            && cur == monitor_type
        {
            if monitor_type != "OBS_MONITORING_TYPE_NONE" {
                let _ = obs_request::invoke(
                    "SetInputMute",
                    Some(&json!({ "inputName": input_name, "inputMuted": false })),
                    3000,
                );
            }
            return Ok(());
        }
    }
    Err(locales::message(
        "settings.obsDidNotReportTheRequested",
        &[("error", last_err.clone())],
    ))
}

fn get_share_preview_state(repair_monitoring: bool) -> Value {
    let settings = match crate::discord::read_settings_compat() {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "message": e }),
    };
    let available = discord_projector::test_discord_screenshare_enabled(&settings);
    let enabled = available
        && settings.get("discord_output_mode").and_then(Value::as_str) == Some("projector")
        && settings.get("discord_projector_enabled").and_then(Value::as_bool) == Some(true);
    let input_name = OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME;
    let mut warnings: Vec<String> = Vec::new();
    let mut device_capture = settings
        .get("recordingAudioMode")
        .and_then(Value::as_str)
        == Some("output_device");
    if !device_capture {
        let cap = obs_request::invoke(
            "GetInputSettings",
            Some(&json!({ "inputName": input_name })),
            3000,
        );
        if let Some(is) = cap.data.as_ref().and_then(|d| d.get("inputSettings")) {
            device_capture = is.get("output_device").and_then(Value::as_bool) == Some(true);
        } else {
            device_capture = true;
            warnings.push(locales::message(
                "settings.couldNotReadDesktopAudioCapture",
                &[("error", cap.message.clone())],
            ));
        }
    }
    let monitored = enabled && !discord_stream_worker::held();
    let desired_monitor_type = if monitored && !device_capture {
        "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT"
    } else {
        "OBS_MONITORING_TYPE_NONE"
    };
    let mut repaired = false;

    let mut actual_res = get_input_monitor_type(input_name);
    if let Err(ref e) = actual_res {
        warnings.push(locales::message(
            "settings.couldNotReadDesktopAudioMonitor",
            &[("error", e.to_string())],
        ));
    }
    let mut mute_res = obs_request::invoke("GetInputMute", Some(&json!({ "inputName": input_name })), 3000);
    let mut input_muted = if mute_res.ok {
        Some(
            mute_res
                .data
                .as_ref()
                .and_then(|d| d.get("inputMuted"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else {
        warnings.push(locales::message(
            "settings.couldNotReadDesktopAudioMute",
            &[("error", mute_res.message.clone())],
        ));
        None
    };

    let mut synced = actual_res.as_deref().ok() == Some(desired_monitor_type)
        && (device_capture || (mute_res.ok && input_muted != Some(true)));
    if enabled && !device_capture && repair_monitoring && discord_projector::clear_cable_mute() > 0 {
        repaired = true;
    }
    if repair_monitoring && !synced {
        match set_desktop_audio_monitor_type(input_name, desired_monitor_type) {
            Ok(()) => {
                repaired = true;
                actual_res = get_input_monitor_type(input_name);
                mute_res = obs_request::invoke("GetInputMute", Some(&json!({ "inputName": input_name })), 3000);
                input_muted = if mute_res.ok {
                    Some(
                        mute_res
                            .data
                            .as_ref()
                            .and_then(|d| d.get("inputMuted"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                } else {
                    None
                };
                synced = actual_res.as_deref().ok() == Some(desired_monitor_type)
                    && (device_capture || (mute_res.ok && input_muted != Some(true)));
            }
            Err(e) => {
                warnings.push(locales::message(
                    "settings.couldNotRepairDesktopAudioMonitoring",
                    &[("error", e.clone())],
                ));
            }
        }
    }

    let actual_read_ok = actual_res.is_ok();
    let actual_monitor_type = actual_res.unwrap_or_default();
    json!({
        "ok": true,
        "enabled": enabled,
        "available": available,
        "settings": settings,
        "monitoring": {
            "inputName": input_name,
            "desiredMonitorType": desired_monitor_type,
            "actualMonitorType": actual_monitor_type,
            "actualReadOk": actual_read_ok,
            "inputMuted": input_muted,
            "muteReadOk": mute_res.ok,
            "synced": synced,
            "repaired": repaired,
        },
        "warnings": warnings,
    })
}

fn set_share_preview_enabled(enabled: bool) -> Value {
    crate::settings::store::with_save_apply_lock(|| {
        let (settings, available, effective) = match crate::settings::store::with_gate(|| -> Result<(Value, bool, bool), String> {
            let mut settings = crate::discord::read_settings_compat()?;
            let available = discord_projector::test_discord_screenshare_enabled(&settings);
            let effective = enabled && available;
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("discord_output_mode".into(), json!("projector"));
                obj.insert("shareMode".into(), json!("projector"));
                obj.insert("discord_projector_enabled".into(), json!(effective));
            }
            settings = crate::discord::normalize_compat(&settings)?;
            write_settings_disk(&settings)?;
            Ok((settings, available, effective))
        }) {
            Ok(v) => v,
            Err(e) => return json!({ "ok": false, "message": e }),
        };

        let mut applied: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        if enabled && !available {
            warnings.push(locales::message("settings.discordScreenshareSupportIsDisabledIn", &[]));
        }

        let device_capture = settings
            .get("recordingAudioMode")
            .and_then(Value::as_str)
            == Some("output_device");
        let desired_monitor = if effective && !device_capture && !discord_stream_worker::held() {
            "OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT"
        } else {
            "OBS_MONITORING_TYPE_NONE"
        };
        if let Err(e) = set_desktop_audio_monitor_type(OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, desired_monitor) {
            warnings.push(locales::message(
                "settings.discordOutputModeWasSavedBut",
                &[("message", e.clone())],
            ));
        }

        discord_projector::stop_share_bridge();
        let projector = if effective {
            discord_projector::repark(Some(&settings), "")
        } else {
            discord_projector::disable(Some(&settings), "")
        };
        if projector.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(arr) = projector.get("applied").and_then(Value::as_array) {
                for a in arr {
                    if let Some(s) = a.as_str() {
                        applied.push(s.to_string());
                    }
                }
            }
        } else {
            let pmsg = projector.get("message").and_then(Value::as_str).unwrap_or("");
            let warn = if effective {
                locales::message("settings.obsProjectorWasNotReadyError", &[("error", pmsg.to_string())])
            } else {
                locales::message("settings.sharePreviewCouldNotBeDisabled", &[("error", pmsg.to_string())])
            };
            warnings.push(warn);
        }
        if let Some(arr) = projector.get("warnings").and_then(Value::as_array) {
            for w in arr {
                if let Some(s) = w.as_str() {
                    warnings.push(s.to_string());
                }
            }
        }

        json!({
            "ok": true,
            "enabled": effective,
            "available": available,
            "settings": settings,
            "applied": applied,
            "warnings": warnings,
            "message": "",
            "restartRequired": false,
            "restartReason": "",
        })
    })
}

fn start_setup_exe(args: &[&str], failed_msg: &str, what: &str) -> Result<u32, String> {
    let cache_dir = constants::user_state_dir();
    let setup_exe: PathBuf = cache_dir.join(REPLAYKIT_FOLDER_SETUP_EXE);
    if !setup_exe.is_file() {
        return Err(failed_msg.to_string());
    }
    let joined = process_args::join(args);
    if win32::is_admin() {
        let cmd = format!("{} {joined}", process_args::quote(&setup_exe.to_string_lossy()));
        let pid = win32::spawn_detached(&cmd, Some(&cache_dir));
        if pid == 0 {
            return Err(failed_msg.to_string());
        }
        log::write(&format!("{what} started detached as PID {pid}."));
        return Ok(pid);
    }

    let verb = win32::to_wide("runas");
    let file = win32::to_wide(&setup_exe.to_string_lossy());
    let params = win32::to_wide(&joined);
    let dir = win32::to_wide(&cache_dir.to_string_lossy());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut sei).map_err(|_| failed_msg.to_string())?;
        let pid = if !sei.hProcess.is_invalid() && !sei.hProcess.0.is_null() {
            let id = GetProcessId(sei.hProcess);
            let _ = CloseHandle(sei.hProcess);
            id
        } else {
            0
        };
        log::write(&format!("{what} started elevated as PID {pid}."));
        Ok(pid)
    }
}

fn run_discord_screenshare_mode(install: bool) -> Result<Value, String> {
    let verb = if install {
        "--install-discord-screenshare"
    } else {
        "--uninstall-discord-screenshare"
    };
    let failed = if install {
        locales::message("update.couldNotStartDiscordScreenshareInstall", &[])
    } else {
        locales::message("update.couldNotStartDiscordScreenshareRemoval", &[])
    };
    let what = if install {
        "Discord screenshare install"
    } else {
        "Discord screenshare removal"
    };
    let pid = start_setup_exe(&[verb, "--start-delay-ms", "900"], &failed, what)?;

    crate::settings::store::with_gate(|| {
        if let Ok(mut settings) = crate::discord::read_settings_compat() {
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("discord_screenshare_enabled".into(), json!(install));
                obj.insert("discord_projector_enabled".into(), json!(install));
            }
            if let Ok(norm) = crate::discord::normalize_compat(&settings)
                && let Err(e) = write_settings_disk(&norm)
            {
                log::write(&format!("Discord screenshare settings flip failed: {e}"));
            }
        }
    });

    let message = if install {
        locales::message("common.installingDiscordScreenshareSupportObsWill", &[])
    } else {
        locales::message("common.removingDiscordScreenshareSupportObsWill", &[])
    };
    Ok(json!({ "ok": true, "processId": pid, "message": message }))
}
