// HTTP side of settings: payloads loaded by pages and the native plugin, theme menu preview,
// startup self-heal tasks, change detection, and minimal-path save handling
use crate::clips::clip_buffer;
use crate::config;
use crate::fonts;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_request;
use crate::pipe_client;
use crate::settings::{
    hotkeys, input_overlay_layouts, live_apply, obs_config, overlay_live, recording, scene_json,
    schema, store, themes,
};
use crate::shared_values::{OVERLAY_SCENE_BONGO_SOURCE_KIND, OVERLAY_SCENE_BONGO_SOURCE_NAME};
use crate::state::state;
use crate::update::{obs_update, updater};
use crate::win32;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const BONGO_CAT_NOTICE_KEY: &str = "bongo-cat-not-loaded";
const THEME_PREVIEW_LASTS: Duration = Duration::from_secs(600);

// settings OBS only reads at startup, so saving a change to one restarts OBS:
// - downscaleFilter: SetVideoSettings has no scale-type parameter, OBS reads Video/ScaleType only on load
// - theme: OBS reads user.ini [Appearance] Theme= only at startup
// - uiFont: pages take the interface font when served, so the restart reloads them all
// - interfaceLayout: the clean layout sets up its frameless window and custom title bar at startup
const RESTART_SETTING_KEYS: &[&str] = &[
    "recordingPreset",
    "compressionMode",
    "codecPreference",
    "fpsNumerator",
    "fpsDenominator",
    "recordingSeparateAudioTracks",
    "downscaleFilter",
    "theme",
    "uiFont",
    "interfaceLayout",
];

pub const DISCORD_OUTPUT_ONLY_ALLOWED_KEYS: &[&str] = &[
    "shareMode",
    "discord_screenshare_enabled",
    "discord_output_mode",
    "discord_projector_enabled",
    "discord_projector_width",
    "discord_projector_height",
    "discord_projector_visible_pixels",
    "discord_projector_monitor_index",
    "discord_projector_edge",
    "discord_projector_title_hint",
    "discord_projector_hide_taskbar",
    "share_window_keep",
    "share_cover_background",
    "share_cover_fit",
    "share_cover_text",
    "share_cover_text_color",
    "share_cover_box_color",
    "share_cover_video_sound",
    "share_cover_sound",
    "share_cover_sound_volume",
    "share_cover_layout",
];

pub const SCREENSHARE_CAPTURE_ONLY_ALLOWED_KEYS: &[&str] = &[
    "screenshareCaptureMode",
    "screenshareGameWindow",
    "screenshareGameOverrides",
    "screenshareAutoGameKeepFocused",
    "screenshareAutoGameOutOfFocus",
    "screenshareSwitchDelaySeconds",
];

// settings read where they are used that need nothing from OBS when they change
// (startMinimized is carried into OBS by the native plugin)
pub const BEHAVIOR_KEYS: &[&str] = &[
    "autoCopyLink",
    "linkNotificationEnabled",
    "hevcFixEnabled",
    "compressSkipFavorites",
    "storageCompressionType",
    "deletedHistoryDays",
    "browserSleepSeconds",
    "startMinimized",
    "hideNotificationsFromCapture",
    "trimPreciseDefault",
    "trimGpuEncode",
    "editorAutoplay",
    "editorLoopPreview",
    "editorSeekStep",
    "gifFrameDelay",
    "editorWheelZoom",
    "editorZoomScaling",
    "clipAntialiasing",
    "gameRecognition",
    "discordRichPresence",
    "cardDateFormat",
    "developmentMode",
    "sdkMode",
    "checkObsUpdates",
    "logInterfaceEvents",
    "debugLoggingEnabled",
    "autoDeleteLogsOnLaunch",
    "clipSoundVolume",
    "recordingSoundVolume",
    "clipNotificationEnabled",
    "recordingNotificationEnabled",
    "closeToTray",
    "alwaysOnTop",
    "disableObsCrashPopup",
    "lastUpdatePromptVersion",
    "openClipsKeybind",
    "openClipsKeybindExtra",
    "pinObsTrayIcon",
    "runObsAsAdmin",
    "setupWizardPending",
    "showCodecTags",
];

pub const STARTUP_KEYS: &[&str] = &["obsStartupEnabled"];
// mouse cursor settings, which only touch capture sources of the running OBS
pub const CURSOR_KEYS: &[&str] = &[
    "showCursorDisplayCapture",
    "showCursorGameCapture",
    "showCursorWindowCapture",
];
pub const CAPTURE_DISPLAY_KEYS: &[&str] = &["captureDisplay"];

// resolved theme colours for the tray menu's custom keybind rows and native clean-layout chrome:
// text is the at-rest label colour, accentLight + onAccent are the hovered fill + ink,
// surface matches dock --grey5, fieldHover bumps field lightness so hover stays visible even when border == field,
// and tip matches dock --grey8 tooltip ground
pub fn theme_menu_colors(settings: &Value) -> Value {
    let t = themes::resolve(settings);
    json!({
        "text": t.text,
        "muted": t.muted,
        "bg": t.bg,
        "bar": t.bar_color(),
        "success": t.success,
        "warning": t.warning,
        "accent": t.accent,
        "accentLight": t.accent2,
        "onAccent": themes::on_color(&t.accent),
        "surface": themes::mix(&t.panel, &t.field, 0.45),
        "border": t.border,
        "panel": t.panel,
        "field": t.field,
        "fieldHover": themes::shift(&t.field, 0.09),
        "borderStrong": t.border_strong,
        "danger": t.danger,
        "tip": themes::shift(&t.bg, if t.dark { -0.28 } else { -0.06 }),
    })
}

// candidate theme being edited in Appearance, held as menu colours for native chrome before Apply;
// every edit refreshes it, and it lapses after ten minutes so an abandoned tab cannot pin an unsaved look
struct ThemePreviewState {
    colors: Option<Value>,
    until: Option<Instant>,
    timer_started: bool,
}

struct ThemePreviewGate {
    state: Mutex<ThemePreviewState>,
    cv: Condvar,
}

fn theme_preview() -> &'static ThemePreviewGate {
    static GATE: OnceLock<ThemePreviewGate> = OnceLock::new();
    GATE.get_or_init(|| ThemePreviewGate {
        state: Mutex::new(ThemePreviewState {
            colors: None,
            until: None,
            timer_started: false,
        }),
        cv: Condvar::new(),
    })
}

