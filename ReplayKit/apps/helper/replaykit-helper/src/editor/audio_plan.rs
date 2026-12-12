// the audio edits of the clip editor: the audio streams of the saved clip, each one put together from pieces cut from the audio streams of the source, and the ffmpeg filter graph that makes them. every time in a plan is on the timeline of the saved clip before the window is cut out, which is the source timeline divided by the speed of the video
use crate::editor::audio_imports;
use crate::editor::limits;
use crate::editor::trim;
use crate::locales;
use crate::storage::file_util;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::OnceLock;

// the audio streams of the source are numbered below this, and the files the editor brought in from here up
pub const IMPORT_BASE: i32 = limits::AUDIO_IMPORT_BASE;
const MAX_IMPORTS: usize = limits::AUDIO_IMPORTS_MAX;
const MAX_SEGMENTS: usize = limits::AUDIO_SEGMENTS_MAX;
// source cuts in editor plans are rounded to milliseconds
const MIN_PART_LENGTH: f64 = 0.0005;
// adelay hands on frames without a timestamp when the first frame it gets is short, which a cut in the middle of a frame or a change of tempo makes it; counting the samples gives every frame its time again
const AFTER_DELAY: &str = ",asetpts=N/SR/TB";

fn unsafe_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9 _.()&\-]").unwrap())
}

#[derive(Clone, Debug)]
pub struct AudioPart {
    pub src: i32,
    pub src_start: f64,
    pub src_end: f64,
    pub off: f64,
    pub gain: f64,
}

impl AudioPart {
    pub fn length(&self) -> f64 {
        self.src_end - self.src_start
    }
}

#[derive(Clone, Debug)]
pub struct AudioSegment {
    pub parts: Vec<AudioPart>,
    pub at: f64,
    pub volume: f64,
    pub fade_in: f64,
    pub fade_out: f64,
    pub speed: f64,
    pub pitch: bool,
}

impl AudioSegment {
    pub fn local_length(&self) -> f64 {
        self.parts
            .iter()
            .map(|p| p.off + p.length())
            .fold(0.0_f64, f64::max)
    }

    pub fn length(&self) -> f64 {
        self.local_length() / self.speed
    }

    pub fn is_plain(&self) -> bool {
        self.parts.len() == 1
            && self.parts[0].off < 0.0005
            && (self.parts[0].gain - 1.0).abs() < 1e-6
    }
}

#[derive(Clone, Debug)]
pub struct AudioLane {
    pub label: String,
    pub segments: Vec<AudioSegment>,
}

#[derive(Clone, Debug)]
pub struct AudioImportRef {
    pub src: i32,
    pub id: String,
}

