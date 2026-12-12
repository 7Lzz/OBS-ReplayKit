// single source of truth for shared ReplayKit constants; xtask sync-shared reads these constants directly from replaykit-shared to generate the C++ headers and helper-endpoint.js, xtask pack-bundle reads the BUNDLE_* constants directly, and xtask i18n reads LANGUAGE_SUPPORTED_CODES directly

// where the helper listens, the one place that address is set: compiled into the setup and the helper, and xtask sync-shared writes it out for the native plugin and the controls dock on every build. pages served by the helper take it from their own origin
pub const HELPER_ENDPOINT_HOST: &str = "127.0.0.1";
pub const HELPER_ENDPOINT_PORT: i32 = 8767;
pub const HELPER_ORIGIN: &str = "http://127.0.0.1:8767";
// the ports the helper falls back to, in order, when windows set the main port aside (the installer reserves it, so that only happens until the next install or update) or another program holds it; far from the main port since windows sets ports aside in blocks
pub const HELPER_ENDPOINT_FALLBACK_PORTS: [u16; 3] = [28767, 38767, 48767];

// the named pipe between the native plugin, which serves it, and the helper: xtask sync-shared writes both values into shared_values.hpp for the plugin
pub const IPC_PIPE_NAME: &str = "OBSReplayKitIpc";
// the longest line either side takes, in utf8 bytes without the newline; the plugin drops the connection on a line that runs past it
pub const IPC_PIPE_MAX_LINE_BYTES: i32 = 61440;

// the folder of replaykit inside the obs config folder (%APPDATA%\obs-studio\obs-replayKit), where everything it installs and keeps lives, and the helper exe in it; every release installs there and the release bundle keeps it under obs-studio, so neither ever changes. xtask sync-shared writes them out for the plugin, the process host and the bundle pack step
pub const REPLAYKIT_FOLDER_NAME: &str = "obs-replayKit";
pub const REPLAYKIT_FOLDER_DOCK_FOLDER: &str = "obs-custom-dock";
pub const REPLAYKIT_FOLDER_HELPER_EXE: &str = "scripts\\helper\\OBSReplayKit.exe";
// the folder under %LOCALAPPDATA% with the cached setup exe the in-app uninstall starts, the streamable sign-in profile and the speech engine of auto subtitles, which an uninstall clears
pub const REPLAYKIT_FOLDER_LOCAL_NAME: &str = "OBS ReplayKit";
pub const REPLAYKIT_FOLDER_SETUP_EXE: &str = "OBSReplayKitSetup.exe";
pub const REPLAYKIT_FOLDER_STREAMABLE_PROFILE_FOLDER: &str = "StreamableProfile";
pub const REPLAYKIT_FOLDER_SPEECH_FOLDER: &str = "speech";

// the github repository replaykit is released from: the helper checks its releases, the setup names it in its downloads and points to its release page, and xtask sync-shared writes the page into shared_values.hpp for the link in the obs settings column of the plugin
pub const REPLAYKIT_REPO_OWNER: &str = "7Lzz";
pub const REPLAYKIT_REPO_NAME: &str = "OBS-ReplayKit";
pub const REPLAYKIT_REPO_PAGE: &str = "https://github.com/7Lzz/OBS-ReplayKit";
pub const REPLAYKIT_REPO_LATEST_RELEASE_PAGE: &str = "https://github.com/7Lzz/OBS-ReplayKit/releases/latest";

