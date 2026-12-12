// the video edits of the clip editor: the pieces of the source video, or of other clips of the folder, that make up the saved clip, each put on the timeline of the saved clip, and the part of that timeline the saved clip is. what lies between the pieces, or past either end of them, is black. the places on the timeline are seconds of the saved clip, the source timeline divided by the speed of the video; the cuts of the pieces are seconds of their own clip
use crate::editor::limits;
use crate::editor::trim;
use crate::editor::video_imports;
use crate::editor::video_look::VideoLook;
use crate::locales;
use crate::storage::file_util;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

const MAX_PIECES: usize = limits::VIDEO_PIECES_MAX;
const MAX_OTHER_CLIPS: usize = limits::VIDEO_OTHER_CLIPS_MAX;

#[derive(Clone, Debug)]
pub struct Piece {
    pub at: f64,
    pub src_start: f64,
    pub src_end: f64,
    pub path: Option<PathBuf>,
    pub speed: Option<f64>,
    pub look: Option<VideoLook>,
}

impl Piece {
    pub fn rate(&self, speed: f64) -> f64 {
        self.speed.unwrap_or(speed)
    }

    pub fn length(&self, speed: f64) -> f64 {
        (self.src_end - self.src_start) / self.rate(speed)
    }
}

#[derive(Clone, Debug)]
pub struct SourceInfo {
    pub width: i32,
    pub height: i32,
    pub fps: String,
    pub duration: f64,
    pub pixel_format: String,
    pub sample_aspect: String,
    pub constant_frame_rate: bool,
    pub bitrate: i64,
}

impl SourceInfo {
    pub fn frame_rate(&self) -> f64 {
        let mut parts = self.fps.split('/');
        let num: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(30.0);
        let den: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
        if den > 0.0 { num / den } else { num }
    }
}

#[derive(Clone, Debug)]
pub struct Part {
    pub piece_idx: usize,
    pub a: f64,
    pub b: f64,
    pub src_a: f64,
    pub src_b: f64,
}

#[derive(Clone, Debug)]
pub struct VideoPlan {
    pub pieces: Vec<Piece>,
    pub other_clips: Vec<PathBuf>,
    pub start: f64,
    pub end: f64,
}

fn num(x: f64) -> String {
    file_util::fmt_num(x, 6)
}

pub fn fit(info: &SourceInfo) -> String {
    format!(
        ",scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:color=black",
        info.width, info.height, info.width, info.height
    )
}