pub fn set_theme_preview(candidate: &Value) {
    let colors = theme_menu_colors(candidate);
    let gate = theme_preview();
    {
        let mut st = gate.state.lock().unwrap_or_else(|e| e.into_inner());
        st.colors = Some(colors);
        st.until = Some(Instant::now() + THEME_PREVIEW_LASTS);
        if !st.timer_started {
            st.timer_started = true;
            let _ = thread::Builder::new()
                .name("theme-preview-lapse".into())
                .spawn(|| {
                    let gate = theme_preview();
                    loop {
                        let mut guard = gate.state.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(deadline) = guard.until else {
                            let _g = gate.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                            continue;
                        };
                        let wake_at = deadline + Duration::from_secs(1);
                        let now = Instant::now();
                        if now >= wake_at {
                            guard.colors = None;
                            guard.until = None;
                            drop(guard);
                            pipe_client::send_poll_settings();
                            continue;
                        }
                        let (next_guard, _) = gate
                            .cv
                            .wait_timeout(guard, wake_at - now)
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(d) = next_guard.until
                            && Instant::now() >= d + Duration::from_secs(1)
                        {
                            let mut g = next_guard;
                            g.colors = None;
                            g.until = None;
                            drop(g);
                            pipe_client::send_poll_settings();
                        }
                    }
                });
        }
        gate.cv.notify_one();
    }
    pipe_client::send_poll_settings();
}

pub fn active_menu_colors(settings: &Value) -> Value {
    let gate = theme_preview();
    let st = gate.state.lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(colors), Some(until)) = (&st.colors, st.until)
        && Instant::now() < until
    {
        return colors.clone();
    }
    drop(st);
    theme_menu_colors(settings)
}

// lightweight payload the native plugin reads on each helper push: saved settings and menu colours,
// skipping the live OBS reads that get_settings_payload performs (hotkeys, clip length, mic, volumes, overlay opacity)
pub fn get_native_settings_payload() -> Result<Value, String> {
    store::with_gate(|| {
        let settings = schema::read_settings_checked()?;
        let empty = Map::new();
        let map = settings.as_object().unwrap_or(&empty);
        let ui_font = settings.get("uiFont").and_then(Value::as_str).unwrap_or("");
        let menu_colors = active_menu_colors(&settings);
        let ui_font_file = fonts::native_path(ui_font);
        let clip_buffer_mode = clip_buffer::effective_mode(map);
        Ok(json!({
            "ok": true,
            "settings": settings,
            "menuColors": menu_colors,
            "uiFontFile": ui_font_file,
            "clipBufferMode": clip_buffer_mode,
            "updateReady": updater::ready_version(),
            "obsUpdateReady": obs_update::ready_version(),
        }))
    })
}

fn restart_setting_keys_for_page() -> Value {
    let mut keys: Vec<Value> = RESTART_SETTING_KEYS.iter().map(|k| json!(k)).collect();
    keys.push(json!("themeCustom"));
    keys.push(json!("language"));
    Value::Array(keys)
}

pub fn get_settings_payload() -> Result<Value, String> {
    store::with_gate(|| {
        config::load_config();
        let mut settings = schema::read_settings_checked()?;
        settings = hotkeys::sync_hotkeys_from_obs(settings);
        settings = hotkeys::sync_replay_buffer_seconds_from_obs(settings);
        settings = live_apply::sync_mic_from_obs(settings);
        settings = live_apply::sync_audio_volumes_from_obs(settings);
        settings = schema::sync_capture_display_from_obs(settings);
        let mut overlay_opacity = overlay_live::get_live_overlay_opacity_percent(&settings);
        if overlay_opacity.get("ok").and_then(Value::as_bool) != Some(true) {
            overlay_opacity = overlay_live::get_scene_file_overlay_opacity_percent(&settings);
        }
        if overlay_opacity.get("ok").and_then(Value::as_bool) == Some(true)
            && let Some(op) = overlay_opacity.get("opacity").and_then(Value::as_i64)
            && settings.get("overlayOpacity").and_then(Value::as_i64) != Some(op)
        {
            if let Some(obj) = settings.as_object_mut() {
                obj.insert("overlayOpacity".into(), json!(op));
            }
            schema::write_settings(&settings);
        }
        // language lives in OBS user.ini, so it joins the payload only here, never the file
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("language".into(), Value::String(locales::picked()));
        }
        let empty = Map::new();
        let map = settings.as_object().unwrap_or(&empty);
        let ui_font = settings.get("uiFont").and_then(Value::as_str).unwrap_or("");
        let saved_game_window = settings
            .get("screenshareGameWindow")
            .and_then(Value::as_str)
            .unwrap_or("");
        let capture_display = settings
            .get("captureDisplay")
            .and_then(Value::as_str)
            .unwrap_or("primary");
        let menu_colors = active_menu_colors(&settings);
        let ui_font_file = fonts::native_path(ui_font);
        let clip_buffer_mode = clip_buffer::effective_mode(map);
        let game_windows = overlay_live::get_game_window_candidates(saved_game_window);
        let capture_displays = schema::capture_display_options(capture_display);

        Ok(json!({
            "ok": true,
            "settings": settings,
            "restartKeys": restart_setting_keys_for_page(),
            "menuColors": menu_colors,
            "uiFontFile": ui_font_file,
            "clipBufferMode": clip_buffer_mode,
            "systemMemoryGb": clip_buffer::system_memory_gb(),
            "shareAudioInstalled": schema::is_share_audio_driver_installed(),
            "options": {
                "recordingPresets": [
                    { "value": "performance", "label": locales::message("wizard.performance", &[]), "blurb": locales::message("settings.presetPerformanceBlurb", &[]) },
                    { "value": "balanced", "label": locales::message("wizard.balanced", &[]), "blurb": locales::message("settings.presetBalancedBlurb", &[]) },
                    { "value": "quality", "label": locales::message("wizard.quality", &[]), "blurb": locales::message("settings.presetQualityBlurb", &[]) },
                ],
                "compressionModes": [
                    { "value": "lower_gpu", "label": locales::message("settings.lowestGpuUse", &[]), "blurb": locales::message("settings.compressionLowerGpuBlurb", &[]) },
                    { "value": "balanced", "label": locales::message("wizard.balanced", &[]), "blurb": locales::message("settings.compressionBalancedBlurb", &[]) },
                    { "value": "smaller_files", "label": locales::message("settings.smallestClips", &[]), "blurb": locales::message("settings.compressionSmallerBlurb", &[]) },
                    { "value": "tiniest", "label": locales::message("settings.microscopicGpuCooker", &[]), "blurb": locales::message("settings.compressionTiniestBlurb", &[]) },
                ],
                "codecs": [
                    { "value": "h264", "label": "H.264", "blurb": locales::message("settings.codecH264Blurb", &[]) },
                    { "value": "h265", "label": locales::message("settings.hevcH265", &[]), "blurb": locales::message("settings.codecH265Blurb", &[]) },
                ],
                "recordingScaleModes": [
                    { "value": "native", "label": locales::message("settings.scaleNative", &[]), "blurb": locales::message("settings.scaleNativeBlurb", &[]) },
                    { "value": "downscale", "label": locales::message("settings.scaleDownscale", &[]), "blurb": locales::message("settings.scaleDownscaleBlurb", &[]) },
                ],
                "downscaleResolutions": recording::build_downscale_resolution_list(),
                "recordingBuffers": clip_buffer::options(),
                "downscaleFilters": [
                    { "value": "lanczos", "label": "Lanczos", "blurb": locales::message("settings.filterLanczosBlurb", &[]) },
                    { "value": "bicubic", "label": "Bicubic", "blurb": locales::message("settings.filterBicubicBlurb", &[]) },
                    { "value": "area", "label": "Area", "blurb": locales::message("settings.filterAreaBlurb", &[]) },
                    { "value": "bilinear", "label": "Bilinear", "blurb": locales::message("settings.filterBilinearBlurb", &[]) },
                ],
                "overlays": [
                    { "value": "input_overlay", "label": locales::message("settings.wasdMouse", &[]), "blurb": locales::message("settings.simpleKeyboardAndMouseOverlay", &[]) },
                    { "value": "bongo_cat", "label": locales::message("settings.bongoCat", &[]), "blurb": locales::message("settings.animatedKeyboardAndMouseOverlay", &[]) },
                    { "value": "off", "label": locales::message("settings.off", &[]), "blurb": locales::message("settings.noInputOverlayInTheObs", &[]) },
                ],
                "inputOverlay": input_overlay_layouts::options(),
                "bongoModes": [
                    { "value": "standard", "label": locales::message("common.standard", &[]), "blurb": locales::message("settings.mousePawPlus1To7", &[]) },
                    { "value": "keyboard", "label": locales::message("settings.keyboard", &[]), "blurb": locales::message("settings.twoPawsOnTheArrowKeys", &[]) },
                    { "value": "feixue", "label": locales::message("settings.feixue", &[]), "blurb": locales::message("settings.gamePanelWithWAS", &[]) },
                    { "value": "mania", "label": locales::message("settings.mania", &[]), "blurb": locales::message("settings.rhythmGameKeysZXComma", &[]) },
                ],
                "screenshareCaptureModes": [
                    { "value": "hybrid_auto", "label": locales::message("settings.captureAuto", &[]), "blurb": locales::message("settings.captureAutoBlurb", &[]) },
                    { "value": "desktop", "label": locales::message("clips.desktop", &[]), "blurb": locales::message("settings.captureDesktopBlurb", &[]) },
                    { "value": "game_auto", "label": locales::message("settings.gameOnly", &[]), "blurb": locales::message("settings.captureGameBlurb", &[]) },
                    { "value": "game_window", "label": locales::message("settings.specificGame", &[]), "blurb": locales::message("settings.captureWindowBlurb", &[]) },
                ],
                "screenshareGameWindows": game_windows,
                "captureDisplays": capture_displays,
            },
            "defaultClipDir": config::get_default_clip_dir().to_string_lossy().to_string(),
        }))
    })
}