// where the settings and the saved state of replaykit live: the user-data folder inside obs-replayKit, so the files of the user are apart from what replaykit ships. older installs kept them straight in obs-replayKit, and before that under scripts\ and scripts\helper\; state_layout::run moves them over once, and until a file has been moved resolve keeps pointing at the old copy, so real data is never shadowed by an empty file in the new place. compiled into both the setup and the helper, and xtask sync-shared writes Folder out for the plugin
pub const STATE_LAYOUT_FOLDER: &str = "user-data";
pub const STATE_LAYOUT_STREAMABLE_CREDENTIALS_FOLDER: &str = "OBS Streamable Helper";
pub const STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE: &str = "auth.dat";
pub const STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE: &str = "auth_cookies.txt";
pub const STATE_LAYOUT_SETTINGS_FILE: &str = "replaykit_settings.json";
pub const STATE_LAYOUT_HOTKEY_SIGNAL_FILE: &str = "hotkey_capture_signal.json";
pub const STATE_LAYOUT_HELPER_CONFIG_FILE: &str = "helper_config.json";
pub const STATE_LAYOUT_CLIPS_DB_FILE: &str = "clips_db.json";
pub const STATE_LAYOUT_CLIPS_INDEX_FILE: &str = "clips_index.json";
pub const STATE_LAYOUT_CLIPS_INDEX_ERROR_FILE: &str = "clips_index.json.error.txt";
pub const STATE_LAYOUT_COMPRESSION_HISTORY_FILE: &str = "compression_history.json";
pub const STATE_LAYOUT_GAME_MAPPINGS_FILE: &str = "game_mappings.json";
pub const STATE_LAYOUT_PROFILE_PICTURE_FILE: &str = "profile_picture.png";
pub const STATE_LAYOUT_DELETED_HISTORY_FILE: &str = "deleted_history.json";
// the hidden folder in each clip folder the deleted items wait in; a name no game folder can be adopted by, since the files in it go by ids the clips db does not know
pub const STATE_LAYOUT_DELETED_HISTORY_FOLDER: &str = ".replaykit-deleted";
pub const STATE_LAYOUT_EDIT_DRAFTS_FILE: &str = "edit_drafts.json";
pub const STATE_LAYOUT_EDITOR_PRESETS_FILE: &str = "editor_presets.json";
pub const STATE_LAYOUT_NOTIFICATIONS_FILE: &str = "notifications.json";
pub const STATE_LAYOUT_DEFAULTS_APPLIED_FILE: &str = "defaults_applied.json";
pub const STATE_LAYOUT_WINDOW_STATE_FILE: &str = "window_state.ini";
// the share preview card: the image picked for it re-saved as png, the video picked for it converted to mp4 with its sound as a wav, its sound converted to wav, the default sound replaykit ships converted to wav, and the card the plugin draws from them for the share window
pub const STATE_LAYOUT_SHARE_COVER_IMAGE_FILE: &str = "share_cover_image.png";
pub const STATE_LAYOUT_SHARE_COVER_VIDEO_FILE: &str = "share_cover_video.mp4";
pub const STATE_LAYOUT_SHARE_COVER_VIDEO_SOUND_FILE: &str = "share_cover_video_sound.wav";
pub const STATE_LAYOUT_SHARE_COVER_VIDEO_SELECTION_FILE: &str = "share_cover_video_selection.txt";
pub const STATE_LAYOUT_SHARE_COVER_SOUND_FILE: &str = "share_cover_sound.wav";
pub const STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE: &str = "share_cover_default_sound.wav";
pub const STATE_LAYOUT_SHARE_COVER_CARD_FILE: &str = "share_cover_card.png";
// written by the patched obs browser when antivirus stops a page process of the role host, holding the stamp of the host files it stopped, so the next start of obs runs the pages without the host until those files change or the setup window runs again; new, so it has no old places
pub const STATE_LAYOUT_ROLE_HOST_STOPPED_FILE: &str = "role_host_stopped.txt";
// the hand-off between the installer and a helper that can still be the one of the release before, so it keeps its place in the folder root
pub const STATE_LAYOUT_UPDATE_PENDING_FILE: &str = "update_pending.json";

// the places each state file lived before the state folder, relative to the replaykit folder, newest first; plain literals, since xtask sync-shared reads them to give the plugin the same old places
pub const STATE_OLD_PLACES: &[(&str, &[&str])] = &[
    ("replaykit_settings.json", &["", "scripts/"]),
    ("hotkey_capture_signal.json", &["", "scripts/"]),
    ("helper_config.json", &["", "scripts/helper/"]),
    ("clips_db.json", &["", "scripts/helper/"]),
    ("clips_index.json", &["", "scripts/helper/"]),
    ("clips_index.json.error.txt", &[""]),
    ("compression_history.json", &[""]),
    ("game_mappings.json", &[""]),
    ("profile_picture.png", &[""]),
    ("deleted_history.json", &[""]),
    ("edit_drafts.json", &[""]),
    ("editor_presets.json", &[""]),
    ("notifications.json", &[""]),
    ("defaults_applied.json", &[""]),
    ("window_state.ini", &[""]),
    // new with the share window, so the root never held them and the move finds nothing
    ("share_cover_image.png", &[""]),
    ("share_cover_video.mp4", &[""]),
    ("share_cover_video_sound.wav", &[""]),
    ("share_cover_video_selection.txt", &[""]),
    ("share_cover_sound.wav", &[""]),
    ("share_cover_default_sound.wav", &[""]),
    ("share_cover_card.png", &[""]),
];

// what replaykit can lose at any time lives in its own folder under %TEMP%: logs, scratch files, caches. only the names two programs have to agree on are here (the installer, the helper and the plugin each read or write them); a folder only one of them uses is named by that one
// plain literals, since xtask sync-shared reads them to give the plugin the same folders
pub const TEMP_LAYOUT_FOLDER: &str = "ReplayKit";
pub const TEMP_LAYOUT_LOGS_FOLDER: &str = "logs";
pub const TEMP_LAYOUT_SCRATCH_FOLDER: &str = "scratch";
// inside the scratch folder: the pieces of the clip buffer on disk, written by the plugin and joined by the helper
pub const TEMP_LAYOUT_CLIP_BUFFER_FOLDER: &str = "clip-buffer";
// inside the logs folder: the installer writes how an update ended and its own pid, and the helper reads both
pub const TEMP_LAYOUT_UPDATE_RESULT_FILE: &str = "update_result.json";
pub const TEMP_LAYOUT_UPDATE_PID_FILE: &str = "update_pid";
pub const TEMP_LAYOUT_UPDATE_ATTEMPT_FILE: &str = "update_attempt";
// inside the logs folder: the share window writes its log there and the helper reads it for the sdk
pub const TEMP_LAYOUT_SHARE_WINDOW_LOG_FILE: &str = "share-window.log";
// at the root of the temp folder: the port the running helper listens on, written by the helper once it is bound and read by the plugin, the installer and the helper modes that call it
pub const TEMP_LAYOUT_HELPER_PORT_FILE: &str = "helper_port";
// the helper downloads an update into a folder of this prefix and a guid, and the installer deletes only a folder of that shape
pub const TEMP_LAYOUT_UPDATE_FOLDER_PREFIX: &str = "update-";

