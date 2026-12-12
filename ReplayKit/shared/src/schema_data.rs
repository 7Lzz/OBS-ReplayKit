// single source of truth for setting defaults/limits and clip editor limits shared across helper, setup, and xtask (check-ui / test-ui)
use crate::overlay_scene;
use crate::values::*;
use serde_json::{Map, Value, json};

pub const CLIP_BUFFER_DISK: &str = "disk";
pub const CLIP_BUFFER_MEMORY: &str = "memory";
pub const OUTPUT_DEVICE_RECORDING_MODE: &str = "output_device";

pub const DEFAULT_FPS: i32 = 60;
pub const DEFAULT_DOWNSCALE_HEIGHT: i32 = 1080;
pub const DEFAULT_DOWNSCALE_FILTER: &str = "lanczos";
pub const DEFAULT_DELETED_HISTORY_DAYS: i32 = 7;
pub const DEFAULT_GIF_FRAME_DELAY: i32 = 3;
pub const DEFAULT_BROWSER_SLEEP_SECONDS: i32 = 30;
pub const DEFAULT_EDITOR_SEEK_STEP: i32 = 5;
pub const DEFAULT_MIC_VOLUME: i32 = 100;
pub const DEFAULT_MIC_SENSITIVITY: i32 = -50;
pub const MIC_VOLUME_MAX: i32 = 200;
pub const MIC_SENSITIVITY_MIN: i32 = -96;
pub const MIC_SENSITIVITY_MAX: i32 = 0;

pub const DOWNSCALE_HEIGHT_MIN: i32 = 240;
pub const DOWNSCALE_HEIGHT_MAX: i32 = 4320;
pub const BONGO_SPEED_MIN: f64 = 0.1;
pub const BONGO_SPEED_MAX: f64 = 3.0;
pub const DELETED_HISTORY_DAYS_MAX: i32 = 30;
pub const FPS_DENOMINATOR_MAX: i32 = 1000;
pub const FPS_LEGACY_MAX: i32 = 1000;
pub const SHARE_COVER_LAYOUT_POSITION_MIN: f64 = 0.0;
pub const SHARE_COVER_LAYOUT_POSITION_MAX: f64 = 100.0;
pub const SHARE_COVER_LAYOUT_SCALE_MIN: i32 = 25;
pub const SHARE_COVER_LAYOUT_SCALE_MAX: i32 = 400;
pub const SHARE_COVER_LAYOUT_ROTATION_MIN: i32 = -180;
pub const SHARE_COVER_LAYOUT_ROTATION_MAX: i32 = 180;

pub const DEFAULT_CUSTOM_KEYS: &[&str] = &["q", "w", "e", "shift", "a", "s", "d", "ctrl", "space"];
// time each gif frame shows, in hundredths of a second: only rates that divide 100 evenly play at an even pace
pub const GIF_FRAME_DELAYS: &[&str] = &["2", "3", "4", "5", "10"];

