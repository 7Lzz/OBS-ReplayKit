// clips domain: library, store, disk buffer, mp4/hevc, audio tracks, filmstrip, deleted history, screenshots, gifs and routes
pub mod clip_audio_tracks;
pub mod clip_buffer;
pub mod clip_cache;
pub mod clip_files;
pub mod clip_filmstrip;
pub mod clip_folder_worker;
pub mod clip_index_worker;
pub mod clip_renames;
pub mod clip_routes;
pub mod clip_store;
pub mod deleted_history;
pub mod gif_exports;
pub mod hevc_tag;
pub mod library;
pub mod media;
pub mod mp4_tracks;
pub mod recording_routes;
pub mod saved_clip_audio;
pub mod saved_clip_worker;
pub mod screenshots;
pub mod util;

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct SafeClipPath {
    pub name: String,
    pub full: PathBuf,
    pub rel: String,
}

pub fn get_editor_source(raw_name: &str) -> Option<SafeClipPath> {
    library::get_editor_source(raw_name)
}

pub fn resolve_safe_clip_path(raw_name: &str) -> Option<SafeClipPath> {
    library::resolve_safe_clip_path(raw_name)
}

pub fn get_clips_db_path() -> PathBuf {
    crate::config::get_db_path()
}

pub fn read_clips_db() -> Map<String, Value> {
    library::read_clips_db()
}

pub fn write_clips_db(db: &Map<String, Value>) {
    library::write_clips_db(db);
}

pub fn invalidate_clips_cache() {
    library::invalidate_cache();
}

pub fn clip_buffer_try_invoke(request_type: &str) -> Option<crate::obs_request::ObsResult> {
    clip_buffer::try_invoke(request_type)
}

pub fn clip_buffer_forget_disk_state() {
    clip_buffer::forget_disk_state();
}

pub fn clip_buffer_save_status() -> Value {
    clip_buffer::save_status()
}

pub fn clip_folder_worker_start() {
    clip_folder_worker::start();
}

pub fn clip_folder_worker_status() -> Value {
    clip_folder_worker::status()
}

pub fn stop_clip_folder_watcher() {
    clip_folder_worker::stop_watcher();
}

pub fn deleted_history_start() {
    deleted_history::start();
}

pub fn saved_clip_worker_start() {
    saved_clip_worker::start();
}

pub fn clip_audio_track_path(key: &str, index: &str) -> Option<PathBuf> {
    clip_audio_tracks::path_for(key, index)
}

pub fn clip_audio_inspect(name: &str) -> Value {
    clip_audio_tracks::inspect(name)
}

pub fn media_get_cached_thumbnail(name: &str, full: &Path) -> Option<PathBuf> {
    media::get_cached_thumbnail(name, full)
}

pub fn media_get_placeholder_thumbnail() -> Vec<u8> {
    media::get_placeholder_thumbnail()
}

pub fn media_get_obs_icon_ico() -> Option<PathBuf> {
    media::get_obs_icon_ico()
}

pub fn media_get_obs_icon_svg() -> Vec<u8> {
    media::get_obs_icon_svg()
}

pub fn handle_clip_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    clip_routes::handle(r)
}

pub fn handle_recording_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    recording_routes::handle(r)
}