// the names the share window, the plugin, the helper and the installer have to agree on; plain literals, since xtask sync-shared writes them into shared_values.hpp for the plugin and the window
// the program that owns the window discord streams for share preview and outlives obs
pub const SHARE_WINDOW_EXE_NAME: &str = "ReplayKitShare.exe";
// the folder under obs-replayKit it installs to
pub const SHARE_WINDOW_FOLDER: &str = "share-window";
// the kernel object names, all in the session local namespace
pub const SHARE_WINDOW_PIPE_NAME: &str = "ReplayKitShareWindow";
pub const SHARE_WINDOW_STATE_MAPPING_NAME: &str = "ReplayKitShareWindow.State";
pub const SHARE_WINDOW_FRAME_EVENT_NAME: &str = "ReplayKitShareWindow.Frame";
pub const SHARE_WINDOW_AUDIO_EVENT_NAME: &str = "ReplayKitShareWindow.Audio";
pub const SHARE_WINDOW_INSTANCE_MUTEX_NAME: &str = "ReplayKitShareWindow.Instance";
pub const SHARE_WINDOW_WINDOW_CLASS: &str = "ReplayKitShareWindow";
// bumps whenever the shared state, the pipe commands or what they mean change, so an older window still running after an update is replaced instead of misread
pub const SHARE_WINDOW_PROTOCOL_VERSION: i32 = 2;
// max UTF-8 byte length of a single line on the share-window command pipe (both server and helper client)
pub const SHARE_WINDOW_PIPE_MAX_LINE_BYTES: usize = 4096;
// max bytes allowed when reading replaykit_settings.json across plugin and helper
pub const SETTINGS_FILE_MAX_BYTES: usize = 4 * 1024 * 1024;

// the live program picture the plugin hands the helper for page previews (the overlay preview of settings and setup); plain literals, since xtask sync-shared writes them into shared_values.hpp for the plugin
// the session local file mapping the plugin writes the newest jpeg into and the helper reads it from
pub const PROGRAM_PREVIEW_MAPPING_NAME: &str = "ReplayKitProgramPreview.Frame";
// the whole mapping, header included; a frame that does not fit is dropped
pub const PROGRAM_PREVIEW_MAPPING_BYTES: i32 = 4194304;
// four little endian uint32 at the start (sequence, jpeg length, width, height), then the jpeg; the sequence is odd while the plugin writes and even once a frame is whole, so a reader that sees it change or odd reads again
pub const PROGRAM_PREVIEW_HEADER_BYTES: i32 = 16;
// the width the plugin scales the program to, keeping its aspect
pub const PROGRAM_PREVIEW_WIDTH: i32 = 960;
pub const PROGRAM_PREVIEW_JPEG_QUALITY: i32 = 75;

// the windows replaykit opens beside obs: the titles the helper finds them by and the smallest size each may be resized to, in logical pixels; xtask sync-shared writes them into shared_values.hpp for the plugin, which makes the windows
pub const WINDOW_LAYOUT_SETTINGS_TITLE: &str = "ReplayKit Settings";
pub const WINDOW_LAYOUT_SETTINGS_MIN_WIDTH: i32 = 700;
pub const WINDOW_LAYOUT_SETTINGS_MIN_HEIGHT: i32 = 500;
pub const WINDOW_LAYOUT_CLIPS_TITLE: &str = "Clips";
pub const WINDOW_LAYOUT_CLIPS_MIN_WIDTH: i32 = 850;
pub const WINDOW_LAYOUT_CLIPS_MIN_HEIGHT: i32 = 620;
pub const WINDOW_LAYOUT_SETUP_TITLE: &str = "ReplayKit Setup";
pub const WINDOW_LAYOUT_SETUP_MIN_WIDTH: i32 = 640;
pub const WINDOW_LAYOUT_SETUP_MIN_HEIGHT: i32 = 520;
pub const WINDOW_LAYOUT_UPDATE_TITLE: &str = "ReplayKit Update";
pub const WINDOW_LAYOUT_UPDATE_MIN_WIDTH: i32 = 480;
pub const WINDOW_LAYOUT_UPDATE_MIN_HEIGHT: i32 = 400;

// the browser dock of obs that carries the controls page: the setup writes its entry into ExtraBrowserDocks of user.ini, and xtask sync-shared writes these into shared_values.hpp for the plugin, which finds the dock by them and keeps its title; installs before 2026-09-08 named it LegacyTitle
pub const CONTROLS_DOCK_UUID: &str = "a59ce0ef-5d6f-4a4f-91d9-c7c3c1d4e2b0";
pub const CONTROLS_DOCK_TITLE: &str = "Controls";
pub const CONTROLS_DOCK_LEGACY_TITLE: &str = "Custom Controls";
// the helper page the dock shows: the setup writes it at the main port, and the plugin points the dock at the port the helper really bound
pub const CONTROLS_DOCK_PAGE_PATH: &str = "/controls_app.html";

