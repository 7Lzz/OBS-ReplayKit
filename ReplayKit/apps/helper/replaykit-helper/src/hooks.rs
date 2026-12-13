// integration hooks linking core helper modules to feature domains
use crate::obs_request::ObsResult;
use serde_json::{Value, json};
use std::path::PathBuf;

pub fn window_theme_colors() -> Option<(i32, i32, i32, bool)> {
    let norm = crate::settings::read_settings();
    Some(crate::settings::themes_window_colors(&norm))
}

pub fn window_bg_colorref() -> Option<i32> {
    let norm = crate::settings::read_settings();
    Some(crate::settings::themes_bg_colorref(&norm))
}

pub fn dock_theme_style_tag() -> String {
    let norm = crate::settings::read_settings();
    crate::settings::themes_dock_style_tag(&norm)
}

pub fn ui_font_setting() -> Option<String> {
    let norm = crate::settings::read_settings();
    norm.get("uiFont").and_then(Value::as_str).map(ToOwned::to_owned)
}

pub fn default_settings_json() -> Value {
    crate::settings::get_default_settings()
}

pub fn setting_limits_json() -> Value {
    crate::settings::get_setting_limits()
}

pub fn editor_limits_json() -> Value {
    crate::editor::editor_limits_json()
}

pub fn apply_pending_theme() {
    crate::settings::themes_apply_pending();
}

pub fn share_window_hold_for_obs_return(seconds: i32, reason: &str) {
    crate::discord::share_window_hold_for_obs_return(seconds, reason);
}

pub fn clip_buffer_try_invoke(request_type: &str) -> Option<ObsResult> {
    crate::clips::clip_buffer_try_invoke(request_type)
}

pub fn on_pipe_connected() {
    let norm = crate::settings::read_settings();
    let icon = crate::state::constants::obs_icon_path();
    let s = icon.to_string_lossy();
    crate::pipe_client::send_rk_icon(if icon.is_file() { &s } else { "" });
    let app_icon = crate::settings::resolve_app_icon_path(&norm);
    crate::pipe_client::send_set_icon(&app_icon);
    let dot = norm
        .get("appIconRecordingDot")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    crate::pipe_client::send_set_icon_dot(dot);
}

pub fn on_pipe_disconnected() {
    crate::clips::clip_buffer_forget_disk_state();
}

pub fn kick_first_run_flow() {
    let status = crate::update::get_startup_update_status();
    if status.get("prompt").and_then(Value::as_bool) == Some(true) {
        let ver = status
            .get("latestVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        crate::log::write(&format!(
            "Startup update {ver} is waiting; opening the updater instead of the setup wizard."
        ));
        crate::update::open_update_prompt_window(ver);
        return;
    }
    let setup = crate::settings::get_setup_state();
    if setup.get("pending").and_then(Value::as_bool) == Some(true) {
        crate::state::state()
            .update_check
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .setup_wizard_opened = true;
        crate::pipe_client::send_open_setup();
        crate::log::write(
            "First-run setup wizard is pending; asked the native plugin to open it and bring OBS forward.",
        );
    }
}

pub fn clip_games_observe(payload: &str) {
    crate::games::observe(payload);
}

pub fn clip_games_native_file(payload: &str) {
    crate::games::native_file(payload);
}

pub fn clip_games_bind_save(payload: &str) {
    crate::games::bind_save(payload);
}

pub fn discord_projector_start_at_startup() {
    crate::discord::discord_projector_start_at_startup();
}

pub fn installed_version() -> String {
    crate::update::get_installed_version()
}

pub fn ffmpeg_path() -> String {
    crate::storage::get_tool_paths()
        .get("ffmpeg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn upload_status_snapshot() -> Value {
    crate::upload::get_upload_status_snapshot()
}

pub fn clip_save_status() -> Value {
    crate::clips::clip_buffer_save_status()
}

pub fn clip_folders_status() -> Value {
    crate::clips::clip_folder_worker_status()
}

pub fn stop_clip_folder_watcher() {
    crate::clips::stop_clip_folder_watcher();
}

pub fn stop_mic_test() {
    crate::audio::mic_test_stop();
}

pub fn clear_auth_and_profile() -> bool {
    crate::upload::clear_auth_and_profile()
}

pub fn is_gpu_driver_page(url: &str) -> bool {
    crate::settings::is_gpu_driver_page(url)
}

pub fn pick_path(folder: bool, filter: &str, initial: &str) -> String {
    crate::settings::pick_path(folder, filter, initial)
}

pub fn obs_icon_ico_path() -> Option<PathBuf> {
    crate::clips::media_get_obs_icon_ico()
}

pub fn obs_icon_svg_bytes() -> Vec<u8> {
    crate::clips::media_get_obs_icon_svg()
}

pub fn placeholder_thumbnail_bytes() -> Vec<u8> {
    crate::clips::media_get_placeholder_thumbnail()
}

pub fn resolve_editor_source(raw_name: &str) -> Option<(String, PathBuf)> {
    crate::clips::get_editor_source(raw_name).map(|c| (c.name, c.full))
}

pub fn cached_thumbnail(name: &str, full: &std::path::Path) -> Option<PathBuf> {
    crate::clips::media_get_cached_thumbnail(name, full)
}

pub fn audio_track_path(key: &str, index: &str) -> Option<PathBuf> {
    crate::clips::clip_audio_track_path(key, index)
}

pub fn sdk_update_badge(ver: &str) -> Value {
    crate::update::preview_badge(ver)
}

pub fn sdk_obs_update_badge(ver: &str) -> Value {
    crate::update::obs_preview_badge(ver)
}

pub fn sdk_share_window_state() -> Value {
    crate::discord::share_window_state()
}

pub fn sdk_share_window_card(seconds: i32) -> Value {
    if crate::settings::get_share_preview_flags()
        .get("enabled")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return json!({ "ok": false, "message": "share preview is off" });
    }
    crate::discord::share_window_send(&format!("SHOWCARD {seconds}"))
}

pub fn sdk_capture_state() -> Value {
    crate::games::status()
}

pub fn sdk_discord_stream_state() -> Value {
    crate::discord::discord_stream_state()
}

pub fn sdk_presence_state() -> Value {
    crate::discord::discord_presence_state()
}

pub fn sdk_roblox_state() -> Value {
    crate::games::roblox_state()
}

pub fn sdk_settings_set(body: &str) -> Value {
    crate::settings::save_settings_from_request(body)
}

pub fn sdk_clip_audio(name: &str) -> Value {
    crate::clips::clip_audio_inspect(name)
}

pub fn sdk_account_picture_hidden(hidden: bool) -> Value {
    crate::upload::profile_picture_set_hidden(hidden)
}