pub fn test_restart_required(previous: &Value, settings: &Value) -> bool {
    for &key in RESTART_SETTING_KEYS {
        if previous.get(key) != settings.get(key) {
            return true;
        }
    }
    let theme = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
    (theme == "custom" || theme.starts_with("user/"))
        && previous.get("themeCustom") != settings.get("themeCustom")
}

pub fn test_runtime_video_settings_changed(previous: &Value, settings: &Value) -> bool {
    [
        "recordingPreset",
        "fpsNumerator",
        "fpsDenominator",
        "recordingScaleMode",
        "downscaleHeight",
        "downscaleFilter",
    ]
    .iter()
    .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn test_replay_buffer_output_changed(previous: &Value, settings: &Value) -> bool {
    [
        "recordingPreset",
        "replaySeconds",
        "clipDir",
        "recordingScaleMode",
        "downscaleHeight",
    ]
    .iter()
    .any(|k| previous.get(*k) != settings.get(*k))
}

pub fn test_discord_output_only_request(incoming: &Map<String, Value>) -> bool {
    !incoming.is_empty()
        && incoming
            .keys()
            .all(|k| DISCORD_OUTPUT_ONLY_ALLOWED_KEYS.contains(&k.as_str()))
}

pub fn test_screenshare_capture_only_request(incoming: &Map<String, Value>) -> bool {
    !incoming.is_empty()
        && incoming
            .keys()
            .all(|k| SCREENSHARE_CAPTURE_ONLY_ALLOWED_KEYS.contains(&k.as_str()))
}

pub fn test_incoming_settings_changed(
    incoming: &Map<String, Value>,
    previous: &Value,
    settings: &Value,
) -> bool {
    incoming
        .keys()
        .any(|k| previous.get(k) != settings.get(k))
}

pub fn test_only_motion_blur_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(previous, settings, &["motionBlurEnabled", "motionBlurStrength"])
}

pub fn test_only_app_icon_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(
        previous,
        settings,
        &["appIcon", "appIconCustomPath", "appIconRecordingDot"],
    )
}

pub fn apply_app_icon_live(settings: &Value) -> Value {
    let path = schema::resolve_app_icon_path(settings);
    let dot = settings
        .get("appIconRecordingDot")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut applied: Vec<String> = Vec::new();
    win32::set_replaykit_window_icons(&path);
    applied.push("ReplayKit window icons".into());
    pipe_client::send_set_icon(&path);
    pipe_client::send_set_icon_dot(dot);
    applied.push("OBS window + tray icon".into());
    json!({ "ok": true, "applied": applied, "warnings": [] })
}