// the stylesheet with the tokens of the active theme that the helper writes into the dock folder on every theme change and at its start (settings::themes::write_dock_theme_css); the file:// controls dock links it, and the setup windows, which run without the helper, read it to look like the rest of replaykit
pub const THEME_SHEET_FILE_NAME: &str = "rk-theme.css";
// the obs theme the helper generates for a replaykit theme: its id in user.ini and its file in the themes folder of obs, which an uninstall takes away
pub const THEME_SHEET_OBS_THEME_ID_PREFIX: &str = "com.replaykit.theme.";
pub const THEME_SHEET_OBS_THEME_FILE_PREFIX: &str = "rk_";

// the AppUserModelID the clip notifications are shown under: the helper registers it for its toasts, and the setup stamps it on the obs start menu shortcut, which windows needs before an unpackaged app may show a toast, and takes it away on uninstall
pub const TOAST_IDENTITY_APP_ID: &str = "OBS.ReplayKit.Clips";

// the windows mixer shows audio sessions that share a grouping id as one slider; obs (the plugin) and its page host (the browser and helper roles) put their sessions under this one, and xtask sync-shared writes it into obs_audio_group.hpp for both
pub const AUDIO_GROUP_OBS_SESSION_GROUP: &str = "3c7e91a4-0b2d-4f6e-8a15-7d9c2e4b6f02";

// the command line every launch of obs by replaykit carries: the installer, the restart, update and elevation relaunch of the helper and the startup shortcut; the elevation of the plugin tells by it whether obs was started that way (xtask sync-shared writes it into shared_values.hpp)
// a background colour so the window is never white while it starts, and one renderer for every page of the same site with a v8 that favours size over speed, to keep the browser of the window small; obs passes its launch flags on to its browser
pub const OBS_LAUNCH_ARGUMENTS: &str = "--background-color=ff272a33 --default-background-color=ff272a33 --disable-direct-composition-video-overlays --process-per-site --js-flags=--optimize-for-size";
// the shortcut in the startup folder of the user that starts obs at sign in, which the installer and the Windows startup setting both write, and the run key value older releases used in its place
pub const OBS_LAUNCH_STARTUP_SHORTCUT_NAME: &str = "OBS ReplayKit.lnk";
pub const OBS_LAUNCH_LEGACY_RUN_VALUE_NAME: &str = "OBS ReplayKit";

pub const OBS_EXIT_GRACEFUL_WAIT_MS: i32 = 15000;
pub const OBS_EXIT_FORCE_WAIT_MS: i32 = 10000;
pub const OBS_EXIT_SETUP_GATE_WAIT_MS: i32 = 5000;
// the folder beside obs64.exe that holds the role host, the obs64.exe copy the helper and the browser pages run under so they show as obs
pub const OBS_EXIT_ROLE_HOST_FOLDER: &str = "replaykit-host";
pub const ROLE_HOST_EXE_NAME: &str = "obs64.exe";
pub const ROLE_HOST_VERSION_EXPORT: &str = "ProcessHostVersion";
pub const ROLE_HOST_HELPER_ARG: &str = "--replaykit-helper";
// the names obs runs under; the role host shares obs64, so a caller that needs obs itself checks for its folder too
pub const OBS_EXIT_PROCESS_NAMES: &[&str] = &["obs64", "obs32", "obs"];

// the windows audio endpoints as the registry lists them, and the one of them the share preview audio plays to. obs stores endpoint ids in mmdevice format -- {0.0.1.00000000}.<endpoint-guid> for capture, {0.0.0.00000000}.<endpoint-guid> for render. friendly names live under each endpoints properties subkey.
// pkey_device_friendlyname in the mmdevices property store, as the registry names its value
pub const AUDIO_ENDPOINTS_FRIENDLY_NAME_VALUE: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
pub const AUDIO_ENDPOINTS_CAPTURE_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Capture";
pub const AUDIO_ENDPOINTS_RENDER_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Render";
// the render endpoint of the vb-audio cable as the driver names it, and the name the setup gives it
pub const AUDIO_ENDPOINTS_CABLE_RENDER_NAME: &str = "CABLE Input";
pub const AUDIO_ENDPOINTS_SHARE_CABLE_NAME: &str = "OBS Stream Audio";

// the programs the desktop audio capture never records, whatever the recording audio tab says; the installer writes them into the scene it lays out and the helper into the live source, so a program added here reaches both
// every discord build, which the record-only discord source takes instead
pub const DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS: &[&str] = &[
    "Discord.exe",
    "DiscordSystemHelper.exe",
    "DiscordCanary.exe",
    "DiscordPTB.exe",
    "DiscordDevelopment.exe",
];
pub const DESKTOP_EXCLUSIONS_PROGRAMS: &[&str] = &[
    "Discord.exe",
    "DiscordSystemHelper.exe",
    "DiscordCanary.exe",
    "DiscordPTB.exe",
    "DiscordDevelopment.exe",
    "obs64.exe",
    "obs32.exe",
    "obs.exe",
    // the cef subprocess of obs, so clip playback in the docks is not recorded and monitored back into the share
    "obs-browser-page.exe",
    // the helper plays the mic test back thru the speakers
    "OBSReplayKit.exe",
    // the share window plays the share audio into the cable, and once obs restarts it is no longer inside the obs process tree the capture leaves out by itself
    SHARE_WINDOW_EXE_NAME,
];

