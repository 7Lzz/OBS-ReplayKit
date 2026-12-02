// recording presets (performance 720p30, balanced 1080p60, quality 1080p60 at a higher target) -- resolution + fps + cqp target tier. the actual encoder json is built per-machine in replaykit_shared::gpu_encoder from the detected gpu + codec preference, so the same preset works on nvidia/amd/intel/software.
use crate::error::SetupError;
use crate::setup_locale;

pub struct RecordingPreset {
    pub name: &'static str,
    // section -> key -> value overrides for basic.ini.
    pub basic_ini: &'static [(&'static str, &'static [(&'static str, &'static str)])],
    // on the nvenc scale (0-51, lower = higher quality); gpu_encoder translates to whatever scale the chosen encoder uses.
    pub cqp_target: i32,
}

pub const PRESETS: &[RecordingPreset] = &[
    RecordingPreset {
        name: "performance",
        basic_ini: &[
            ("Output", &[("Mode", "Advanced")]),
            ("AdvOut", &[("RecType", "Standard"), ("RecTracks", "1")]),
            (
                "Video",
                &[
                    ("BaseCX", "1920"),
                    ("BaseCY", "1080"),
                    ("OutputCX", "1280"),
                    ("OutputCY", "720"),
                    ("FPSCommon", "30"),
                    ("ScaleType", "lanczos"),
                ],
            ),
        ],
        cqp_target: 26,
    },
    RecordingPreset {
        name: "balanced",
        basic_ini: &[
            ("Output", &[("Mode", "Advanced")]),
            ("AdvOut", &[("RecType", "Standard"), ("RecTracks", "1")]),
            (
                "Video",
                &[
                    ("BaseCX", "1920"),
                    ("BaseCY", "1080"),
                    ("OutputCX", "1920"),
                    ("OutputCY", "1080"),
                    ("FPSCommon", "60"),
                    ("ScaleType", "lanczos"),
                ],
            ),
        ],
        cqp_target: 22,
    },
    RecordingPreset {
        name: "quality",
        basic_ini: &[
            ("Output", &[("Mode", "Advanced")]),
            ("AdvOut", &[("RecType", "Standard"), ("RecTracks", "1")]),
            (
                "Video",
                &[
                    // seed only -- the helper recomputes base/output from the real monitor + recordingScaleMode (native below 1080p, downscale above) on first apply.
                    ("BaseCX", "2560"),
                    ("BaseCY", "1440"),
                    ("OutputCX", "1920"),
                    ("OutputCY", "1080"),
                    ("FPSCommon", "60"),
                    ("ScaleType", "lanczos"),
                ],
            ),
        ],
        cqp_target: 20,
    },
];

pub fn get_preset(name: &str) -> Result<&'static RecordingPreset, SetupError> {
    PRESETS
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| setup_locale::error("setup.unknownRecordingPreset", &[("name", name)]))
}