#[derive(Clone, Debug, Default)]
pub struct AudioRendering {
    pub graph: String,
    pub maps: Vec<String>,
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AudioPlan {
    pub lanes: Vec<AudioLane>,
    pub imports: Vec<AudioImportRef>,
}

fn num(x: f64) -> String {
    file_util::fmt_num(x, 6)
}

pub fn tempo_chain(speed: f64) -> String {
    if !speed.is_finite() || speed <= 0.0 {
        return ",atempo=1".to_string();
    }
    let mut s = String::new();
    let mut x = speed.clamp(limits::AUDIO_SPEED_MIN, limits::AUDIO_SPEED_MAX);
    while x < 0.5 - 1e-9 {
        s.push_str(",atempo=0.5");
        x /= 0.5;
    }
    while x > 2.0 + 1e-9 {
        s.push_str(",atempo=2.0");
        x /= 2.0;
    }
    s.push_str(",atempo=");
    s.push_str(&num(x));
    s
}

impl AudioPlan {
    pub fn parse(json_val: &Value, audio_count: i32) -> Result<Self, String> {
        let bad = || locales::message("editor.badAudioEdit", &[]);
        let mut plan = Self::default();
        let lanes_arr = json_val
            .get("lanes")
            .and_then(Value::as_array)
            .ok_or_else(bad)?;
        if lanes_arr.len() > limits::AUDIO_ROWS_MAX {
            return Err(bad());
        }
        if let Some(imp_tok) = json_val.get("imports")
            && !imp_tok.is_null()
        {
            let imps = imp_tok.as_array().ok_or_else(bad)?;
            if imps.len() > MAX_IMPORTS {
                return Err(bad());
            }
            for t in imps {
                let io = t.as_object().ok_or_else(bad)?;
                let import_src = io.get("src").and_then(Value::as_i64).unwrap_or(-1) as i32;
                let import_id = io.get("id").and_then(Value::as_str).unwrap_or("");
                if !(IMPORT_BASE..IMPORT_BASE + 100_000).contains(&import_src)
                    || !audio_imports::is_id(import_id)
                    || plan.imports.iter().any(|i| i.src == import_src)
                {
                    return Err(bad());
                }
                plan.imports.push(AudioImportRef {
                    src: import_src,
                    id: import_id.to_string(),
                });
            }
        }
        let mut total = 0usize;
        for (lane_idx, lane_tok) in lanes_arr.iter().enumerate() {
            let lane_obj = lane_tok.as_object().ok_or_else(bad)?;
            let segs = lane_obj
                .get("segments")
                .and_then(Value::as_array)
                .ok_or_else(bad)?;
            let raw_label = lane_obj.get("label").and_then(Value::as_str).unwrap_or("");
            let mut label = unsafe_label_re().replace_all(raw_label, "").trim().to_string();
            if label.len() > 60 {
                label = label.chars().take(60).collect::<String>().trim().to_string();
            }
            if label.is_empty() {
                label = trim::numbered_audio_track_label(lane_idx);
            }
            let lane_muted = lane_obj.get("muted").and_then(Value::as_bool) == Some(true);
            let mut lane = AudioLane {
                label,
                segments: Vec::new(),
            };
            for seg_tok in segs {
                total += 1;
                if total > MAX_SEGMENTS {
                    return Err(bad());
                }
                let o = seg_tok.as_object().ok_or_else(bad)?;
                let mut seg = AudioSegment {
                    parts: Vec::new(),
                    at: o.get("at").and_then(Value::as_f64).unwrap_or(f64::NAN),
                    volume: o.get("volume").and_then(Value::as_f64).unwrap_or(1.0),
                    fade_in: o.get("fadeIn").and_then(Value::as_f64).unwrap_or(0.0),
                    fade_out: o.get("fadeOut").and_then(Value::as_f64).unwrap_or(0.0),
                    speed: o.get("speed").and_then(Value::as_f64).unwrap_or(1.0),
                    pitch: o.get("pitch").and_then(Value::as_bool).unwrap_or(true),
                };
                let parts_vec: Vec<Value> = match o.get("parts").and_then(Value::as_array) {
                    Some(arr) => arr.clone(),
                    None => vec![json!({
                        "src": o.get("src"),
                        "srcStart": o.get("srcStart"),
                        "srcEnd": o.get("srcEnd"),
                    })],
                };
                let mut valid = !parts_vec.is_empty() && parts_vec.len() <= limits::COMBINED_TRACKS_MAX;
                for pt in &parts_vec {
                    let Some(po) = pt.as_object() else {
                        valid = false;
                        break;
                    };
                    let part = AudioPart {
                        src: po.get("src").and_then(Value::as_i64).unwrap_or(-1) as i32,
                        src_start: po.get("srcStart").and_then(Value::as_f64).unwrap_or(f64::NAN),
                        src_end: po.get("srcEnd").and_then(Value::as_f64).unwrap_or(f64::NAN),
                        off: po.get("off").and_then(Value::as_f64).unwrap_or(0.0),
                        gain: po.get("gain").and_then(Value::as_f64).unwrap_or(1.0),
                    };
                    valid = valid
                        && part.src >= 0
                        && (part.src < audio_count || plan.imports.iter().any(|i| i.src == part.src))
                        && part.src_start.is_finite()
                        && part.src_end.is_finite()
                        && part.off.is_finite()
                        && part.gain.is_finite()
                        && part.src_start >= 0.0
                        && part.length() >= MIN_PART_LENGTH
                        && part.src_end <= 86400.0
                        && (0.0..=86400.0).contains(&part.off)
                        && (0.0..=limits::AUDIO_VOLUME_MAX).contains(&part.gain);
                    seg.parts.push(part);
                }
                valid = valid
                    && seg.at.is_finite()
                    && seg.volume.is_finite()
                    && seg.fade_in.is_finite()
                    && seg.fade_out.is_finite()
                    && seg.speed.is_finite()
                    && (-86400.0..=86400.0).contains(&seg.at)
                    && (0.0..=limits::AUDIO_VOLUME_MAX).contains(&seg.volume)
                    && (0.0..=limits::AUDIO_FADE_MAX).contains(&seg.fade_in)
                    && (0.0..=limits::AUDIO_FADE_MAX).contains(&seg.fade_out)
                    && limits::audio_speed_valid(seg.speed);
                if !valid {
                    return Err(bad());
                }
                if lane_muted || o.get("muted").and_then(Value::as_bool) == Some(true) || seg.volume == 0.0 {
                    continue;
                }
                lane.segments.push(seg);
            }
            plan.lanes.push(lane);
        }
        Ok(plan)
    }