// the overlay and scene rules both the installer and the helper write into the obs scene collection
pub const OVERLAY_SCENE_BONGO_SOURCE_NAME: &str = "Bongo Cat Overlay";
pub const OVERLAY_SCENE_BONGO_SOURCE_UUID: &str = "c93f3934-0dfd-4f4f-96e4-0abf45423f0f";
pub const OVERLAY_SCENE_BONGO_SOURCE_KIND: &str = "replaykit-bongo";
// the opengl plugin older installs used, still matched so its leftovers get converted or dropped
pub const OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND: &str = "bongobs-cat";
pub const OVERLAY_SCENE_BONGO_SOURCE_WIDTH: f64 = 1280.0;
pub const OVERLAY_SCENE_BONGO_SOURCE_HEIGHT: f64 = 768.0;
pub const OVERLAY_SCENE_WASD_SOURCE_NAME: &str = "WASD Overlay";
pub const OVERLAY_SCENE_MOUSE_SOURCE_NAME: &str = "Mouse Overlay";
// the group that holds the wasd and mouse overlays, which the plugin makes and the obs requests address by its name like a scene; xtask sync-shared writes it out for the plugin
pub const OVERLAY_SCENE_INPUT_OVERLAY_GROUP_NAME: &str = "Group";
pub const OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND: &str = "input-overlay";
pub const OVERLAY_SCENE_OPACITY_FILTER_NAME: &str = "ReplayKit Overlay Opacity";
pub const OVERLAY_SCENE_OPACITY_FILTER_KIND: &str = "color_filter";
pub const OVERLAY_SCENE_OPACITY_FILTER_VERSIONED_KIND: &str = "color_filter_v2";
pub const OVERLAY_SCENE_MOTION_BLUR_FILTER_NAME: &str = "ReplayKit Motion Blur";
pub const OVERLAY_SCENE_MOTION_BLUR_FILTER_KIND: &str = "shader_filter";
// the blur the motion blur filter used before obs-shaderfilter, still matched so it gets replaced
pub const OVERLAY_SCENE_RETIRED_MOTION_BLUR_FILTER_KIND: &str = "obs_composite_blur";
// the three captures of the scene collection, which the capture switch shows one at a time; xtask sync-shared writes them out for the plugin
pub const OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_NAME: &str = "Display Capture";
pub const OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME: &str = "Game Capture";
pub const OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_NAME: &str = "Window Capture";
pub const OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_UUID: &str = "edb2d9d4-7b53-4f3a-a760-61cd03ce9b6c";
pub const OVERLAY_SCENE_DISPLAY_CAPTURE_SOURCE_KIND: &str = "monitor_capture";
pub const OVERLAY_SCENE_GAME_CAPTURE_SOURCE_KIND: &str = "game_capture";
pub const OVERLAY_SCENE_WINDOW_CAPTURE_SOURCE_KIND: &str = "window_capture";
// the three audio sources of the scene collection: the pc audio without discord, discord on its own for the recording only, and the microphone
pub const OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME: &str = "Desktop Audio (excl. Discord)";
pub const OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME: &str = "Discord Audio (record only)";
pub const OVERLAY_SCENE_MIC_SOURCE_NAME: &str = "Audio Input Capture";
// the rnnoise filter of the microphone, matched by the start of its kind since obs keeps a versioned one
pub const OVERLAY_SCENE_MIC_NOISE_FILTER_NAME: &str = "ReplayKit Noise Suppression";
pub const OVERLAY_SCENE_MIC_NOISE_FILTER_KIND_PREFIX: &str = "noise_suppress_filter";
// the card the capture switch of the plugin shows over the captures while a game of the auto game list is open but not in front; the plugin registers its kind and puts it into every scene with a capture, and xtask sync-shared writes both names out for it
pub const OVERLAY_SCENE_FOCUS_CARD_SOURCE_NAME: &str = "Game Out of Focus";
// the key of the modules of a scene collection replaykit keeps its own data under, and the binding of its upload hotkey in it; the plugin saves them and the installer moves the binding the old lua script kept there
pub const OVERLAY_SCENE_SCENE_MODULE_KEY: &str = "replaykit";
pub const OVERLAY_SCENE_UPLOAD_HOTKEY_KEY: &str = "uploadHotkey";
pub const OVERLAY_SCENE_FOCUS_CARD_SOURCE_KIND: &str = "replaykit-focus-card";
// the display the capture is meant to show, stored beside monitor_id on the Display Capture source
pub const OVERLAY_SCENE_WANTED_MONITOR_KEY: &str = "replaykit_wanted_monitor_id";
// the canvas a missing or unreadable video size counts as
pub const OVERLAY_SCENE_FALLBACK_CANVAS_WIDTH: i32 = 1920;
pub const OVERLAY_SCENE_FALLBACK_CANVAS_HEIGHT: i32 = 1080;
pub const OVERLAY_SCENE_INPUT_OVERLAY_GROUP_REF_HEIGHT: f64 = 1440.0;

