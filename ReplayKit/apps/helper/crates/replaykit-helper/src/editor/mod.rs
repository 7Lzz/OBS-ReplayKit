// editor domain: clip editing plans, subtitle burning, speech transcription, voiceover recording, trim renders and routes
pub mod audio_imports;
pub mod audio_plan;
pub mod drafts;
pub mod file_pickers;
pub mod frame;
pub mod job_coordinator;
pub mod layer_plan;
pub mod limits;
pub mod media_imports;
pub mod presets;
pub mod preview_jobs;
pub mod routes;
pub mod speech;
pub mod speech_timings;
pub mod speech_transcript;
pub mod subtitle_burn;
pub mod trim;
pub mod trim_keyframes;
pub mod trim_seek;
pub mod video_imports;
pub mod video_look;
pub mod video_plan;
pub mod voiceover;

pub fn editor_limits_json() -> serde_json::Value {
    limits::to_json()
}

pub fn voiceover_remove_abandoned_takes() {
    voiceover::remove_abandoned_takes();
}

pub fn handle_editor_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    routes::handle(r)
}