    pub fn build(
        &self,
        start: f64,
        end: f64,
        input_index: usize,
        sample_rates: &[i32],
        import_inputs: &HashMap<i32, usize>,
    ) -> Option<AudioRendering> {
        let out_length = end - start;
        let mut chains = Vec::new();
        let mut lane_outputs: Vec<(String, String)> = Vec::new();
        let mut piece_count = 0usize;

        let rate_of = |src: i32| -> i32 {
            if src >= IMPORT_BASE {
                audio_imports::SAMPLE_RATE
            } else if let Some(&sr) = sample_rates.get(src as usize)
                && sr > 0
            {
                sr
            } else {
                48000
            }
        };
        let cut_from = |part: &AudioPart| -> String {
            if part.src >= IMPORT_BASE {
                let imp_in = import_inputs.get(&part.src).copied().unwrap_or(0);
                format!("[{imp_in}:a:0]")
            } else {
                format!("[{input_index}:a:{}]", part.src)
            }
        };

        for lane in &self.lanes {
            let mut pieces = Vec::new();
            for seg in &lane.segments {
                let mut a = seg.at - start;
                let b = a + seg.length();
                if b <= 0.005 || a >= out_length - 0.005 {
                    continue;
                }
                let label = format!("s{piece_count}");
                piece_count += 1;
                let mut f = String::new();
                if seg.is_plain() {
                    let part = &seg.parts[0];
                    f.push_str(&format!(
                        "{}atrim=start={}:end={},asetpts=PTS-STARTPTS",
                        cut_from(part),
                        num(part.src_start),
                        num(part.src_end)
                    ));
                } else {
                    let mut part_labels = Vec::with_capacity(seg.parts.len());
                    for (i, part) in seg.parts.iter().enumerate() {
                        let mut pf = format!(
                            "{}atrim=start={}:end={},asetpts=PTS-STARTPTS",
                            cut_from(part),
                            num(part.src_start),
                            num(part.src_end)
                        );
                        if (part.gain - 1.0).abs() > 1e-6 {
                            pf.push_str(&format!(",volume={}", num(part.gain)));
                        }
                        if part.off > 0.0005 {
                            let ms = (part.off * 1000.0).round_ties_even() as i64;
                            pf.push_str(&format!(",adelay={ms}:all=1{AFTER_DELAY}"));
                        }
                        let part_label = format!("{label}p{i}");
                        pf.push_str(&format!("[{part_label}]"));
                        chains.push(pf);
                        part_labels.push(part_label);
                    }
                    let joined: String = part_labels.iter().map(|p| format!("[{p}]")).collect();
                    f.push_str(&format!(
                        "{joined}amix=inputs={}:normalize=0:duration=longest",
                        part_labels.len()
                    ));
                }
                if (seg.speed - 1.0).abs() > 1e-6 {
                    if seg.pitch {
                        f.push_str(&tempo_chain(seg.speed));
                    } else {
                        let rate = rate_of(seg.parts[0].src);
                        let new_rate = (rate as f64 * seg.speed).round_ties_even() as i32;
                        f.push_str(&format!(",asetrate={new_rate},aresample={rate}"));
                    }
                }
                if (seg.volume - 1.0).abs() > 1e-6 {
                    f.push_str(&format!(",volume={}", num(seg.volume)));
                }
                let length = seg.length();
                if seg.fade_in > 0.001 {
                    f.push_str(&format!(",afade=t=in:st=0:d={}", num(seg.fade_in.min(length))));
                }
                if seg.fade_out > 0.001 {
                    let d = seg.fade_out.min(length);
                    f.push_str(&format!(",afade=t=out:st={}:d={}", num(length - d), num(d)));
                }
                // the part of the piece that lies before the window is cut off after the fades, which belong to the piece
                if a < -0.0005 {
                    f.push_str(&format!(",atrim=start={},asetpts=PTS-STARTPTS", num(-a)));
                    a = 0.0;
                }
                if a > 0.0005 {
                    let ms = (a * 1000.0).round_ties_even() as i64;
                    f.push_str(&format!(",adelay={ms}:all=1{AFTER_DELAY}"));
                }
                f.push_str(&format!("[{label}]"));
                chains.push(f);
                pieces.push(label);
            }
            if pieces.is_empty() {
                continue;
            }
            let lane_label = format!("l{}", lane_outputs.len());
            let head = if pieces.len() == 1 {
                format!("[{}]", pieces[0])
            } else {
                let joined: String = pieces.iter().map(|p| format!("[{p}]")).collect();
                format!("{joined}amix=inputs={}:normalize=0:duration=longest,", pieces.len())
            };
            chains.push(format!(
                "{head}atrim=end={},asetpts=PTS-STARTPTS,apad=whole_dur={}[{lane_label}]",
                num(out_length),
                num(out_length)
            ));
            lane_outputs.push((lane_label, lane.label.clone()));
        }

        if lane_outputs.is_empty() {
            return None;
        }

        let mut result = AudioRendering::default();
        if lane_outputs.len() == 1 {
            result.maps.push(format!("[{}]", lane_outputs[0].0));
            result.names.push(trim::AUDIO_TRACK_LABELS[0].to_string());
        } else {
            for (j, (lbl, _)) in lane_outputs.iter().enumerate() {
                chains.push(format!("[{lbl}]asplit=2[m{j}][t{j}]"));
            }
            let m_joined: String = (0..lane_outputs.len()).map(|j| format!("[m{j}]")).collect();
            chains.push(format!(
                "{m_joined}amix=inputs={}:normalize=0:duration=longest[mix]",
                lane_outputs.len()
            ));
            result.maps.push("[mix]".to_string());
            result.names.push(trim::AUDIO_TRACK_LABELS[0].to_string());
            for (j, (_, name)) in lane_outputs.iter().enumerate() {
                result.maps.push(format!("[t{j}]"));
                result.names.push(name.clone());
            }
        }
        result.graph = chains.join(";");
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tempo_chain_splits_extremes() {
        assert_eq!(tempo_chain(0.25), ",atempo=0.5,atempo=0.5");
        assert_eq!(tempo_chain(4.0), ",atempo=2.0,atempo=2");
        assert_eq!(tempo_chain(1.5), ",atempo=1.5");
        assert_eq!(tempo_chain(0.0), ",atempo=1");
        assert_eq!(tempo_chain(-1.0), ",atempo=1");
        assert_eq!(tempo_chain(f64::NAN), ",atempo=1");
    }

    #[test]
    fn builds_single_and_multi_lane_graphs() {
        let j = json!({
            "lanes": [
                {
                    "label": "PC audio",
                    "segments": [
                        { "src": 1, "srcStart": 0.0, "srcEnd": 5.0, "at": 0.5, "volume": 0.8, "fadeIn": 0.5, "fadeOut": 1.0 }
                    ]
                },
                {
                    "label": "Mic",
                    "segments": [
                        { "src": 2, "srcStart": 1.0, "srcEnd": 3.0, "at": 0.0, "speed": 2.0, "pitch": false }
                    ]
                }
            ]
        });
        let plan = AudioPlan::parse(&j, 4).unwrap();
        let rendering = plan.build(0.0, 5.0, 1, &[48000, 48000, 44100, 48000], &HashMap::new()).unwrap();
        assert_eq!(rendering.maps, vec!["[mix]", "[t0]", "[t1]"]);
        assert_eq!(rendering.names, vec!["All audio", "PC audio", "Mic"]);
        assert!(rendering.graph.contains("[1:a:1]atrim=start=0:end=5,asetpts=PTS-STARTPTS,volume=0.8,afade=t=in:st=0:d=0.5,afade=t=out:st=4:d=1,adelay=500:all=1,asetpts=N/SR/TB[s0]"));
        assert!(rendering.graph.contains("asetrate=88200,aresample=44100"));
        assert!(rendering.graph.contains("[m0][m1]amix=inputs=2:normalize=0:duration=longest[mix]"));
    }
}