// exact 6-decimal shift in microseconds so ffmpeg sees the identical microsecond after an input seek
pub fn parse_micros(text: &str) -> i64 {
    let trimmed = text.trim();
    let (neg, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let (whole_s, frac_s) = match body.find('.') {
        Some(idx) => (&body[..idx], &body[idx + 1..]),
        None => (body, ""),
    };
    let whole: i64 = whole_s.parse().unwrap_or(0);
    let mut frac_buf = [b'0'; 6];
    for (i, b) in frac_s.bytes().take(6).enumerate() {
        if b.is_ascii_digit() {
            frac_buf[i] = b;
        }
    }
    let frac: i64 = std::str::from_utf8(&frac_buf).unwrap_or("0").parse().unwrap_or(0);
    let total = whole * 1_000_000 + frac;
    if neg { -total } else { total }
}

pub fn format_micros(us: i64) -> String {
    if us == 0 {
        return "0".to_string();
    }
    let neg = us < 0;
    let abs = us.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let mut s = if frac == 0 {
        format!("{whole}")
    } else {
        let f = format!("{frac:06}");
        format!("{whole}.{}", f.trim_end_matches('0'))
    };
    if neg {
        s.insert(0, '-');
    }
    s
}

fn shifted(x: f64, shift_us: i64) -> String {
    if shift_us == 0 {
        return num(x);
    }
    let exact = parse_micros(&num(x)) - shift_us;
    format_micros(exact)
}

impl VideoPlan {
    pub fn try_direct_range(&self) -> Option<(f64, f64)> {
        if self.pieces.len() != 1 {
            return None;
        }
        let piece = &self.pieces[0];
        if piece.path.is_some()
            || piece.look.is_some()
            || (piece.rate(1.0) - 1.0).abs() > 1e-6
            || piece.at > self.start
            || piece.at + piece.length(1.0) < self.end
        {
            return None;
        }
        let s = piece.src_start + self.start - piece.at;
        let e = piece.src_start + self.end - piece.at;
        Some((s, e))
    }

    pub fn parse(json: &Value, speed: f64, source_duration: f64) -> Result<Self, String> {
        let bad = || locales::message("editor.videoEditCouldNotBeRead", &[]);
        let obj = json.as_object().ok_or_else(bad)?;
        let pieces_arr = obj.get("pieces").and_then(Value::as_array).ok_or_else(bad)?;
        let window = obj.get("window").and_then(Value::as_object).ok_or_else(bad)?;
        if pieces_arr.len() > MAX_PIECES {
            return Err(bad());
        }
        let start = window.get("start").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let end = window.get("end").and_then(Value::as_f64).unwrap_or(f64::NAN);
        if !start.is_finite()
            || !end.is_finite()
            || start < -86400.0
            || end > 86400.0
            || end - start < limits::CLIP_SECONDS_MIN
        {
            return Err(bad());
        }
        let mut plan = Self {
            pieces: Vec::with_capacity(pieces_arr.len()),
            other_clips: Vec::new(),
            start,
            end,
        };
        let mut durations: HashMap<String, f64> = HashMap::new();
        for token in pieces_arr {
            let po = token.as_object().ok_or_else(bad)?;
            let at = po.get("at").and_then(Value::as_f64).unwrap_or(f64::NAN);
            let src_start = po.get("srcStart").and_then(Value::as_f64).unwrap_or(f64::NAN);
            let src_end = po.get("srcEnd").and_then(Value::as_f64).unwrap_or(f64::NAN);
            let mut length = source_duration;
            let mut path = None;
            if let Some(ref_tok) = po.get("ref")
                && !ref_tok.is_null()
            {
                let ref_str = ref_tok.as_str().unwrap_or("");
                let clip = if ref_tok.is_string() {
                    video_imports::resolve_editor_source(ref_str)
                } else {
                    None
                };
                let Some(clip) = clip.filter(|c| c.full.is_file()) else {
                    let msg = if ref_tok.is_string() && video_imports::is_ref(ref_str) {
                        locales::message("editor.addedVideoToVideoMoved", &[])
                    } else {
                        locales::message("editor.addedClipToVideoNotInFolder", &[])
                    };
                    return Err(msg);
                };
                let key = clip.full.to_string_lossy().to_ascii_lowercase();
                if let Some(&dur) = durations.get(&key) {
                    length = dur;
                } else {
                    if plan.other_clips.len() >= MAX_OTHER_CLIPS {
                        return Err(locales::message(
                            "editor.theVideoCanTakePiecesOf",
                            &[("count", MAX_OTHER_CLIPS.to_string())],
                        ));
                    }
                    let info = trim::probe_video(&clip.full)
                        .ok_or_else(|| locales::message("editor.addedClipVideoUnreadable", &[]))?;
                    length = info.duration;
                    durations.insert(key, length);
                    plan.other_clips.push(clip.full.clone());
                }
                path = Some(clip.full);
            }
            if !at.is_finite()
                || !src_start.is_finite()
                || !src_end.is_finite()
                || !(-86400.0..=86400.0).contains(&at)
                || src_start < 0.0
                || src_end - src_start < 0.01
                || src_end > length + 0.1
            {
                return Err(bad());
            }
            let mut piece_speed = None;
            if let Some(rate) = po.get("speed")
                && !rate.is_null()
            {
                let Some(v) = rate.as_f64() else {
                    return Err(locales::message("editor.videoSpeedOutOfRange", &[]));
                };
                if !v.is_finite() || !limits::video_speed_valid(v) {
                    return Err(locales::message("editor.videoSpeedOutOfRange", &[]));
                }
                piece_speed = Some(v);
            }
            let mut look = None;
            if let Some(lk) = po.get("look")
                && !lk.is_null()
            {
                look = Some(VideoLook::parse(lk)?);
            }
            plan.pieces.push(Piece {
                at,
                src_start,
                src_end,
                path,
                speed: piece_speed,
                look,
            });
        }
        plan.pieces.sort_by(|a, b| a.at.total_cmp(&b.at));
        for i in 1..plan.pieces.len() {
            let before = &plan.pieces[i - 1];
            if plan.pieces[i].at < before.at + before.length(speed) - 0.005 {
                return Err(bad());
            }
        }
        Ok(plan)
    }

    pub fn parts(&self, speed: f64) -> Vec<Part> {
        let mut out = Vec::new();
        for (idx, piece) in self.pieces.iter().enumerate() {
            let piece_start = piece.at;
            let piece_end = piece.at + piece.length(speed);
            if piece_end <= self.start + 0.001 || piece_start >= self.end - 0.001 {
                continue;
            }
            let a = piece_start.max(self.start);
            let b = piece_end.min(self.end);
            if b - a < 0.001 {
                continue;
            }
            let rate = piece.rate(speed);
            out.push(Part {
                piece_idx: idx,
                a,
                b,
                src_a: piece.src_start + (a - piece_start) * rate,
                src_b: piece.src_start + (b - piece_start) * rate,
            });
        }
        out
    }

    pub fn piece_at(&self, time: f64, speed: f64) -> Option<&Piece> {
        self.pieces.iter().find(|p| {
            time >= p.at.max(self.start) - 1e-6 && time < p.at + p.length(speed)
        })
    }

    pub fn source_span(&self, speed: f64) -> Option<(f64, f64)> {
        let mut first = f64::MAX;
        let mut last = f64::MIN;
        for part in self.parts(speed) {
            if self.pieces[part.piece_idx].path.is_some() {
                continue;
            }
            first = first.min(part.src_a);
            last = last.max(part.src_b);
        }
        if first <= last { Some((first, last)) } else { None }
    }

    pub fn build_graph(
        &self,
        input_index: usize,
        first_other: usize,
        speed: f64,
        info: &SourceInfo,
        read_start_us: i64,
    ) -> Result<String, String> {
        let mut chains = Vec::new();
        let mut labels = Vec::new();
        let frame_rate = info.frame_rate();
        let frame_at = |time: f64| -> i64 { ((time - self.start) * frame_rate - 1e-6).ceil() as i64 };
        let mut cursor: i64 = 0;

        let push_black = |frames: i64, chains: &mut Vec<String>, labels: &mut Vec<String>| {
            let label = format!("v{}", labels.len());
            chains.push(format!(
                "color=c=black:s={}x{}:r={},trim=end_frame={frames},setsar=1,format=yuv420p[{label}]",
                info.width, info.height, info.fps
            ));
            labels.push(label);
        };

        for part in self.parts(speed) {
            let piece = &self.pieces[part.piece_idx];
            let first = frame_at(part.a);
            let last = frame_at(part.b);
            let frames = last - first.max(cursor);
            if frames <= 0 {
                continue;
            }
            if first > cursor {
                push_black(first - cursor, &mut chains, &mut labels);
            }
            let rate = piece.rate(speed);
            let speed_filter = if (rate - 1.0).abs() > 1e-6 {
                format!(",setpts=(PTS-STARTPTS)/{}", num(rate))
            } else {
                ",setpts=PTS-STARTPTS".to_string()
            };
            let label = format!("v{}", labels.len());
            let input = match &piece.path {
                None => input_index,
                Some(p) => {
                    let ps = p.to_string_lossy();
                    let pos = self
                        .other_clips
                        .iter()
                        .position(|o| o.to_string_lossy().eq_ignore_ascii_case(&ps))
                        .unwrap_or(0);
                    first_other + pos
                }
            };
            let fit_str = if piece.path.is_none() {
                String::new()
            } else {
                fit(info)
            };
            let look_str = match &piece.look {
                Some(lk) => format!(",{}", lk.filter(info.width, info.height)?),
                None => String::new(),
            };
            let shift = if piece.path.is_none() { read_start_us } else { 0 };
            chains.push(format!(
                "[{input}:v:0]trim=start={}:end={}{speed_filter}{fit_str}{look_str},fps={},tpad=stop_mode=clone:stop={frames},trim=end_frame={frames},setsar=1,format=yuv420p[{label}]",
                shifted(part.src_a, shift),
                shifted(part.src_b, shift),
                info.fps
            ));
            labels.push(label);
            cursor = last;
        }

        let end = frame_at(self.end);
        if end > cursor {
            push_black(end - cursor, &mut chains, &mut labels);
        }
        if labels.len() == 1 {
            chains.push(format!("[{}]null[vout]", labels[0]));
        } else {
            let joined: String = labels.iter().map(|l| format!("[{l}]")).collect();
            chains.push(format!(
                "{joined}concat=n={}:v=1:a=0,setpts=N/(({})*TB)[vout]",
                labels.len(),
                info.fps
            ));
        }
        Ok(chains.join(";"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_info() -> SourceInfo {
        SourceInfo {
            width: 1920,
            height: 1080,
            fps: "60/1".into(),
            duration: 30.0,
            pixel_format: "yuv420p".into(),
            sample_aspect: "1:1".into(),
            constant_frame_rate: true,
            bitrate: 8_000_000,
        }
    }

    #[test]
    fn parses_plan_and_builds_graph_with_black_gap() {
        let j = json!({
            "window": { "start": 0.0, "end": 4.0 },
            "pieces": [
                { "at": 0.0, "srcStart": 1.0, "srcEnd": 2.0 },
                { "at": 3.0, "srcStart": 5.0, "srcEnd": 6.0, "speed": 1.0 }
            ]
        });
        let plan = VideoPlan::parse(&j, 1.0, 30.0).unwrap();
        assert!(plan.try_direct_range().is_none());
        let (first, last) = plan.source_span(1.0).unwrap();
        assert!((first - 1.0).abs() < 1e-6);
        assert!((last - 6.0).abs() < 1e-6);

        let graph = plan.build_graph(0, 2, 1.0, &sample_info(), 1_000_000).unwrap();
        assert!(graph.contains("[0:v:0]trim=start=0:end=1,setpts=PTS-STARTPTS,fps=60/1,tpad=stop_mode=clone:stop=60,trim=end_frame=60,setsar=1,format=yuv420p[v0]"));
        assert!(graph.contains("color=c=black:s=1920x1080:r=60/1,trim=end_frame=120,setsar=1,format=yuv420p[v1]"));
        assert!(graph.contains("[0:v:0]trim=start=4:end=5,setpts=PTS-STARTPTS"));
        assert!(graph.ends_with("[v0][v1][v2]concat=n=3:v=1:a=0,setpts=N/((60/1)*TB)[vout]"));
    }

    #[test]
    fn rejects_overlapping_pieces_and_detects_direct_range() {
        let overlap = json!({
            "window": { "start": 0.0, "end": 5.0 },
            "pieces": [
                { "at": 0.0, "srcStart": 0.0, "srcEnd": 3.0 },
                { "at": 2.0, "srcStart": 3.0, "srcEnd": 5.0 }
            ]
        });
        assert!(VideoPlan::parse(&overlap, 1.0, 10.0).is_err());

        let direct = json!({
            "window": { "start": 1.0, "end": 4.0 },
            "pieces": [{ "at": 0.0, "srcStart": 2.0, "srcEnd": 8.0 }]
        });
        let p = VideoPlan::parse(&direct, 1.0, 10.0).unwrap();
        let (s, e) = p.try_direct_range().unwrap();
        assert!((s - 3.0).abs() < 1e-6);
        assert!((e - 6.0).abs() < 1e-6);
    }
}