// clip editor limits & ranges
pub const EDITOR_VIDEO_SPEED_MIN: f64 = 0.1;
pub const EDITOR_VIDEO_SPEED_MAX: f64 = 5.0;
pub const EDITOR_AUDIO_SPEED_MIN: f64 = 0.0625;
pub const EDITOR_AUDIO_SPEED_MAX: f64 = 16.0;
pub const EDITOR_AUDIO_ROWS_MAX: usize = 8;
pub const EDITOR_COMBINED_TRACKS_MAX: usize = 8;
pub const EDITOR_LAYERS_MAX: usize = 50;
pub const EDITOR_SUBTITLE_TEXT_MAX: usize = 300;
pub const EDITOR_PRESET_NAME_MAX: usize = 40;
pub const EDITOR_CLIP_SECONDS_MIN: f64 = 0.5;
pub const EDITOR_GIF_SECONDS_MAX: f64 = 15.0;
pub const EDITOR_VOICEOVER_SECONDS_MAX: i32 = 15 * 60;
pub const EDITOR_PICTURE_SCALE_MIN: f64 = 0.1;
pub const EDITOR_PICTURE_SCALE_MAX: f64 = 3.0;
pub const EDITOR_LAYER_WIDTH_MIN: f64 = 0.02;
pub const EDITOR_LAYER_WIDTH_MAX: f64 = 4.0;
pub const EDITOR_LAYER_POS_MIN: f64 = -0.5;
pub const EDITOR_LAYER_POS_MAX: f64 = 1.5;
pub const EDITOR_LAYER_SRC_MAX: f64 = 86400.0;
pub const EDITOR_LAYER_ASPECT_MIN: f64 = 0.01;
pub const EDITOR_LAYER_ASPECT_MAX: f64 = 100.0;
pub const EDITOR_LAYER_ROTATE_MIN: f64 = -180.0;
pub const EDITOR_LAYER_ROTATE_MAX: f64 = 180.0;
pub const EDITOR_AUDIO_IMPORT_BASE: i32 = 100;
pub const EDITOR_AUDIO_IMPORT_MAX_BYTES: i64 = 512 * 1024 * 1024;
pub const EDITOR_MEDIA_IMPORT_MAX_BYTES: i64 = 50 * 1024 * 1024;
pub const EDITOR_AUDIO_IMPORTS_MAX: usize = 32;
pub const EDITOR_AUDIO_SEGMENTS_MAX: usize = 200;
pub const EDITOR_AUDIO_VOLUME_MAX: f64 = 4.0;
pub const EDITOR_AUDIO_FADE_MAX: f64 = 3600.0;
pub const EDITOR_VIDEO_PIECES_MAX: usize = 64;
pub const EDITOR_VIDEO_OTHER_CLIPS_MAX: usize = 8;
pub const EDITOR_SUBTITLE_ROWS_MAX: usize = 50;
pub const EDITOR_SUBTITLE_CUES_MAX: usize = 2000;
pub const EDITOR_SUBTITLE_LINES_MAX: usize = 20;
pub const EDITOR_SUBTITLE_WORDS_MAX: usize = 20000;
pub const EDITOR_PRESETS_MAX: usize = 100;
pub const EDITOR_RENDER_HEIGHTS: &[i32] = &[0, 720, 1080, 1440, 2160];
pub const EDITOR_RENDER_RATES: &[i32] = &[0, 24, 30, 60, 120, 144];
pub const EDITOR_RENDER_BITRATES_MBPS: &[i32] = &[0, 5, 10, 15, 20, 30, 50];
pub const EDITOR_RENDER_BITRATE_KBPS_MAX: i32 = 200_000;
pub const EDITOR_COLOR_LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];
pub const EDITOR_COLOR_SEPIA: [f64; 9] = [0.393, 0.769, 0.189, 0.349, 0.686, 0.168, 0.272, 0.534, 0.131];
pub const EDITOR_FRAME_RATIOS: &[(&str, i32, i32)] = &[
    ("9:16", 9, 16),
    ("16:9", 16, 9),
    ("16:10", 8, 5),
    ("21:9", 7, 3),
    ("4:3", 4, 3),
    ("1:1", 1, 1),
];
pub const EDITOR_SPEECH_LANGUAGES: &[&str] = &[
    "auto", "en", "es", "pt", "fr", "de", "it", "nl", "pl", "ru", "uk", "tr", "ar", "hi", "ja",
    "ko", "zh", "vi", "id", "th", "sv",
];

pub fn default_theme_custom() -> Value {
    json!({
        "bg": "#161617",
        "panel": "#1D1F26",
        "field": "#2F323C",
        "text": "#FFFFFF",
        "accent": "#284CB8",
        "border": "#3C404D",
        "danger": "#E33B57",
        "gradient": "",
        "gradients": {},
        "dark": true,
    })
}

pub fn default_share_cover_layout() -> Value {
    json!({
        "icon": { "x": 5.5, "y": 92.0, "scale": 40, "rotation": 0 },
        "text": { "x": 50.0, "y": 50.0, "scale": 100, "rotation": 0 },
    })
}

pub fn compression_for_preset(preset: &str) -> &'static str {
    match preset {
        "performance" => "lower_gpu",
        "quality" => "smaller_files",
        _ => "balanced",
    }
}

