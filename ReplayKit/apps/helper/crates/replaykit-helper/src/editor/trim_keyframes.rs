// scans a clip's keyframe (i-frame) timestamps with ffprobe for the trim UI's snap-to-keyframe markers. two strategies: a fast packet-flags pass first, falling back to a slower full frame decode pass when the fast pass comes back empty (some containers/codecs don't expose keyframe flags on the packet stream).
use crate::editor::job_coordinator;
use crate::locales;
use crate::storage::compression;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const PROBE_TIMEOUT_MS: u64 = 300_000;

#[derive(Clone, Debug, Default)]
pub struct KeyframeScanResult {
    pub ok: bool,
    pub pending: bool,
    pub name: Option<String>,
    pub keyframes: Vec<f64>,
    pub count: usize,
    pub cached: bool,
    pub method: Option<String>,
    pub probe_ms: i32,
    pub retry_ms: i32,
    pub message: Option<String>,
}

fn add_keyframe_time(times: &mut Vec<f64>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") {
        return;
    }
    let clean = trimmed.trim_matches('"');
    if let Ok(value) = clean.parse::<f64>()
        && value.is_finite()
        && value >= 0.0
    {
        times.push(value);
    }
}

pub(crate) fn complete_keyframe_times(mut times: Vec<f64>) -> Vec<f64> {
    times.sort_by(|a, b| a.total_cmp(b));
    let mut unique = Vec::new();
    let mut last = f64::NAN;
    for time in times {
        if last.is_nan() || (time - last).abs() > 0.001 {
            unique.push(time);
            last = time;
        }
    }
    if unique.is_empty() || unique[0].abs() > 0.001 {
        unique.insert(0, 0.0);
    }
    unique
}

pub(crate) fn add_packet_keyframe_time(times: &mut Vec<f64>, line: &str) {
    if line.trim().is_empty() {
        return;
    }
    let Some(last_comma) = line.rfind(',') else {
        return;
    };
    if !line[last_comma + 1..].contains('K') {
        return;
    }
    if let Some(first) = line.split(',').next() {
        add_keyframe_time(times, first);
    }
}

pub(crate) fn convert_frame_json_to_keyframes(json: &str) -> Result<Vec<f64>, String> {
    let data: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let mut times = Vec::new();
    if let Some(frames) = data.get("frames").and_then(Value::as_array) {
        for frame in frames {
            let mut raw = frame
                .get("best_effort_timestamp_time")
                .and_then(Value::as_str)
                .unwrap_or("");
            if raw.is_empty() {
                raw = frame
                    .get("pkt_pts_time")
                    .and_then(Value::as_str)
                    .unwrap_or("");
            }
            add_keyframe_time(&mut times, raw);
        }
    }
    Ok(complete_keyframe_times(times))
}

fn short_output(combined: &str) -> String {
    if combined.chars().count() > 300 {
        format!("{}...", combined.chars().take(300).collect::<String>())
    } else {
        combined.to_string()
    }
}

