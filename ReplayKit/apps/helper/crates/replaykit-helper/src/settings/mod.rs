// settings, themes, overlays, displays, gpu drivers, pickers and setup/appearance http routes
pub mod bongo_cat_files;
pub mod bridge;
pub mod desktop_color_picker;
pub mod desktop_preview;
pub mod displays;
pub mod file_pickers;
pub mod gpu_drivers;
pub mod hotkeys;
pub mod http;
pub mod input_overlay_layouts;
pub mod live_apply;
pub mod obs_config;
pub mod obs_user_ini;
pub mod overlay_live;
pub mod program_preview;
pub mod recording;
pub mod routes;
pub mod scene_json;
pub mod schema;
pub mod search;
pub mod store;
pub mod themes;

use crate::http::RouteRequest;
use serde_json::{Value, json};

pub fn read_settings() -> Value {
    schema::read_settings()
}

pub fn normalize(raw: &Value) -> Value {
    schema::normalize(raw)
}

pub fn get_default_settings() -> Value {
    schema::get_default_settings()
}

pub fn get_setting_limits() -> Value {
    schema::get_setting_limits()
}

pub fn resolve_app_icon_path(norm: &Value) -> String {
    schema::resolve_app_icon_path(norm)
}

pub fn keep_legacy_default_clip_dir() {
    schema::keep_legacy_default_clip_dir();
}

pub fn save_settings_from_request(body: &str) -> Value {
    http::save_settings_from_request(body)
        .unwrap_or_else(|e| json!({ "ok": false, "message": e }))
}

pub fn get_setup_state() -> Value {
    schema::get_setup_state()
}

pub fn get_share_preview_flags() -> Value {
    live_apply::get_share_preview_flags()
}

pub fn apply_app_icon_at_startup() {
    http::apply_app_icon_at_startup();
}

pub fn ensure_obs_recording_folder_at_startup() {
    http::ensure_obs_recording_folder_at_startup();
}

pub fn ensure_obs_video_matches_settings_at_startup() {
    http::ensure_obs_video_matches_settings_at_startup();
}

pub fn ensure_recording_audio_programs_at_startup() {
    http::ensure_recording_audio_programs_at_startup();
}

pub fn check_bongo_cat_at_startup() {
    http::check_bongo_cat_at_startup();
}

pub fn is_gpu_driver_page(url: &str) -> bool {
    gpu_drivers::is_driver_page(url)
}

pub fn pick_path(folder: bool, filter: &str, initial: &str) -> String {
    file_pickers::pick_path(folder, filter, initial)
}

pub fn themes_dock_style_tag(norm: &Value) -> String {
    themes::dock_style_tag(norm)
}

pub fn themes_window_colors(norm: &Value) -> (i32, i32, i32, bool) {
    themes::window_colors(norm)
}

pub fn themes_bg_colorref(norm: &Value) -> i32 {
    themes::bg_colorref(norm)
}

pub fn themes_apply_pending() {
    themes::apply_pending_theme();
}

pub fn themes_prepare_for_launch(raw: &Value) {
    let _ = themes::prepare_for_launch(raw);
}

pub fn themes_ensure_obs_in_sync(norm: &Value) {
    themes::ensure_obs_in_sync(norm);
}

pub fn handle_settings_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    routes::handle_settings_routes(r)
}

pub fn handle_setup_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    routes::handle_setup_routes(r)
}

pub fn handle_overlay_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    routes::handle_overlay_routes(r)
}

pub fn handle_appearance_routes(r: &mut RouteRequest<'_>) -> Option<bool> {
    routes::handle_appearance_routes(r)
}