pub fn apply_app_icon_at_startup() {
    let settings = match schema::read_settings_checked().and_then(|s| schema::normalize_checked(&s)) {
        Ok(s) => s,
        Err(e) => {
            log::write(&format!("ApplyAppIconAtStartup: read: {e}"));
            return;
        }
    };
    if settings.get("appIcon").and_then(Value::as_str).unwrap_or("default") == "default" {
        return;
    }
    thread::spawn(move || {
        for _ in 0..30 {
            if state().obs_main_window_hwnd.load(Ordering::Relaxed) != 0 {
                let _ = apply_app_icon_live(&settings);
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
        let _ = apply_app_icon_live(&settings);
    });
}

fn clean_abs_path(raw: &str) -> String {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let s = joined.to_string_lossy().replace('/', "\\");
    // keep trailing backslash on drive roots like "C:\"
    if s.len() == 3 && s.as_bytes()[1] == b':' && s.as_bytes()[2] == b'\\' {
        s
    } else {
        s.trim_end_matches('\\').to_string()
    }
}

pub fn ensure_obs_recording_folder_at_startup() {
    thread::spawn(|| {
        for _ in 0..30 {
            let cur = obs_config::get_obs_profile_parameter_value("AdvOut", "RecFilePath");
            if cur.get("ok").and_then(Value::as_bool) == Some(true) {
                store::with_gate(|| {
                    let settings = schema::read_settings();
                    let clip_dir = settings
                        .get("clipDir")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let resolved = if clip_dir.trim().is_empty() {
                        clean_abs_path(&config::get_default_clip_dir().to_string_lossy())
                    } else {
                        clean_abs_path(clip_dir)
                    };
                    let parameters = [
                        ("SimpleOutput", "FilePath"),
                        ("AdvOut", "RecFilePath"),
                        ("AdvOut", "FFFilePath"),
                    ];
                    let paths: Vec<_> = parameters
                        .iter()
                        .map(|(sec, key)| obs_config::get_obs_profile_parameter_safe(sec, key))
                        .collect();
                    if paths.iter().any(|p| !p.ok) {
                        log::write("EnsureObsRecordingFolder: could not confirm all OBS output paths.");
                        return;
                    }
                    schema::sync_clip_dir_to_runtime_config(&settings);
                    let mut changed = false;
                    for (idx, (sec, key)) in parameters.iter().enumerate() {
                        let current = paths[idx]
                            .data
                            .as_ref()
                            .and_then(|d| d.get("parameterValue"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let cur_norm = current.replace('/', "\\");
                        if cur_norm
                            .trim_end_matches('\\')
                            .eq_ignore_ascii_case(resolved.trim_end_matches('\\'))
                        {
                            continue;
                        }
                        if let Err(e) = fs::create_dir_all(&resolved) {
                            log::write(&format!("EnsureObsRecordingFolder mkdir: {e}"));
                            continue;
                        }
                        let written = obs_config::set_obs_profile_parameter_safe(sec, key, &resolved);
                        if !written.ok {
                            log::write(&format!(
                                "EnsureObsRecordingFolder: could not set {sec}/{key}: {}",
                                written.message
                            ));
                        } else {
                            changed = true;
                        }
                    }
                    if !changed {
                        return;
                    }
                    let rb = obs_request::invoke(
                        "GetOutputSettings",
                        Some(&json!({ "outputName": schema::REPLAY_BUFFER_OUTPUT_NAME })),
                        3000,
                    );
                    if rb.ok
                        && let Some(mut next) = rb
                            .data
                            .as_ref()
                            .and_then(|d| d.get("outputSettings"))
                            .and_then(Value::as_object)
                            .cloned()
                    {
                        next.insert("directory".into(), Value::String(resolved.clone()));
                        next.insert("path".into(), Value::String(resolved));
                        let _ = obs_request::invoke(
                            "SetOutputSettings",
                            Some(&json!({
                                "outputName": schema::REPLAY_BUFFER_OUTPUT_NAME,
                                "outputSettings": Value::Object(next),
                            })),
                            5000,
                        );
                    }
                });
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

pub fn ensure_recording_audio_programs_at_startup() {
    thread::spawn(reconcile_recording_audio_programs);
}

pub fn same_program_list(live: Option<&Value>, wanted: Option<&Value>) -> bool {
    live_apply::same_program_list(live, wanted)
}

pub fn reconcile_recording_audio_programs() {
    let early = schema::read_settings();
    let mut current = None;
    for _ in 0..45 {
        let res = live_apply::get_desktop_audio_capture_settings();
        let ok = res.ok;
        current = Some(res);
        if ok {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    if current.as_ref().is_none_or(|c| !c.ok) {
        if schema::uses_output_device_recording(&early) {
            let msg = current.as_ref().map(|c| c.message.as_str()).unwrap_or("");
            log::write(&format!(
                "EnsureRecordingAudioPrograms: OBS could not apply output device capture: {msg}"
            ));
        }
        return;
    }

    store::with_gate(|| {
        let settings = schema::read_settings();
        let cur = live_apply::get_desktop_audio_capture_settings();
        if !cur.ok {
            log::write(&format!(
                "EnsureRecordingAudioPrograms: could not read Desktop Audio settings: {}",
                cur.message
            ));
            return;
        }
        let chosen = schema::uses_output_device_recording(&settings)
            || settings.get("recordingAudioMode").and_then(Value::as_str) == Some("specific")
            || settings
                .get("recordingAudioApps")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty());
        if !chosen
            && !live_apply::captures_output_device(
                cur.data.as_ref().and_then(|d| d.get("inputSettings")),
            )
        {
            let discord = live_apply::restore_discord_audio_tracks(&settings, false);
            if !discord.ok {
                log::write(&format!(
                    "EnsureRecordingAudioPrograms: could not restore Discord audio tracks: {}",
                    discord.message
                ));
            }
            return;
        }
        let result = live_apply::apply_recording_audio_live(&settings, Some(cur));
        if let Some(warnings) = result.get("warnings").and_then(Value::as_array) {
            for w in warnings {
                if let Some(s) = w.as_str() {
                    log::write(&format!("EnsureRecordingAudioPrograms: {s}"));
                }
            }
        }
    });
}

pub fn ensure_obs_video_matches_settings_at_startup() {
    thread::spawn(reconcile_obs_video_with_settings);
}

pub fn reconcile_obs_video_with_settings() {
    let mut answered = false;
    for _ in 0..45 {
        if obs_request::invoke("GetVideoSettings", None, 3000).ok {
            answered = true;
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    if !answered {
        log::write("EnsureObsVideoMatchesSettings: OBS did not answer in time, nothing checked.");
        return;
    }
    for _ in 0..15 {
        let buffer = obs_request::invoke("GetReplayBufferStatus", None, 3000);
        if buffer.ok
            && buffer
                .data
                .as_ref()
                .and_then(|d| d.get("outputActive"))
                .and_then(Value::as_bool)
                == Some(true)
        {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    thread::sleep(Duration::from_secs(2));

    store::with_gate(|| {
        let settings = schema::normalize(&schema::read_settings());
        let preset_name = settings
            .get("recordingPreset")
            .and_then(Value::as_str)
            .unwrap_or("");
        let wanted_fps = recording::get_preset_spec(preset_name, &settings);
        let fps_num = wanted_fps["video"]["fpsNumerator"].as_i64().unwrap_or(60) as i32;
        let fps_den = wanted_fps["video"]["fpsDenominator"].as_i64().unwrap_or(1) as i32;

        let now = obs_request::invoke("GetVideoSettings", None, 3000);
        let Some(live) = now.data.as_ref().filter(|v| now.ok && v.is_object()) else {
            log::write(&format!(
                "EnsureObsVideoMatchesSettings: could not read the OBS video settings: {}",
                now.message
            ));
            return;
        };
        let base_w = live.get("baseWidth").and_then(Value::as_i64).unwrap_or(0) as i32;
        let base_h = live.get("baseHeight").and_then(Value::as_i64).unwrap_or(0) as i32;
        if base_w < 2 || base_h < 2 {
            log::write("EnsureObsVideoMatchesSettings: OBS reported no base canvas size, nothing changed.");
            return;
        }

        let cap = recording::output_height_cap(
            preset_name,
            settings
                .get("recordingScaleMode")
                .and_then(Value::as_str)
                .unwrap_or("native"),
            settings
                .get("downscaleHeight")
                .and_then(Value::as_i64)
                .unwrap_or(1080) as i32,
        );
        let (out_w, out_h) = recording::get_scaled_even_size(base_w, base_h, 8192, cap);
        let live_ow = live.get("outputWidth").and_then(Value::as_i64).unwrap_or(0) as i32;
        let live_oh = live.get("outputHeight").and_then(Value::as_i64).unwrap_or(0) as i32;
        let live_fn = live.get("fpsNumerator").and_then(Value::as_i64).unwrap_or(0) as i32;
        let live_fd = live.get("fpsDenominator").and_then(Value::as_i64).unwrap_or(0) as i32;
        let size_differs = live_ow != out_w || live_oh != out_h;
        let fps_differs = live_fn != fps_num || live_fd != fps_den;
        let video_differs = size_differs || fps_differs;

        let wanted = json!({
            "video": {
                "baseWidth": base_w,
                "baseHeight": base_h,
                "outputWidth": out_w,
                "outputHeight": out_h,
                "fpsNumerator": fps_num,
                "fpsDenominator": fps_den,
            }
        });
        let replay_seconds = settings
            .get("replaySeconds")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let wanted_buffer_mb =
            schema::scaled_rb_size_mb(preset_name, replay_seconds, &wanted) as i32;
        let stored_buffer = obs_config::get_obs_profile_parameter_value("AdvOut", "RecRBSize");
        let stored_val = stored_buffer
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let buffer_differs = stored_buffer.get("ok").and_then(Value::as_bool) == Some(true)
            && !stored_val
                .trim()
                .parse::<f64>()
                .is_ok_and(|mb| mb as i32 == wanted_buffer_mb);
        if !video_differs && !buffer_differs {
            return;
        }

        let record = obs_request::invoke("GetRecordStatus", None, 3000);
        let stream = obs_request::invoke("GetStreamStatus", None, 3000);
        if !record.ok || !stream.ok {
            log::write("EnsureObsVideoMatchesSettings: could not tell whether OBS is recording or streaming, left alone.");
            return;
        }
        let recording_on = record
            .data
            .as_ref()
            .and_then(|d| d.get("outputActive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let streaming_on = stream
            .data
            .as_ref()
            .and_then(|d| d.get("outputActive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if recording_on || streaming_on {
            log::write("EnsureObsVideoMatchesSettings: OBS is recording or streaming, left alone until the next helper start.");
            return;
        }

        log::write(&format!(
            "EnsureObsVideoMatchesSettings: OBS is at {live_ow}x{live_oh} {live_fn}/{live_fd} with a replay buffer cap of {stored_val} MB, saved settings want {out_w}x{out_h} {fps_num}/{fps_den} and {wanted_buffer_mb} MB; applying."
        ));
        let mut profile_writes: Vec<(&str, &str, String)> = Vec::new();
        if video_differs {
            profile_writes.push(("Video", "OutputCX", out_w.to_string()));
            profile_writes.push(("Video", "OutputCY", out_h.to_string()));
        }
        if buffer_differs {
            profile_writes.push(("AdvOut", "RecRBSize", wanted_buffer_mb.to_string()));
        }
        for (sec, key, val) in profile_writes {
            let written = obs_config::set_obs_profile_parameter_safe(sec, key, &val);
            if !written.ok {
                log::write(&format!(
                    "EnsureObsVideoMatchesSettings: OBS did not accept {sec}.{key}: {}",
                    written.message
                ));
            }
        }
        let applied = live_apply::apply_runtime_outputs_live(
            &settings,
            &wanted,
            false,
            video_differs,
            true,
        );
        if let Some(warnings) = applied.get("warnings").and_then(Value::as_array) {
            for w in warnings {
                if let Some(s) = w.as_str() {
                    log::write(&format!("EnsureObsVideoMatchesSettings: {s}"));
                }
            }
        }

        let after = obs_request::invoke("GetVideoSettings", None, 3000);
        let video_matches = after.ok
            && after.data.as_ref().is_some_and(|r| {
                r.get("outputWidth").and_then(Value::as_i64) == Some(out_w as i64)
                    && r.get("outputHeight").and_then(Value::as_i64) == Some(out_h as i64)
                    && r.get("fpsNumerator").and_then(Value::as_i64) == Some(fps_num as i64)
                    && r.get("fpsDenominator").and_then(Value::as_i64) == Some(fps_den as i64)
            });
        let buffer_after = obs_request::invoke(
            "GetOutputSettings",
            Some(&json!({ "outputName": schema::REPLAY_BUFFER_OUTPUT_NAME })),
            3000,
        );
        let cap_after = if buffer_after.ok {
            buffer_after
                .data
                .as_ref()
                .and_then(|d| d.get("outputSettings"))
                .and_then(|s| s.get("max_size_mb"))
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".into())
        } else {
            "unknown".into()
        };
        let summary = if video_matches {
            format!("OBS now records at {out_w}x{out_h} {fps_num}/{fps_den}.")
        } else {
            "OBS did not take the saved video settings.".into()
        };
        log::write(&format!(
            "EnsureObsVideoMatchesSettings: {summary} The replay buffer cap is {cap_after} MB."
        ));
    });
}

pub fn check_bongo_cat_at_startup() {
    thread::spawn(report_bongo_cat_state);
}

pub fn report_bongo_cat_state() {
    let settings = schema::read_settings();
    if settings.get("overlayStyle").and_then(Value::as_str) != Some("bongo_cat") {
        notifications::dismiss_key(BONGO_CAT_NOTICE_KEY);
        return;
    }
    let mut kinds = None;
    for _ in 0..45 {
        let res = obs_request::invoke(
            "GetInputKindList",
            Some(&json!({ "unversioned": true })),
            3000,
        );
        let ok = res.ok;
        kinds = Some(res);
        if ok {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    let Some(kinds) = kinds.filter(|k| k.ok) else {
        log::write("CheckBongoCat: OBS did not answer in time, nothing checked.");
        return;
    };

    let loaded = kinds
        .data
        .as_ref()
        .and_then(|d| d.get("inputKinds"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|k| k.as_str() == Some(OVERLAY_SCENE_BONGO_SOURCE_KIND))
        });
    let input = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_BONGO_SOURCE_NAME })),
        3000,
    );
    let source_current = input.ok
        && input
            .data
            .as_ref()
            .and_then(|d| d.get("inputKind"))
            .and_then(Value::as_str)
            == Some(OVERLAY_SCENE_BONGO_SOURCE_KIND);
    let root = scene_json::get_obs_install_root();
    let bakes = config::get_dock_dir()
        .join("overlay-preview")
        .join("bongo-models");
    let has_bakes = bakes.is_dir()
        && fs::read_dir(&bakes)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            });
    let files_present = root
        .join("bin")
        .join("64bit")
        .join("Bango Cat")
        .join("mode")
        .join("config.json")
        .is_file()
        && root
            .join("bin")
            .join("64bit")
            .join("Bango Cat")
            .join("mode")
            .join("standard")
            .join("config.json")
            .is_file()
        && has_bakes;

    if loaded && files_present && source_current {
        store::with_gate(|| {
            let cur = schema::read_settings();
            if cur.get("overlayStyle").and_then(Value::as_str) == Some("bongo_cat") {
                let bindings = scene_json::bongo_source_bindings(Some(&cur));
                let live_bindings = input
                    .data
                    .as_ref()
                    .and_then(|d| d.get("inputSettings"))
                    .and_then(|s| s.get("key_bindings"));
                if live_bindings != Some(&bindings) {
                    let update = obs_request::invoke(
                        "SetInputSettings",
                        Some(&json!({
                            "inputName": OVERLAY_SCENE_BONGO_SOURCE_NAME,
                            "inputSettings": { "key_bindings": bindings },
                            "overlay": true,
                        })),
                        3000,
                    );
                    if !update.ok {
                        log::write(&format!(
                            "CheckBongoCat: could not sync key bindings: {}",
                            update.message
                        ));
                    }
                }
            }
        });
        notifications::dismiss_key(BONGO_CAT_NOTICE_KEY);
        return;
    }

    log::write(&format!(
        "CheckBongoCat: bongo cat input kind registered: {loaded}, source uses ReplayKit renderer: {source_current}, Bango Cat folder and baked models present: {files_present}."
    ));
    let body = if !files_present {
        locales::message("settings.theBongoCatFilesAreMissing", &[])
    } else if !loaded {
        locales::message("settings.obsStartedWithoutTheReplaykitPlugin", &[])
    } else {
        locales::message("settings.theBongoCatSourceIsMissing", &[])
    };
    notifications::add(
        "warning",
        BONGO_CAT_NOTICE_KEY,
        &locales::message("settings.bongoCatIsNotWorking", &[]),
        &body,
        "",
        None,
    );
}

// the overlay keys a drag, a resize, a turn or a restyle in the overlay preview saves; none of them touches the captures
const OVERLAY_PLACEMENT_KEYS: &[&str] = &[
    "overlayStyle",
    "overlayPosition",
    "overlayOpacity",
    "overlayScale",
    "overlayRotation",
    "overlayFlipH",
    "overlayHueShift",
    "overlayColorMultiply",
    "overlayColorAdd",
];

pub fn test_only_overlay_visual_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(
        previous,
        settings,
        &[
            "overlayOpacity",
            "overlayScale",
            "overlayRotation",
            "overlayFlipH",
            "overlayHueShift",
            "overlayColorMultiply",
            "overlayColorAdd",
        ],
    )
}

pub fn test_only_screenshare_capture_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(previous, settings, SCREENSHARE_CAPTURE_ONLY_ALLOWED_KEYS)
}

pub fn test_only_storage_limit_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(previous, settings, &["storageLimitGb"])
}

pub fn test_only_sleep_override_changed(previous: &Value, settings: &Value) -> bool {
    test_only_keys_changed(previous, settings, &["allowSleepWhileActive"])
}

pub fn test_only_keys_changed(previous: &Value, settings: &Value, keys: &[&str]) -> bool {
    let allowed: HashSet<&str> = keys.iter().copied().collect();
    let defaults = schema::get_default_settings();
    let mut changed = false;
    if let Some(obj) = defaults.as_object() {
        for key in obj.keys() {
            if previous.get(key) == settings.get(key) {
                continue;
            }
            if !allowed.contains(key.as_str()) {
                return false;
            }
            changed = true;
        }
    }
    changed
}

pub fn concat_arrays(a: Option<&Value>, b: Option<&Value>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    if let Some(arr) = a.and_then(Value::as_array) {
        out.extend(arr.iter().cloned());
    }
    if let Some(arr) = b.and_then(Value::as_array) {
        out.extend(arr.iter().cloned());
    }
    Value::Array(out)
}

fn take_language(incoming: &mut Map<String, Value>) -> Result<Option<String>, String> {
    let Some(token) = incoming.remove("language") else {
        return Ok(None);
    };
    let Some(code) = token.as_str() else {
        return Err(locales::message("common.unknownLanguage", &[]));
    };
    if !locales::can_select(code) {
        return Err(locales::message("common.unknownLanguage", &[]));
    }
    Ok(Some(code.to_string()))
}

// language lives in OBS user.ini rather than the settings file: it is extracted and validated before saving,
// then written to OBS once the rest has saved; switching language restarts OBS since it reads language only on start
pub fn save_settings_from_request(body: &str) -> Result<Value, String> {
    store::with_gate(|| {
        if body.trim().is_empty() {
            return Err(locales::message("settings.missingSettingsBody", &[]));
        }
        let parsed: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let Some(mut incoming) = parsed.as_object().cloned() else {
            return Err(locales::message("settings.missingSettingsBody", &[]));
        };
        let language = take_language(&mut incoming)?;
        let (mut result, restart_language) = save_settings(&incoming, language.as_deref())?;
        if restart_language && result.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("restartRequired".into(), Value::Bool(true));
                let empty_reason = obj
                    .get("restartReason")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty);
                if empty_reason {
                    obj.insert(
                        "restartReason".into(),
                        Value::String("Changing the language requires OBS to restart.".into()),
                    );
                }
            }
        }
        if let Some(saved) = result.get_mut("settings").and_then(Value::as_object_mut) {
            saved.insert("language".into(), Value::String(locales::picked()));
        }
        Ok(result)
    })
}

fn save_settings(
    incoming: &Map<String, Value>,
    language: Option<&str>,
) -> Result<(Value, bool), String> {
    let mut restart_language = false;
    store::with_gate(|| {
        let mut current = schema::read_settings_checked()?;
        let previous = schema::normalize_checked(&current)?;
        {
            let cur_obj = current
                .as_object_mut()
                .ok_or_else(|| locales::message("settings.missingSettingsBody", &[]))?;
            for (k, v) in incoming {
                if !cur_obj.contains_key(k) {
                    return Err(locales::message(
                        "settings.unknownSettingName",
                        &[("name", k.clone())],
                    ));
                }
                cur_obj.insert(k.clone(), v.clone());
            }
        }
        let mut settings = schema::normalize_checked(&current)?;
        let recording_changed = previous.get("recordingKeybind") != settings.get("recordingKeybind")
            || previous.get("recordingKeybindExtra") != settings.get("recordingKeybindExtra");
        if recording_changed && let Some(obj) = settings.as_object_mut() {
            obj.insert("recordingStopKeybind".into(), Value::Null);
            obj.insert("recordingStopKeybindExtra".into(), Value::Null);
        }
        let open_clips_changed = previous.get("openClipsKeybind") != settings.get("openClipsKeybind")
            || previous.get("openClipsKeybindExtra") != settings.get("openClipsKeybindExtra");
        if open_clips_changed && !hotkeys::apply_open_clips_hotkeys(&settings) {
            return Ok((
                json!({ "ok": false, "message": locales::message("controls.couldNotSaveTheHotkey", &[]) }),
                false,
            ));
        }
        if let Some(lang) = language {
            let (ok, restart) = locales::apply_to_obs(lang);
            if !ok {
                return Err(locales::message("settings.languageNotSaved", &[]));
            }
            restart_language = restart;
        }
        if settings.get("appIcon").and_then(Value::as_str) == Some("custom") {
            let custom_path = settings
                .get("appIconCustomPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(imported) = schema::import_custom_icon(custom_path) {
                if let Some(obj) = settings.as_object_mut() {
                    obj.insert("appIcon".into(), Value::String(imported));
                    obj.insert("appIconCustomPath".into(), Value::String(String::new()));
                }
                settings = schema::normalize_checked(&settings)?;
            }
        }
        state().log_enabled.store(
            schema::development_flag(&settings, "debugLoggingEnabled"),
            Ordering::Relaxed,
        );
        let mut hotkey_release = hotkeys::ensure_hotkey_capture_released(
            hotkeys::hotkey_signature(&previous) != hotkeys::hotkey_signature(&settings),
        );

        let wrap_live = |settings: Value, hr: &Value, live: &Value| -> Value {
            json!({
                "ok": true,
                "settings": settings,
                "applied": concat_arrays(hr.get("applied"), live.get("applied")),
                "warnings": concat_arrays(hr.get("warnings"), live.get("warnings")),
                "restartRequired": false,
                "restartReason": "",
            })
        };

        if !test_incoming_settings_changed(incoming, &previous, &settings) {
            if overlay_live::test_overlay_color_request(incoming) {
                let live = overlay_live::apply_overlay_opacity_for_style_live(&settings);
                return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
            }
            return Ok((
                json!({
                    "ok": true,
                    "settings": settings,
                    "applied": hotkey_release["applied"],
                    "warnings": hotkey_release["warnings"],
                    "restartRequired": false,
                    "restartReason": "",
                }),
                restart_language,
            ));
        }

        if test_screenshare_capture_only_request(incoming) {
            schema::write_settings(&settings);
            let preset = recording::get_preset_spec(
                settings.get("recordingPreset").and_then(Value::as_str).unwrap_or(""),
                &settings,
            );
            let live = overlay_live::apply_screenshare_capture_live(&settings, Some(&preset));
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }

        if test_discord_output_only_request(incoming) {
            let live = live_apply::apply_discord_output_live(&settings);
            if live.get("ok").and_then(Value::as_bool) != Some(true) {
                return Ok((
                    json!({
                        "ok": false,
                        "settings": previous,
                        "applied": live["applied"],
                        "warnings": live["warnings"],
                        "message": live["message"],
                        "restartRequired": false,
                        "restartReason": "",
                    }),
                    restart_language,
                ));
            }
            schema::write_settings(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }

        schema::write_settings(&settings);

        if test_only_storage_limit_changed(&previous, &settings)
            || test_only_keys_changed(&previous, &settings, BEHAVIOR_KEYS)
        {
            return Ok((
                json!({
                    "ok": true,
                    "settings": settings,
                    "applied": hotkey_release["applied"],
                    "warnings": hotkey_release["warnings"],
                    "restartRequired": false,
                    "restartReason": "",
                }),
                restart_language,
            ));
        }
        if test_only_keys_changed(&previous, &settings, CAPTURE_DISPLAY_KEYS) {
            let live = schema::apply_capture_display_live(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_keys_changed(&previous, &settings, CURSOR_KEYS) {
            let live = overlay_live::apply_cursor_live(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_keys_changed(&previous, &settings, STARTUP_KEYS) {
            let startup = obs_config::set_obs_startup_setting(
                settings
                    .get("obsStartupEnabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            );
            let mut applied = Vec::new();
            let mut warned = Vec::new();
            if startup.get("ok").and_then(Value::as_bool) == Some(true) {
                applied.push(json!("Windows startup"));
            } else {
                let err = startup
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                warned.push(json!(locales::message(
                    "settings.startupRejectedError",
                    &[("error", err)],
                )));
            }
            let live = json!({ "applied": applied, "warnings": warned });
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_sleep_override_changed(&previous, &settings) {
            let live = obs_config::apply_sleep_override_setting(
                settings
                    .get("allowSleepWhileActive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            );
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_motion_blur_changed(&previous, &settings) {
            let live = live_apply::apply_motion_blur_live(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if live_apply::test_only_mic_changed(&previous, &settings) {
            let live = live_apply::apply_mic_live(&mut settings, &previous);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if live_apply::test_only_recording_audio_changed(&previous, &settings) {
            let live = live_apply::apply_recording_audio_live(&settings, None);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if live_apply::test_only_audio_volumes_changed(&previous, &settings) {
            let live = live_apply::apply_audio_volumes_live(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_overlay_visual_changed(&previous, &settings) {
            let live = overlay_live::apply_overlay_visual_settings_live(&previous, &settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_screenshare_capture_changed(&previous, &settings) {
            let preset = recording::get_preset_spec(
                settings.get("recordingPreset").and_then(Value::as_str).unwrap_or(""),
                &settings,
            );
            let live = overlay_live::apply_screenshare_capture_live(&settings, Some(&preset));
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }
        if test_only_app_icon_changed(&previous, &settings) {
            let live = apply_app_icon_live(&settings);
            return Ok((wrap_live(settings, &hotkey_release, &live), restart_language));
        }

        let next_theme = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
        if previous.get("theme").and_then(Value::as_str) != Some(next_theme)
            || ((next_theme == "custom" || next_theme.starts_with("user/"))
                && previous.get("themeCustom") != settings.get("themeCustom"))
        {
            let _ = themes::apply_to_obs(&settings);
        }

        let overlay_style_changed = previous.get("overlayStyle") != settings.get("overlayStyle");
        let overlay_geometry_changed = [
            "overlayPosition",
            "recordingPreset",
            "overlayOpacity",
            "overlayScale",
            "overlayRotation",
            "overlayFlipH",
            "overlayHueShift",
            "overlayColorMultiply",
            "overlayColorAdd",
        ]
        .iter()
        .any(|k| previous.get(*k) != settings.get(*k));
        let motion_blur_changed = previous.get("motionBlurEnabled")
            != settings.get("motionBlurEnabled")
            || previous.get("motionBlurStrength") != settings.get("motionBlurStrength");
        let bongo_mode_changed = scene_json::bongo_settings_changed(&previous, &settings);
        let input_overlay_layout_changed =
            scene_json::input_overlay_layout_changed(&previous, &settings);
        let apply_overlay = overlay_style_changed
            || overlay_geometry_changed
            || bongo_mode_changed
            || input_overlay_layout_changed;
        let recreate_bongo = (overlay_style_changed || bongo_mode_changed)
            && settings.get("overlayStyle").and_then(Value::as_str) == Some("bongo_cat");
        let restart_obs = test_restart_required(&previous, &settings);
        let apply_video_settings = test_runtime_video_settings_changed(&previous, &settings);
        let apply_replay_buffer_output = test_replay_buffer_output_changed(&previous, &settings);
        let apply_runtime_outputs =
            restart_obs || apply_video_settings || apply_replay_buffer_output;

        if previous.get("captureDisplay") != settings.get("captureDisplay") {
            let display = schema::apply_capture_display_live(&settings);
            let next_applied = concat_arrays(hotkey_release.get("applied"), display.get("applied"));
            let next_warnings =
                concat_arrays(hotkey_release.get("warnings"), display.get("warnings"));
            if let Some(obj) = hotkey_release.as_object_mut() {
                obj.insert("applied".into(), next_applied);
                obj.insert("warnings".into(), next_warnings);
            }
        }

        let rebuild_io = input_overlay_layout_changed
            && settings.get("overlayStyle").and_then(Value::as_str) == Some("input_overlay");
        let apply_sleep =
            previous.get("allowSleepWhileActive") != settings.get("allowSleepWhileActive");
        let mic_changed = live_apply::mic_keys_changed(&previous, &settings);
        let audio_vol_changed = live_apply::audio_volume_keys_changed(&previous, &settings);
        let apply_screenshare_capture = !test_only_keys_changed(&previous, &settings, OVERLAY_PLACEMENT_KEYS);
        let mut live_result = live_apply::apply_live_settings(
            &mut settings,
            live_apply::ApplyLiveOptions {
                restart_obs,
                apply_overlay,
                recreate_bongo,
                apply_motion_blur: motion_blur_changed,
                apply_runtime_outputs,
                apply_video_settings,
                apply_replay_buffer_output,
                previous_mic: if mic_changed { Some(&previous) } else { None },
                apply_audio_volumes: audio_vol_changed,
                rebuild_input_overlay: rebuild_io,
                apply_sleep,
                apply_screenshare_capture,
            },
        );

        if previous.get("appIcon") != settings.get("appIcon")
            || previous.get("appIconCustomPath") != settings.get("appIconCustomPath")
            || previous.get("appIconRecordingDot") != settings.get("appIconRecordingDot")
        {
            let icon_live = apply_app_icon_live(&settings);
            let merged = concat_arrays(live_result.get("applied"), icon_live.get("applied"));
            if let Some(obj) = live_result.as_object_mut() {
                obj.insert("applied".into(), merged);
            }
        }

        Ok((
            json!({
                "ok": true,
                "settings": settings,
                "applied": concat_arrays(hotkey_release.get("applied"), live_result.get("applied")),
                "warnings": concat_arrays(hotkey_release.get("warnings"), live_result.get("warnings")),
                "restartRequired": live_result["restartRequired"],
                "restartReason": live_result["restartReason"],
            }),
            restart_language,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_and_fast_path_detection() {
        let base = schema::get_default_settings();
        let mut changed_theme = base.clone();
        changed_theme["theme"] = json!("medal");
        assert!(test_restart_required(&base, &changed_theme));

        let mut changed_scale = base.clone();
        changed_scale["downscaleHeight"] = json!(720);
        assert!(!test_restart_required(&base, &changed_scale));
        assert!(test_runtime_video_settings_changed(&base, &changed_scale));
        assert!(test_replay_buffer_output_changed(&base, &changed_scale));

        let mut changed_storage = base.clone();
        changed_storage["storageLimitGb"] = json!(50);
        assert!(test_only_storage_limit_changed(&base, &changed_storage));
        assert!(!test_only_keys_changed(&base, &changed_storage, BEHAVIOR_KEYS));

        let mut changed_behavior = base.clone();
        changed_behavior["autoCopyLink"] = json!(false);
        assert!(test_only_keys_changed(&base, &changed_behavior, BEHAVIOR_KEYS));

        let mut inc_discord = Map::new();
        inc_discord.insert("discord_projector_enabled".into(), json!(true));
        assert!(test_discord_output_only_request(&inc_discord));
        assert!(!test_screenshare_capture_only_request(&inc_discord));

        let mut inc_cap = Map::new();
        inc_cap.insert("screenshareCaptureMode".into(), json!("desktop"));
        assert!(test_screenshare_capture_only_request(&inc_cap));
        assert!(!test_discord_output_only_request(&inc_cap));
    }

    #[test]
    fn theme_menu_colors_and_concat_arrays() {
        let colors = theme_menu_colors(&json!({ "theme": "default" }));
        assert_eq!(colors["bg"], "#1D1F26");
        assert_eq!(colors["accent"], "#284CB8");
        assert_eq!(colors["onAccent"], "#FFFFFF");

        let merged = concat_arrays(Some(&json!(["a"])), Some(&json!(["b", "c"])));
        assert_eq!(merged, json!(["a", "b", "c"]));
    }
}
