// audio domain: rnnoise denoiser, mic dsp chain, wasapi loopback/devices, recording apps and http routes
pub mod audio_apps;
pub mod audio_routes;
pub mod mic_audio;
pub mod mic_dsp;
pub mod mic_test;
pub mod rnnoise;

pub use audio_apps::{
    NO_APP_EXE, build_capture_list, clean_exe, desktop_audio_exclude_list,
    ensure_desktop_audio_exclusions, get_apps_payload, get_icon_base64, get_icon_png,
    is_builtin_excluded, is_enabled, normalize_choices,
};
pub use mic_audio::{
    DEFAULT_MIC_ID, MAX_RECORD_MINUTES, MAX_RUN_MINUTES, MicDeviceInfo, MicLevel, MicLoopback,
    default_mic_name, is_valid_mic_id, list_active_mics,
};
pub use mic_test::{SENSITIVITY_DEFAULT, SENSITIVITY_MAX, SENSITIVITY_MIN, VOLUME_MAX};

pub fn mic_test_stop() {
    mic_test::stop();
}

pub fn handle_audio_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    audio_routes::handle(r)
}
