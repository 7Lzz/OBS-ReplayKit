// the limits the clip editor offers and its plans are checked against; the HTTP layer writes them into any page that names RK_EDITOR_LIMITS, so the editor keeps no copy of its own
use crate::editor::audio_imports;
use crate::editor::audio_plan;
use crate::editor::frame;
use crate::editor::speech;
use crate::editor::trim;
use serde_json::{Value, json};

// the whole video, a piece of it and a clip laid over it
pub const VIDEO_SPEED_MIN: f64 = 0.1;
pub const VIDEO_SPEED_MAX: f64 = 5.0;
// a piece of audio, wider than the video range since a linked sound multiplies the speed of its video into its own
pub const AUDIO_SPEED_MIN: f64 = 0.0625;
pub const AUDIO_SPEED_MAX: f64 = 16.0;
pub const AUDIO_ROWS_MAX: usize = 8;
// the tracks one combined audio piece plays at once
pub const COMBINED_TRACKS_MAX: usize = 8;
pub const LAYERS_MAX: usize = 50;
pub const SUBTITLE_TEXT_MAX: usize = 300;
pub const PRESET_NAME_MAX: usize = 40;
pub const CLIP_SECONDS_MIN: f64 = 0.5;
pub const VOICEOVER_SECONDS_MAX: i32 = 15 * 60;
pub const PICTURE_SCALE_MIN: f64 = 0.1;
pub const PICTURE_SCALE_MAX: f64 = 3.0;
pub const LAYER_WIDTH_MIN: f64 = 0.02;
pub const LAYER_WIDTH_MAX: f64 = 4.0;
pub const LAYER_POS_MIN: f64 = -0.5;
pub const LAYER_POS_MAX: f64 = 1.5;

pub fn video_speed_valid(speed: f64) -> bool {
    (VIDEO_SPEED_MIN..=VIDEO_SPEED_MAX).contains(&speed)
}

pub fn audio_speed_valid(speed: f64) -> bool {
    (AUDIO_SPEED_MIN..=AUDIO_SPEED_MAX).contains(&speed)
}

pub fn to_json() -> Value {
    json!({
        "videoSpeed": { "min": VIDEO_SPEED_MIN, "max": VIDEO_SPEED_MAX },
        "audioSpeed": { "min": AUDIO_SPEED_MIN, "max": AUDIO_SPEED_MAX },
        "audioRows": AUDIO_ROWS_MAX,
        "combinedTracks": COMBINED_TRACKS_MAX,
        "layers": LAYERS_MAX,
        "subtitleText": SUBTITLE_TEXT_MAX,
        "presetNameMax": PRESET_NAME_MAX,
        "clipSecondsMin": CLIP_SECONDS_MIN,
        "voiceoverSecondsMax": VOICEOVER_SECONDS_MAX,
        "pictureScale": { "min": PICTURE_SCALE_MIN, "max": PICTURE_SCALE_MAX },
        "layerWidth": { "min": LAYER_WIDTH_MIN, "max": LAYER_WIDTH_MAX },
        "layerPos": { "min": LAYER_POS_MIN, "max": LAYER_POS_MAX },
        "aspects": frame::to_json(),
        "renderFps": trim::RENDER_RATES,
        "speechLanguages": speech::LANGUAGE_ORDER,
        "importBase": audio_plan::IMPORT_BASE,
        "importBytes": audio_imports::MAX_UPLOAD_BYTES,
    })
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
    }
}