// the ids obs registers its video encoders under, since a name obs does not know makes recording fail to start; xtask sync-shared writes them into shared_values.hpp for the plugin, which falls back to them when the profile names an encoder that did not load
pub const ENCODER_NVENC_H264: &str = "obs_nvenc_h264_tex";
pub const ENCODER_NVENC_HEVC: &str = "obs_nvenc_hevc_tex";
// the amd encoders of obs-ffmpeg texture-amf
pub const ENCODER_AMF_H264: &str = "h264_texture_amf";
pub const ENCODER_AMF_HEVC: &str = "h265_texture_amf";
// the h.264 quick sync encoder of obs is registered as obs_qsv11_v2
pub const ENCODER_QSV_H264: &str = "obs_qsv11_v2";
pub const ENCODER_QSV_HEVC: &str = "obs_qsv11_hevc";
pub const ENCODER_X264: &str = "obs_x264";

// picks the language obs starts in when user.ini names none, the way obs picks it
pub const LANGUAGE_ENGLISH: &str = "en-US";
pub const LANGUAGE_SUPPORTED_CODES: &str = "en-US,de-DE,es-ES,fr-FR,ja-JP,pt-BR,ru-RU,zh-CN";
pub const SUPPORTED_LOCALES: &[&str] = &["en-US", "de-DE", "es-ES", "fr-FR", "ja-JP", "pt-BR", "ru-RU", "zh-CN"];

// the plain default of every setting the installer and the helper both know; the helper schema and the installer prefs read them from here, and defaults computed on the machine stay with their owner
pub const DEFAULT_RECORDING_PRESET: &str = "balanced";
pub const DEFAULT_COMPRESSION_MODE: &str = "balanced";
// h.264 plays everywhere; hevc stays a choice for smaller files that some phones, browsers and apps cannot play
pub const DEFAULT_CODEC_PREFERENCE: &str = "h264";
pub const DEFAULT_REPLAY_SECONDS: i32 = 90;
// the overlay ships off -- the input-overlay and bongo cat plugins still install so Settings can switch to either, the scene just starts clean
pub const DEFAULT_OVERLAY_STYLE: &str = "off";
pub const DEFAULT_BONGO_MODE: &str = "standard";
pub const DEFAULT_OVERLAY_OPACITY: i32 = 100;
pub const DEFAULT_OVERLAY_SCALE: i32 = 100;
pub const DEFAULT_OVERLAY_ROTATION: i32 = 0;
pub const DEFAULT_OVERLAY_FLIP_H: bool = false;
pub const DEFAULT_OVERLAY_HUE_SHIFT: i32 = 0;
pub const DEFAULT_OVERLAY_COLOR_MULTIPLY: &str = "#ffffff";
pub const DEFAULT_OVERLAY_COLOR_ADD: &str = "#000000";
pub const DEFAULT_OBS_STARTUP_ENABLED: bool = true;
pub const DEFAULT_DISABLE_OBS_CLOSE_WARNING: bool = true;
pub const DEFAULT_CLOSE_TO_TRAY: bool = true;
pub const DEFAULT_ALLOW_SLEEP_WHILE_ACTIVE: bool = true;
pub const DEFAULT_PIN_OBS_TRAY_ICON: bool = true;
pub const DEFAULT_CLIP_NOTIFICATION_ENABLED: bool = true;
pub const DEFAULT_RECORDING_NOTIFICATION_ENABLED: bool = true;
pub const DEFAULT_TRIM_PRECISE_DEFAULT: bool = true;
pub const DEFAULT_DEBUG_LOGGING_ENABLED: bool = false;
// the pc audio, discord and the microphone as tracks of their own in every recording, next to the mixed track 1; on for a new install, and DefaultsMigration turns it on once for an install that existed before
pub const DEFAULT_RECORDING_SEPARATE_AUDIO_TRACKS: bool = true;
pub const DEFAULT_CLIP_SOUND_VOLUME: i32 = 25;
pub const DEFAULT_RECORDING_SOUND_VOLUME: i32 = 25;
pub const DEFAULT_MIC_DEVICE_ID: &str = "default";
// the clip hotkey the bundled basic.ini ships with, and the open clips hotkey alt + z
pub const DEFAULT_CLIP_KEY: &str = "OBS_KEY_F8";
pub const DEFAULT_OPEN_CLIPS_KEY: &str = "OBS_KEY_Z";
pub const DEFAULT_OPEN_CLIPS_MODIFIER: &str = "alt";
pub const DEFAULT_SHARE_MODE: &str = "projector";
pub const DEFAULT_DISCORD_SCREENSHARE_ENABLED: bool = false;
pub const DEFAULT_DISCORD_OUTPUT_MODE: &str = "projector";
pub const DEFAULT_DISCORD_PROJECTOR_ENABLED: bool = true;
pub const DEFAULT_DISCORD_PROJECTOR_WIDTH: i32 = 0;
pub const DEFAULT_DISCORD_PROJECTOR_HEIGHT: i32 = 0;
pub const DEFAULT_DISCORD_PROJECTOR_VISIBLE_PIXELS: i32 = 1;
pub const DEFAULT_DISCORD_PROJECTOR_MONITOR_INDEX: i32 = 0;
pub const DEFAULT_DISCORD_PROJECTOR_EDGE: &str = "bottom";
pub const DEFAULT_DISCORD_PROJECTOR_TITLE_HINT: &str = "OBS ReplayKit Discord Share";
pub const DEFAULT_DISCORD_PROJECTOR_HIDE_TASKBAR: bool = true;
// how long the share window keeps showing its card once obs closed for real or crashed
pub const DEFAULT_SHARE_WINDOW_KEEP: &str = "5m";
// the card of the share window: its background, how an own image or video fills it, the colour of its text and of the box behind the text over an own image or video (#rrggbb, or #rrggbbaa with the opacity in the last byte as the shared colour picker gives it), whether an own video plays its own sound in place of the card sound, the card sound and how loud; the text itself has no constant since its default is the be right back message in the language of obs
pub const DEFAULT_SHARE_COVER_BACKGROUND: &str = "theme";
pub const DEFAULT_SHARE_COVER_FIT: &str = "fit";
pub const DEFAULT_SHARE_COVER_TEXT_COLOR: &str = "#ffffff";
pub const DEFAULT_SHARE_COVER_BOX_COLOR: &str = "#00000096";
pub const DEFAULT_SHARE_COVER_VIDEO_SOUND: bool = true;
pub const DEFAULT_SHARE_COVER_SOUND: &str = "default";
pub const DEFAULT_SHARE_COVER_SOUND_VOLUME: i32 = 25;
pub const DEFAULT_SCREENSHARE_CAPTURE_MODE: &str = "hybrid_auto";
pub const DEFAULT_SCREENSHARE_GAME_WINDOW: &str = "";
pub const DEFAULT_SCREENSHARE_AUTO_GAME_KEEP_FOCUSED: bool = true;
// the game out of focus card stands in for a listed game that is open but not in front
pub const DEFAULT_SCREENSHARE_AUTO_GAME_OUT_OF_FOCUS: bool = false;
pub const DEFAULT_SCREENSHARE_SWITCH_DELAY_SECONDS: f64 = 1.0;
pub const DEFAULT_MOTION_BLUR_ENABLED: bool = false;
pub const DEFAULT_MOTION_BLUR_STRENGTH: f64 = 0.075;