pub fn setting_defaults_json(recording_scale_mode: &str) -> Value {
    let mut open_clips = Map::new();
    open_clips.insert(DEFAULT_OPEN_CLIPS_MODIFIER.to_string(), Value::Bool(true));
    open_clips.insert("key".to_string(), Value::String(DEFAULT_OPEN_CLIPS_KEY.to_string()));

    json!({
        "recordingPreset": DEFAULT_RECORDING_PRESET,
        "compressionMode": DEFAULT_COMPRESSION_MODE,
        "codecPreference": DEFAULT_CODEC_PREFERENCE,
        "replaySeconds": DEFAULT_REPLAY_SECONDS,
        "fps": DEFAULT_FPS,
        "fpsNumerator": DEFAULT_FPS,
        "fpsDenominator": 1,
        "recordingScaleMode": recording_scale_mode,
        "downscaleHeight": DEFAULT_DOWNSCALE_HEIGHT,
        "downscaleFilter": DEFAULT_DOWNSCALE_FILTER,
        "recordingBuffer": CLIP_BUFFER_DISK,
        "showCursorDisplayCapture": true,
        "showCursorGameCapture": true,
        "showCursorWindowCapture": true,
        "captureDisplay": "primary",
        "clipDir": "",
        "storageLimitGb": 0,
        "storageCompressionType": "fast",
        "deletedHistoryDays": DEFAULT_DELETED_HISTORY_DAYS,
        "clipKeybind": { "key": DEFAULT_CLIP_KEY },
        "recordingKeybind": {},
        "openClipsKeybind": Value::Object(open_clips),
        "screenshotKeybind": {},
        "clipKeybindExtra": {},
        "recordingKeybindExtra": {},
        "recordingStopKeybind": Value::Null,
        "recordingStopKeybindExtra": Value::Null,
        "openClipsKeybindExtra": {},
        "screenshotKeybindExtra": {},
        "overlayStyle": DEFAULT_OVERLAY_STYLE,
        "bongoMode": DEFAULT_BONGO_MODE,
        "bongoKeys": {},
        "bongoLive2d": true,
        "bongoTrack": true,
        "bongoBreath": true,
        "bongoBlink": true,
        "bongoFaces": false,
        "bongoRelativeMouse": true,
        "bongoSpeed": 1.0,
        "inputOverlayKeyboard": overlay_scene::DEFAULT_KEYBOARD,
        "inputOverlayCustomKeys": DEFAULT_CUSTOM_KEYS,
        "inputOverlayMouse": overlay_scene::DEFAULT_MOUSE,
        "overlayOpacity": DEFAULT_OVERLAY_OPACITY,
        "overlayScale": DEFAULT_OVERLAY_SCALE,
        "overlayRotation": DEFAULT_OVERLAY_ROTATION,
        "overlayFlipH": DEFAULT_OVERLAY_FLIP_H,
        "overlayHueShift": DEFAULT_OVERLAY_HUE_SHIFT,
        "overlayColorMultiply": DEFAULT_OVERLAY_COLOR_MULTIPLY,
        "overlayColorAdd": DEFAULT_OVERLAY_COLOR_ADD,
        "overlayPosition": {},
        "obsStartupEnabled": DEFAULT_OBS_STARTUP_ENABLED,
        "runObsAsAdmin": false,
        "disableObsCloseWarning": DEFAULT_DISABLE_OBS_CLOSE_WARNING,
        "disableObsCrashPopup": true,
        "closeToTray": DEFAULT_CLOSE_TO_TRAY,
        "alwaysOnTop": false,
        "browserSleepSeconds": DEFAULT_BROWSER_SLEEP_SECONDS,
        "allowSleepWhileActive": DEFAULT_ALLOW_SLEEP_WHILE_ACTIVE,
        "pinObsTrayIcon": DEFAULT_PIN_OBS_TRAY_ICON,
        "clipNotificationEnabled": DEFAULT_CLIP_NOTIFICATION_ENABLED,
        "recordingNotificationEnabled": DEFAULT_RECORDING_NOTIFICATION_ENABLED,
        "hideNotificationsFromCapture": true,
        "autoCopyLink": true,
        "hevcFixEnabled": true,
        "linkNotificationEnabled": true,
        "startMinimized": true,
        "compressSkipFavorites": true,
        "developmentMode": false,
        "sdkMode": false,
        "checkObsUpdates": false,
        "logInterfaceEvents": false,
        "trimPreciseDefault": DEFAULT_TRIM_PRECISE_DEFAULT,
        "trimGpuEncode": true,
        "showCodecTags": false,
        "gameRecognition": true,
        "discordRichPresence": true,
        "cardDateFormat": "date",
        "uiFont": "Segoe UI",
        "editorAutoplay": false,
        "editorLoopPreview": false,
        "editorSeekStep": DEFAULT_EDITOR_SEEK_STEP,
        "gifFrameDelay": DEFAULT_GIF_FRAME_DELAY,
        "editorWheelZoom": true,
        "editorZoomScaling": "smooth",
        "clipAntialiasing": "none",
        "debugLoggingEnabled": DEFAULT_DEBUG_LOGGING_ENABLED,
        "autoDeleteLogsOnLaunch": true,
        "lastUpdatePromptVersion": "",
        "clipSoundVolume": DEFAULT_CLIP_SOUND_VOLUME,
        "recordingSoundVolume": DEFAULT_RECORDING_SOUND_VOLUME,
        "micDeviceId": DEFAULT_MIC_DEVICE_ID,
        "micVolume": DEFAULT_MIC_VOLUME,
        "micNoiseSuppression": true,
        "micInputSensitivity": DEFAULT_MIC_SENSITIVITY,
        "desktopAudioVolume": 100,
        "discordAudioVolume": 100,
        "recordingAudioMode": "all",
        "recordingAudioApps": {},
        "recordingSeparateAudioTracks": DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS,
        "motionBlurEnabled": DEFAULT_MOTION_BLUR_ENABLED,
        "motionBlurStrength": DEFAULT_MOTION_BLUR_STRENGTH,
        "shareMode": DEFAULT_SHARE_MODE,
        "discord_screenshare_enabled": DEFAULT_DISCORD_SCREENSHARE_ENABLED,
        "discord_output_mode": DEFAULT_DISCORD_OUTPUT_MODE,
        "discord_projector_enabled": DEFAULT_DISCORD_PROJECTOR_ENABLED,
        "discord_projector_width": DEFAULT_DISCORD_PROJECTOR_WIDTH,
        "discord_projector_height": DEFAULT_DISCORD_PROJECTOR_HEIGHT,
        "discord_projector_visible_pixels": DEFAULT_DISCORD_PROJECTOR_VISIBLE_PIXELS,
        "discord_projector_monitor_index": DEFAULT_DISCORD_PROJECTOR_MONITOR_INDEX,
        "discord_projector_edge": DEFAULT_DISCORD_PROJECTOR_EDGE,
        "discord_projector_title_hint": DEFAULT_DISCORD_PROJECTOR_TITLE_HINT,
        "discord_projector_hide_taskbar": DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR,
        "share_window_keep": DEFAULT_SHARE_WINDOW_KEEP,
        "share_cover_background": DEFAULT_SHARE_COVER_BACKGROUND,
        "share_cover_fit": DEFAULT_SHARE_COVER_FIT,
        "share_cover_text": Value::Null,
        "share_cover_text_color": DEFAULT_SHARE_COVER_TEXT_COLOR,
        "share_cover_box_color": DEFAULT_SHARE_COVER_BOX_COLOR,
        "share_cover_video_sound": DEFAULT_SHARE_COVER_VIDEO_SOUND,
        "share_cover_sound": DEFAULT_SHARE_COVER_SOUND,
        "share_cover_sound_volume": DEFAULT_SHARE_COVER_SOUND_VOLUME,
        "share_cover_layout": default_share_cover_layout(),
        "screenshareCaptureMode": DEFAULT_SCREENSHARE_CAPTURE_MODE,
        "screenshareGameWindow": DEFAULT_SCREENSHARE_GAME_WINDOW,
        "screenshareGameOverrides": [],
        "screenshareAutoGameKeepFocused": DEFAULT_SCREENSHARE_AUTO_GAME_KEEP_FOCUSED,
        "screenshareAutoGameOutOfFocus": DEFAULT_SCREENSHARE_AUTO_GAME_OUT_OF_FOCUS,
        "screenshareSwitchDelaySeconds": DEFAULT_SCREENSHARE_SWITCH_DELAY_SECONDS,
        "appIcon": "default",
        "appIconCustomPath": "",
        "appIconRecordingDot": true,
        "theme": "default",
        "themeCustom": default_theme_custom(),
        "interfaceLayout": "clean",
        "setupWizardPending": false,
    })
}

