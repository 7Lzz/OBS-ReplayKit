// storage and compression domain: ffmpeg/ffprobe discovery, capability probing, in-place and target-size compression, storage card routes
pub mod compress_overwrite;
pub mod compression;
pub mod compression_history;
pub mod compression_output;
pub mod compression_profile;
pub mod file_util;
pub mod routes;
pub mod storage_ops;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub fn get_tool_paths() -> Value {
    compression::get_tool_paths()
}

pub fn get_helper_capabilities() -> Value {
    compression::get_helper_capabilities(false)
}

pub fn ffmpeg_exe() -> Option<PathBuf> {
    compression::ffmpeg_exe()
}

pub fn ffprobe_exe() -> Option<PathBuf> {
    compression::ffprobe_exe()
}

pub fn compress_video_for_target(
    input: &Path,
    output: &Path,
    target_bytes: i64,
    profile_hint: &str,
    cancel: &AtomicBool,
    on_progress: impl Fn(i32, &str),
) -> Result<Value, String> {
    compression::compress_video_for_target(input, output, target_bytes, profile_hint, cancel, on_progress)
}

pub fn handle_storage_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    routes::handle(r)
}