// the ranges and allowed values the installer prefs and the helper normalizer both hold a setting to; the helper also writes the ranges into the pages as RK_SETTING_LIMITS
pub const LIMIT_REPLAY_SECONDS_MIN: i32 = 5;
pub const LIMIT_REPLAY_SECONDS_MAX: i32 = 1200;
pub const LIMIT_FPS_MIN: i32 = 1;
pub const LIMIT_FPS_MAX: i32 = 240;
pub const LIMIT_OVERLAY_OPACITY_MIN: i32 = 0;
pub const LIMIT_OVERLAY_OPACITY_MAX: i32 = 100;
pub const LIMIT_OVERLAY_SCALE_MIN: i32 = 50;
pub const LIMIT_OVERLAY_SCALE_MAX: i32 = 200;
pub const LIMIT_OVERLAY_ROTATION_MIN: i32 = -180;
pub const LIMIT_OVERLAY_ROTATION_MAX: i32 = 180;
pub const LIMIT_OVERLAY_HUE_SHIFT_MIN: f64 = -180.0;
pub const LIMIT_OVERLAY_HUE_SHIFT_MAX: f64 = 180.0;
pub const LIMIT_MOTION_BLUR_STRENGTH_MIN: f64 = 0.0;
pub const LIMIT_MOTION_BLUR_STRENGTH_MAX: f64 = 1.0;
// the clip saved and recording sounds
pub const LIMIT_SOUND_VOLUME_MIN: i32 = 0;
pub const LIMIT_SOUND_VOLUME_MAX: i32 = 100;
pub const LIMIT_DISCORD_PROJECTOR_WIDTH_MAX: i32 = 7680;
pub const LIMIT_DISCORD_PROJECTOR_HEIGHT_MAX: i32 = 4320;
pub const LIMIT_DISCORD_PROJECTOR_MONITOR_INDEX_MAX: i32 = 64;
pub const LIMIT_DISCORD_PROJECTOR_VISIBLE_PIXELS_MAX: i32 = 32;
pub const LIMIT_DISCORD_PROJECTOR_TITLE_HINT_MAX_LENGTH: i32 = 128;
pub const LIMIT_SCREENSHARE_GAME_WINDOW_MAX_LENGTH: i32 = 512;
pub const LIMIT_SCREENSHARE_GAME_OVERRIDES_MAX: usize = 32;
pub const LIMIT_GAME_WINDOW_EXE_MAX: usize = 96;
pub const LIMIT_GAME_WINDOW_TITLE_MAX: usize = 160;
pub const LIMIT_GAME_WINDOW_CLASS_MAX: usize = 120;
pub const LIMIT_GAME_WINDOW_LABEL_MAX: usize = 256;
pub const LIMIT_SCREENSHARE_SWITCH_DELAY_MIN: f64 = 0.05;
pub const LIMIT_SCREENSHARE_SWITCH_DELAY_MAX: f64 = 5.0;
pub const LIMIT_OVERLAY_POSITION_MIN: f64 = -1.0;
pub const LIMIT_OVERLAY_POSITION_MAX: f64 = 2.0;
pub const LIMIT_STORAGE_LIMIT_GB_MAX: i32 = 1_000_000;
pub const LIMIT_STORAGE_LIMIT_PRESETS_GB: &[i32] = &[25, 50, 100, 250, 500, 1024];
pub const LIMIT_SHARE_COVER_TEXT_MAX_LENGTH: i32 = 80;
pub const LIMIT_RECORDING_PRESETS: &[&str] = &["performance", "balanced", "quality"];
// executables that can never be added to or matched by the auto-game list (shared across helper, setup, and C++ plugin)
pub const BLOCKED_GAME_WINDOW_EXES: &[&str] = &[
    "applicationframehost.exe",
    "discord.exe",
    "discordcanary.exe",
    "discorddevelopment.exe",
    "discordptb.exe",
    "discordsystemhelper.exe",
    "dwm.exe",
    "explorer.exe",
    "lockapp.exe",
    "logonui.exe",
    "obs.exe",
    "obs32.exe",
    "obs64.exe",
    "screenclippinghost.exe",
    "searchapp.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "snippingtool.exe",
    "startmenuexperiencehost.exe",
    "systemsettings.exe",
    "taskmgr.exe",
    "textinputhost.exe",
    "time.exe",
    "video.ui.exe",
];
pub const LIMIT_OVERLAY_STYLES: &[&str] = &["input_overlay", "bongo_cat", "off"];
// the modes of the Bango Cat folder, by their folder names
pub const LIMIT_BONGO_MODES: &[&str] = &["standard", "keyboard", "feixue", "mania"];
pub const LIMIT_COMPRESSION_MODES: &[&str] = &["lower_gpu", "balanced", "smaller_files", "tiniest"];
pub const LIMIT_DISCORD_PROJECTOR_EDGES: &[&str] = &["right", "left", "top", "bottom"];
pub const LIMIT_SHARE_WINDOW_KEEP_CHOICES: &[&str] = &["off", "5m", "15m", "1h", "always"];
pub const LIMIT_SHARE_COVER_BACKGROUNDS: &[&str] = &["theme", "image", "video", "lastframe"];
pub const LIMIT_SHARE_COVER_FITS: &[&str] = &["fit", "fill"];
pub const LIMIT_SHARE_COVER_SOUNDS: &[&str] = &["default", "custom", "off"];
pub const LIMIT_SCREENSHARE_CAPTURE_MODES: &[&str] = &["hybrid_auto", "desktop", "game_auto", "game_window"];