pub fn setting_limits_json() -> Value {
    json!({
        "replaySeconds": { "min": LIMIT_REPLAY_SECONDS_MIN, "max": LIMIT_REPLAY_SECONDS_MAX },
        "fps": { "min": LIMIT_FPS_MIN, "max": LIMIT_FPS_MAX },
        "storageLimitGb": { "min": 0, "max": LIMIT_STORAGE_LIMIT_GB_MAX },
        "downscaleHeight": { "min": DOWNSCALE_HEIGHT_MIN, "max": DOWNSCALE_HEIGHT_MAX },
        "screenshareSwitchDelaySeconds": { "min": LIMIT_SCREENSHARE_SWITCH_DELAY_MIN, "max": LIMIT_SCREENSHARE_SWITCH_DELAY_MAX },
        "clipSoundVolume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "recordingSoundVolume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "share_cover_sound_volume": { "min": LIMIT_SOUND_VOLUME_MIN, "max": LIMIT_SOUND_VOLUME_MAX },
        "share_cover_layout_position": { "min": SHARE_COVER_LAYOUT_POSITION_MIN, "max": SHARE_COVER_LAYOUT_POSITION_MAX },
        "share_cover_layout_scale": { "min": SHARE_COVER_LAYOUT_SCALE_MIN, "max": SHARE_COVER_LAYOUT_SCALE_MAX },
        "share_cover_layout_rotation": { "min": SHARE_COVER_LAYOUT_ROTATION_MIN, "max": SHARE_COVER_LAYOUT_ROTATION_MAX },
        "desktopAudioVolume": { "min": 0, "max": MIC_VOLUME_MAX },
        "discordAudioVolume": { "min": 0, "max": MIC_VOLUME_MAX },
        "micVolume": { "min": 0, "max": MIC_VOLUME_MAX },
        "micInputSensitivity": { "min": MIC_SENSITIVITY_MIN, "max": MIC_SENSITIVITY_MAX },
        "bongoSpeed": { "min": BONGO_SPEED_MIN, "max": BONGO_SPEED_MAX },
        "overlayOpacity": { "min": LIMIT_OVERLAY_OPACITY_MIN, "max": LIMIT_OVERLAY_OPACITY_MAX },
        "overlayScale": { "min": LIMIT_OVERLAY_SCALE_MIN, "max": LIMIT_OVERLAY_SCALE_MAX },
        "overlayRotation": { "min": LIMIT_OVERLAY_ROTATION_MIN, "max": LIMIT_OVERLAY_ROTATION_MAX },
        "overlayHueShift": { "min": LIMIT_OVERLAY_HUE_SHIFT_MIN, "max": LIMIT_OVERLAY_HUE_SHIFT_MAX },
        "motionBlurStrength": { "min": LIMIT_MOTION_BLUR_STRENGTH_MIN, "max": LIMIT_MOTION_BLUR_STRENGTH_MAX },
        "shareCoverTextMaxLength": LIMIT_SHARE_COVER_TEXT_MAX_LENGTH,
        "gameOverridesMax": LIMIT_SCREENSHARE_GAME_OVERRIDES_MAX,
        "gameWindowTokenMax": LIMIT_SCREENSHARE_GAME_WINDOW_MAX_LENGTH,
        "gameWindowExeMax": LIMIT_GAME_WINDOW_EXE_MAX,
        "gameWindowTitleMax": LIMIT_GAME_WINDOW_TITLE_MAX,
        "gameWindowClassMax": LIMIT_GAME_WINDOW_CLASS_MAX,
        "gameWindowLabelMax": LIMIT_GAME_WINDOW_LABEL_MAX,
        "storageLimitPresetsGb": LIMIT_STORAGE_LIMIT_PRESETS_GB,
        "gifFrameDelays": GIF_FRAME_DELAYS,
        "compressionByPreset": {
            "performance": compression_for_preset("performance"),
            "balanced": compression_for_preset("balanced"),
            "quality": compression_for_preset("quality"),
        },
    })
}