pub fn run(
    ffprobe: &str,
    source_path: &Path,
    clip_name: &str,
    cancel: &Arc<AtomicBool>,
) -> KeyframeScanResult {
    let _reader = job_coordinator::read_source(source_path);
    if !Path::new(ffprobe).is_file() {
        return KeyframeScanResult {
            ok: false,
            message: Some(locales::message("editor.fastTrimSnapPointsUnavailable", &[])),
            ..Default::default()
        };
    }
    if !source_path.is_file() {
        return KeyframeScanResult {
            ok: false,
            message: Some(locales::message("common.sourceClipNotFound", &[])),
            ..Default::default()
        };
    }

    let sw = Instant::now();
    let src_str = source_path.to_string_lossy().to_string();
    let mut packet_times = Vec::new();
    let mut packet_output = String::with_capacity(301);

    let packet_result = {
        let mut on_line = |line: &str| {
            add_packet_keyframe_time(&mut packet_times, line);
            if packet_output.len() < 301 {
                let rem = 301 - packet_output.len();
                for ch in line.chars() {
                    if packet_output.len() + ch.len_utf8() > 301 {
                        break;
                    }
                    packet_output.push(ch);
                }
                if packet_output.len() < 301 && rem > 0 {
                    packet_output.push('\n');
                }
            }
        };
        match compression::invoke_native_capture(
            ffprobe,
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_packets",
                "-show_entries",
                "packet=pts_time,flags",
                "-of",
                "csv=p=0",
                &src_str,
            ],
            Some(cancel),
            PROBE_TIMEOUT_MS,
            false,
            Some(&mut on_line),
        ) {
            Ok(r) => r,
            Err(e) => {
                return KeyframeScanResult {
                    ok: false,
                    message: Some(locales::message(
                        "editor.couldNotReadKeyframesError",
                        &[("error", e)],
                    )),
                    ..Default::default()
                };
            }
        }
    };

    let mut method = "packets";
    for line in &packet_result.output {
        add_packet_keyframe_time(&mut packet_times, line);
    }
    let mut unique = if packet_result.exit_code == 0 {
        complete_keyframe_times(packet_times)
    } else {
        Vec::new()
    };

    if packet_result.exit_code != 0 || unique.len() <= 1 {
        let frame_result = match compression::invoke_native_capture(
            ffprobe,
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-skip_frame",
                "nokey",
                "-show_frames",
                "-show_entries",
                "frame=best_effort_timestamp_time,pkt_pts_time",
                "-of",
                "json=compact=1",
                &src_str,
            ],
            Some(cancel),
            PROBE_TIMEOUT_MS,
            false,
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                return KeyframeScanResult {
                    ok: false,
                    message: Some(locales::message(
                        "editor.couldNotReadKeyframesError",
                        &[("error", e)],
                    )),
                    ..Default::default()
                };
            }
        };
        method = "frames";
        if frame_result.exit_code != 0 {
            let packet_msg = if packet_result.exit_code != 0 {
                let mut combined = packet_output;
                combined.push_str(&packet_result.output.join("\n"));
                short_output(&combined)
            } else {
                "packet probe returned no keyframe packet data".to_string()
            };
            let frame_msg = short_output(&frame_result.output.join("\n"));
            return KeyframeScanResult {
                ok: false,
                message: Some(format!(
                    "ffprobe keyframe probe failed (packet exit={}, frame exit={}): {} {}",
                    packet_result.exit_code, frame_result.exit_code, packet_msg, frame_msg
                )),
                probe_ms: sw.elapsed().as_millis() as i32,
                ..Default::default()
            };
        }
        let json = frame_result.output.join("\n");
        if json.trim().is_empty() {
            return KeyframeScanResult {
                ok: false,
                message: Some("ffprobe returned no keyframe data".into()),
                probe_ms: sw.elapsed().as_millis() as i32,
                ..Default::default()
            };
        }
        unique = match convert_frame_json_to_keyframes(&json) {
            Ok(list) => list,
            Err(e) => {
                return KeyframeScanResult {
                    ok: false,
                    message: Some(locales::message(
                        "editor.couldNotReadKeyframesError",
                        &[("error", e)],
                    )),
                    probe_ms: sw.elapsed().as_millis() as i32,
                    ..Default::default()
                };
            }
        };
    }

    let count = unique.len();
    KeyframeScanResult {
        ok: true,
        pending: false,
        name: Some(clip_name.to_string()),
        keyframes: unique,
        count,
        cached: false,
        method: Some(method.to_string()),
        probe_ms: sw.elapsed().as_millis() as i32,
        retry_ms: 0,
        message: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_packet_lines_and_deduplicates_times() {
        let mut times = Vec::new();
        add_packet_keyframe_time(&mut times, "2.000000,K_");
        add_packet_keyframe_time(&mut times, "2.033333,__");
        add_packet_keyframe_time(&mut times, "2.000500,K_");
        add_packet_keyframe_time(&mut times, "4.000000,K");
        add_packet_keyframe_time(&mut times, "N/A,K_");
        let done = complete_keyframe_times(times);
        assert_eq!(done, vec![0.0, 2.0, 4.0]);
    }

    #[test]
    fn converts_frame_json_with_pkt_pts_fallback() {
        let raw = r#"{"frames":[{"best_effort_timestamp_time":"1.5"},{"pkt_pts_time":"3.25"},{"best_effort_timestamp_time":"N/A"}]}"#;
        let list = convert_frame_json_to_keyframes(raw).unwrap();
        assert_eq!(list, vec![0.0, 1.5, 3.25]);
    }
}