// the modifier fields of an obs hotkey binding, in the order obs writes them
pub const HOTKEY_MODIFIERS_ORDER: &[&str] = &["control", "alt", "shift", "command"];

// the powercfg request override that lets windows sleep while obs runs: the process it names and the requests it drops; the installer sets it and the helper changes it with the setting
pub const SLEEP_OVERRIDE_PROCESS: &str = "obs64.exe";
pub const SLEEP_OVERRIDE_REQUESTS: &[&str] = &["DISPLAY", "SYSTEM", "AWAYMODE"];

// the plugin zips of the release bundle and the folder each keeps its files under; xtask pack-bundle reads them directly and the installer opens the zips by the same names, which every earlier release reads too, so they never change
pub const BUNDLE_BANGO_CAT_ZIP: &str = "Bango Cat.zip";
// bongo_cat strips the root, and what follows it is where the files go under the obs folder
pub const BUNDLE_BANGO_CAT_ZIP_ROOT: &str = "Bango Cat/";
pub const BUNDLE_BANGO_CAT_PLUGIN_DIR: &str = "bin/64bit/Bango Cat/";
pub const BUNDLE_PRESETS_ZIP: &str = "input-overlay-presets.zip";
pub const BUNDLE_PRESETS_ZIP_ROOT: &str = "input-overlay-presets/";
pub const BUNDLE_INPUT_OVERLAY_ZIP: &str = "input-overlay-plugin.zip";
pub const BUNDLE_INPUT_OVERLAY_ZIP_ROOT: &str = "input-overlay/";
// win-capture-audio.zip mirrors the obs folder, so win_capture extracts it as it is
pub const BUNDLE_WIN_CAPTURE_AUDIO_ZIP: &str = "win-capture-audio.zip";
pub const BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR: &str = "obs-plugins/64bit/";
pub const BUNDLE_WIN_CAPTURE_AUDIO_DLL: &str = "win-capture-audio.dll";
pub const BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR: &str = "data/obs-plugins/win-capture-audio/";
pub const BUNDLE_INSTALLERS_ZIP: &str = "installers.zip";
pub const BUNDLE_VB_CABLE_PACK: &str = "VBCABLE_Driver_Pack45.zip";
pub const BUNDLE_SHADERFILTER_ZIP: &str = "obs-shaderfilter.zip";
// minimum valid single-file installer exe size (a build missing its embedded bundle is ~3 MB)
pub const MIN_INSTALLER_EXE_BYTES: u64 = 5 * 1024 * 1024;

// pin the archive so later changes to the repository layout cannot break released installers.
pub const VIDEO_TOOLS_ARCHIVE_URL: &str = "https://raw.githubusercontent.com/7Lzz/OBS-ReplayKit/cba0a30cb3112f649dbb51dcef987ca3189654f5/ReplayKit/downloads/ffmpeg-tools.zip";
pub const VIDEO_TOOLS_FFMPEG_SHA256: &str = "ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07";
// the hard link to ffmpeg.exe the helper runs its encodes through, so they read as replaykit in task manager
pub const VIDEO_TOOLS_ENCODER_ALIAS: &str = "OBSReplayKit-Encoder.exe";
pub const VIDEO_TOOLS_FFPROBE_SHA256: &str = "df0199f606faa88e9ad192732a7c3987acfb647663534c297772e17730611a08";