pub fn editor_limits_json() -> Value {
    let aspects: Vec<Value> = EDITOR_FRAME_RATIOS
        .iter()
        .map(|(k, w, h)| json!({ "value": k, "w": w, "h": h }))
        .collect();
    json!({
        "videoSpeed": { "min": EDITOR_VIDEO_SPEED_MIN, "max": EDITOR_VIDEO_SPEED_MAX },
        "audioSpeed": { "min": EDITOR_AUDIO_SPEED_MIN, "max": EDITOR_AUDIO_SPEED_MAX },
        "audioRows": EDITOR_AUDIO_ROWS_MAX,
        "combinedTracks": EDITOR_COMBINED_TRACKS_MAX,
        "layers": EDITOR_LAYERS_MAX,
        "subtitleText": EDITOR_SUBTITLE_TEXT_MAX,
        "presetNameMax": EDITOR_PRESET_NAME_MAX,
        "clipSecondsMin": EDITOR_CLIP_SECONDS_MIN,
        "gifSecondsMax": EDITOR_GIF_SECONDS_MAX,
        "voiceoverSecondsMax": EDITOR_VOICEOVER_SECONDS_MAX,
        "pictureScale": { "min": EDITOR_PICTURE_SCALE_MIN, "max": EDITOR_PICTURE_SCALE_MAX },
        "layerWidth": { "min": EDITOR_LAYER_WIDTH_MIN, "max": EDITOR_LAYER_WIDTH_MAX },
        "layerPos": { "min": EDITOR_LAYER_POS_MIN, "max": EDITOR_LAYER_POS_MAX },
        "layerSrcMax": EDITOR_LAYER_SRC_MAX,
        "layerAspect": { "min": EDITOR_LAYER_ASPECT_MIN, "max": EDITOR_LAYER_ASPECT_MAX },
        "layerRotate": { "min": EDITOR_LAYER_ROTATE_MIN, "max": EDITOR_LAYER_ROTATE_MAX },
        "aspects": aspects,
        "renderHeights": EDITOR_RENDER_HEIGHTS,
        "renderFps": EDITOR_RENDER_RATES,
        "renderBitratesMbps": EDITOR_RENDER_BITRATES_MBPS,
        "renderBitrateKbpsMax": EDITOR_RENDER_BITRATE_KBPS_MAX,
        "speechLanguages": EDITOR_SPEECH_LANGUAGES,
        "importBase": EDITOR_AUDIO_IMPORT_BASE,
        "importBytes": EDITOR_AUDIO_IMPORT_MAX_BYTES,
        "mediaImportBytes": EDITOR_MEDIA_IMPORT_MAX_BYTES,
        "audioImportsMax": EDITOR_AUDIO_IMPORTS_MAX,
        "audioSegmentsMax": EDITOR_AUDIO_SEGMENTS_MAX,
        "audioVolumeMax": EDITOR_AUDIO_VOLUME_MAX,
        "audioFadeMax": EDITOR_AUDIO_FADE_MAX,
        "videoPiecesMax": EDITOR_VIDEO_PIECES_MAX,
        "videoOtherClipsMax": EDITOR_VIDEO_OTHER_CLIPS_MAX,
        "subtitleRowsMax": EDITOR_SUBTITLE_ROWS_MAX,
        "subtitleCuesMax": EDITOR_SUBTITLE_CUES_MAX,
        "subtitleLinesMax": EDITOR_SUBTITLE_LINES_MAX,
        "subtitleWordsMax": EDITOR_SUBTITLE_WORDS_MAX,
        "presetsMax": EDITOR_PRESETS_MAX,
        "subtitleRanges": {
            "size": [16, 200],
            "borderWidth": [0, 20],
            "radius": [0, 60],
            "padX": [0, 80],
            "padY": [0, 60],
            "rotate": [-180, 180],
        },
        "subtitleShadow": {
            "offset": 6,
            "blur": 12,
            "assBlur": 6.0,
            "alpha": 0.8,
        },
        "colorRanges": {
            "r": [0.0, 2.0],
            "g": [0.0, 2.0],
            "b": [0.0, 2.0],
            "a": [0.0, 1.0],
            "sat": [0.0, 2.0],
            "hue": [-180.0, 180.0],
            "vib": [-2.0, 2.0],
            "bright": [0.0, 2.0],
            "contrast": [0.0, 3.0],
            "gamma": [0.2, 3.0],
        },
        "colorLuma": EDITOR_COLOR_LUMA,
        "colorSepia": EDITOR_COLOR_SEPIA,
    })
}
