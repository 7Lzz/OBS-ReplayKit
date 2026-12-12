// the limits the clip editor offers and its plans are checked against; sourced from replaykit_shared::schema_data so helper, setup, and xtask share one definition
use replaykit_shared::schema_data;
use serde_json::Value;

pub const VIDEO_SPEED_MIN: f64 = schema_data::EDITOR_VIDEO_SPEED_MIN;
pub const VIDEO_SPEED_MAX: f64 = schema_data::EDITOR_VIDEO_SPEED_MAX;
pub const AUDIO_SPEED_MIN: f64 = schema_data::EDITOR_AUDIO_SPEED_MIN;
pub const AUDIO_SPEED_MAX: f64 = schema_data::EDITOR_AUDIO_SPEED_MAX;
pub const AUDIO_ROWS_MAX: usize = schema_data::EDITOR_AUDIO_ROWS_MAX;
pub const COMBINED_TRACKS_MAX: usize = schema_data::EDITOR_COMBINED_TRACKS_MAX;
pub const LAYERS_MAX: usize = schema_data::EDITOR_LAYERS_MAX;
pub const SUBTITLE_TEXT_MAX: usize = schema_data::EDITOR_SUBTITLE_TEXT_MAX;
pub const PRESET_NAME_MAX: usize = schema_data::EDITOR_PRESET_NAME_MAX;
pub const CLIP_SECONDS_MIN: f64 = schema_data::EDITOR_CLIP_SECONDS_MIN;
pub const VOICEOVER_SECONDS_MAX: i32 = schema_data::EDITOR_VOICEOVER_SECONDS_MAX;
pub const PICTURE_SCALE_MIN: f64 = schema_data::EDITOR_PICTURE_SCALE_MIN;
pub const PICTURE_SCALE_MAX: f64 = schema_data::EDITOR_PICTURE_SCALE_MAX;
pub const LAYER_WIDTH_MIN: f64 = schema_data::EDITOR_LAYER_WIDTH_MIN;
pub const LAYER_WIDTH_MAX: f64 = schema_data::EDITOR_LAYER_WIDTH_MAX;
pub const LAYER_POS_MIN: f64 = schema_data::EDITOR_LAYER_POS_MIN;
pub const LAYER_POS_MAX: f64 = schema_data::EDITOR_LAYER_POS_MAX;
pub const LAYER_SRC_MAX: f64 = schema_data::EDITOR_LAYER_SRC_MAX;
pub const LAYER_ASPECT_MIN: f64 = schema_data::EDITOR_LAYER_ASPECT_MIN;
pub const LAYER_ASPECT_MAX: f64 = schema_data::EDITOR_LAYER_ASPECT_MAX;
pub const LAYER_ROTATE_MIN: f64 = schema_data::EDITOR_LAYER_ROTATE_MIN;
pub const LAYER_ROTATE_MAX: f64 = schema_data::EDITOR_LAYER_ROTATE_MAX;
pub const AUDIO_IMPORT_BASE: i32 = schema_data::EDITOR_AUDIO_IMPORT_BASE;
pub const AUDIO_IMPORT_MAX_BYTES: i64 = schema_data::EDITOR_AUDIO_IMPORT_MAX_BYTES;
pub const MEDIA_IMPORT_MAX_BYTES: i64 = schema_data::EDITOR_MEDIA_IMPORT_MAX_BYTES;
pub const AUDIO_IMPORTS_MAX: usize = schema_data::EDITOR_AUDIO_IMPORTS_MAX;
pub const AUDIO_SEGMENTS_MAX: usize = schema_data::EDITOR_AUDIO_SEGMENTS_MAX;
pub const AUDIO_VOLUME_MAX: f64 = schema_data::EDITOR_AUDIO_VOLUME_MAX;
pub const AUDIO_FADE_MAX: f64 = schema_data::EDITOR_AUDIO_FADE_MAX;
pub const VIDEO_PIECES_MAX: usize = schema_data::EDITOR_VIDEO_PIECES_MAX;
pub const VIDEO_OTHER_CLIPS_MAX: usize = schema_data::EDITOR_VIDEO_OTHER_CLIPS_MAX;
pub const SUBTITLE_ROWS_MAX: usize = schema_data::EDITOR_SUBTITLE_ROWS_MAX;
pub const SUBTITLE_CUES_MAX: usize = schema_data::EDITOR_SUBTITLE_CUES_MAX;
pub const SUBTITLE_LINES_MAX: usize = schema_data::EDITOR_SUBTITLE_LINES_MAX;
pub const SUBTITLE_WORDS_MAX: usize = schema_data::EDITOR_SUBTITLE_WORDS_MAX;
pub const PRESETS_MAX: usize = schema_data::EDITOR_PRESETS_MAX;
pub const RENDER_HEIGHTS: &[i32] = schema_data::EDITOR_RENDER_HEIGHTS;
pub const RENDER_RATES: &[i32] = schema_data::EDITOR_RENDER_RATES;
pub const RENDER_BITRATE_KBPS_MAX: i32 = schema_data::EDITOR_RENDER_BITRATE_KBPS_MAX;
pub const FRAME_RATIOS: &[(&str, i32, i32)] = schema_data::EDITOR_FRAME_RATIOS;
pub const SPEECH_LANGUAGES: &[&str] = schema_data::EDITOR_SPEECH_LANGUAGES;

pub fn video_speed_valid(speed: f64) -> bool {
    (VIDEO_SPEED_MIN..=VIDEO_SPEED_MAX).contains(&speed)
}

pub fn audio_speed_valid(speed: f64) -> bool {
    (AUDIO_SPEED_MIN..=AUDIO_SPEED_MAX).contains(&speed)
}

pub fn to_json() -> Value {
    schema_data::editor_limits_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_bounds_and_json_shape() {
        assert!(video_speed_valid(0.1));
        assert!(video_speed_valid(5.0));
        assert!(!video_speed_valid(0.05));
        assert!(!video_speed_valid(5.1));
        assert!(audio_speed_valid(0.0625));
        assert!(audio_speed_valid(16.0));
        assert!(!audio_speed_valid(0.01));
        assert!(!audio_speed_valid(16.5));

        let j = to_json();
        assert_eq!(j["audioRows"], 8);
        assert_eq!(j["layers"], 50);
        assert_eq!(j["importBase"], 100);
        assert_eq!(j["importBytes"], 512 * 1024 * 1024_i64);
        assert_eq!(j["aspects"].as_array().unwrap().len(), 6);
        assert_eq!(j["renderFps"].as_array().unwrap().len(), 6);
        assert_eq!(j["speechLanguages"][0], "auto");
        assert_eq!(j["subtitleRowsMax"], SUBTITLE_ROWS_MAX);
        assert_eq!(j["videoPiecesMax"], VIDEO_PIECES_MAX);
        assert_eq!(j["audioImportsMax"], AUDIO_IMPORTS_MAX);
        assert_eq!(j["presetsMax"], PRESETS_MAX);
    }
}
