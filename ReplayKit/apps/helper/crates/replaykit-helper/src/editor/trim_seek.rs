// where a precise save starts reading the source: at a keyframe near the cut instead of the start of the clip, which skips decoding everything before it, taken only when the packets show that the frames from there come out of the decoder with the same times as when the whole clip before them is decoded
use crate::editor::video_plan;
use crate::log;
use crate::storage::compression;
use crate::storage::file_util;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

// how many packets apart a frame and the packet that times it may be, bounding decoder reorder depth
const WINDOW: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub pts: i64,
    pub dts: i64,
    pub key: bool,
}

fn gcd(mut a: i64, mut b: i64) -> i64 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

// rounds num / den away from zero for non-negative num and positive den
fn round_div_away_from_zero(num: i128, den: i128) -> i128 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

// integer ceiling of num / den for positive den
fn ceil_div(num: i128, den: i128) -> i128 {
    if num >= 0 {
        (num + den - 1) / den
    } else {
        num / den
    }
}

// parses a non-negative decimal second string into microseconds rounded away from zero
fn parse_start_us(raw: &str) -> Option<i64> {
    let v: f64 = raw.trim().parse().ok()?;
    if !v.is_finite() || v < 0.0 || v >= 1_000_000_000.0 {
        return None;
    }
    let s = raw.trim();
    if let Some((whole_s, frac_s)) = s.split_once('.') {
        if whole_s.bytes().all(|b| b.is_ascii_digit()) && frac_s.bytes().all(|b| b.is_ascii_digit()) {
            let whole: i128 = if whole_s.is_empty() { 0 } else { whole_s.parse().ok()? };
            let mut frac: i128 = 0;
            let bytes = frac_s.as_bytes();
            for i in 0..6 {
                let d = if i < bytes.len() { (bytes[i] - b'0') as i128 } else { 0 };
                frac = frac * 10 + d;
            }
            if bytes.len() > 6 && bytes[6] >= b'5' {
                frac += 1;
            }
            return i64::try_from(whole * 1_000_000 + frac).ok();
        }
    } else if s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty() {
        let whole: i128 = s.parse().ok()?;
        return i64::try_from(whole * 1_000_000).ok();
    }
    Some((v * 1_000_000.0).round() as i64)
}

// runs ffprobe over the source up to a little past the cut and returns the seek point in microseconds, or None to read from start
pub fn find(
    ffprobe: &str,
    path: &Path,
    from_us: i64,
    to_us: i64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Option<i64> {
    // a second before the cut stays for the output seek, so a cut in the first seconds has nothing worth skipping
    if from_us < 3_000_000 || ffprobe.trim().is_empty() || !Path::new(ffprobe).is_file() {
        return None;
    }
    match probe(ffprobe, path, from_us, to_us, cancel) {
        Ok(point) => {
            let desc = match point {
                None => "start of the clip".to_string(),
                Some(us) => format!("{} s", video_plan::format_micros(us)),
            };
            let cut_str = file_util::fmt_num(from_us as f64 / 1_000_000.0, 3);
            log::write(&format!("Trim read point: {desc} for a cut from {cut_str} s"));
            point
        }
        Err(err) => {
            log::write(&format!("Trim read point scan failed: {err}"));
            None
        }
    }
}

fn probe(
    ffprobe: &str,
    path: &Path,
    from_us: i64,
    to_us: i64,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Option<i64>, String> {
    let path_str = path.to_string_lossy().to_string();
    let info = compression::invoke_native_capture(
        ffprobe,
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,time_base:format=start_time",
            "-of",
            "csv=p=0",
            &path_str,
        ],
        cancel,
        30_000,
        false,
        None,
    )?;
    if info.exit_code != 0 {
        return Ok(None);
    }
    // the video first, then every audio stream, since a save maps the first video and all the audio
    let mut bases: Vec<i64> = Vec::new();
    let mut video = false;
    let mut start_us: i64 = -1;
    for line in &info.output {
        let parts: Vec<&str> = line.trim().split(',').collect();
        if parts.len() == 2 && (parts[0] == "video" || parts[0] == "audio") {
            if parts[0] == "video" && video {
                continue;
            }
            let tb: Vec<&str> = parts[1].split('/').collect();
            if tb.len() != 2 || tb[0] != "1" {
                return Ok(None);
            }
            let Ok(den) = tb[1].parse::<i64>() else {
                return Ok(None);
            };
            if den <= 0 {
                return Ok(None);
            }
            if parts[0] == "video" {
                bases.insert(0, den);
                video = true;
            } else {
                bases.push(den);
            }
        } else if parts.len() == 1
            && let Some(parsed) = parse_start_us(parts[0])
        {
            start_us = parsed;
        }
    }
    if !video || start_us < 0 {
        return Ok(None);
    }
    let until = format!("%+{}", file_util::fmt_num(to_us as f64 / 1_000_000.0 + 3.0, 3));
    let scan = compression::invoke_native_capture(
        ffprobe,
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            &until,
            "-show_entries",
            "packet=pts,dts,flags",
            "-of",
            "csv=p=0",
            &path_str,
        ],
        cancel,
        120_000,
        false,
        None,
    )?;
    if scan.exit_code != 0 {
        return Ok(None);
    }
    let mut packets = Vec::new();
    for line in &scan.output {
        let parts: Vec<&str> = line.trim().split(',').collect();
        if parts.len() != 3 {
            continue;
        }
        // a packet without both times leaves the decoder guessing in ways this cannot follow
        let (Ok(pts), Ok(dts)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) else {
            return Ok(None);
        };
        packets.push(Packet {
            pts,
            dts,
            key: parts[2].starts_with('K'),
        });
    }
    Ok(read_point(&packets, &bases, start_us, from_us))
}

// the decoder times each frame by its pts until it has seen the pts go backwards more often than the dts, and by its dts from then on (guess_correct_pts in libavcodec), so a read that starts at a keyframe has not counted the faults before it and can time a frame differently from a read of the whole clip -- obs leaves two frames with one pts where the pieces of a disk buffer clip are joined. a keyframe is taken when no fault lies before it, or when a fault after it, which turns that read over to the dts too, is done before the cut. the read point sits on the microsecond grid that every time base holds exactly, so the seek moves every timestamp by a whole number of ticks
pub fn read_point(packets: &[Packet], bases: &[i64], start_us: i64, from_us: i64) -> Option<i64> {
    if packets.is_empty() || bases.is_empty() || start_us < 0 {
        return None;
    }
    let den = bases[0];
    if den <= 0 {
        return None;
    }
    let mut unit: i64 = 1;
    for &d in bases {
        if d <= 0 {
            return None;
        }
        let step = 1_000_000 / gcd(1_000_000, d);
        unit = (unit / gcd(unit, step)).checked_mul(step)?;
        if unit > 1_000_000 {
            return None;
        }
    }
    // the start of the file in ticks, rounded the way ffmpeg moves timestamps by it
    let offset = round_div_away_from_zero(start_us as i128 * den as i128, 1_000_000) as i64;
    // cut in ticks scaled by 1_000_000 for exact comparison without floating point drift
    let cut_scaled = (offset as i128) * 1_000_000 + (from_us as i128) * (den as i128);

    // pairs of packets with identical pts, earlier first; any pts going backwards past the reorder window cannot be placed
    let mut pairs: Vec<[usize; 2]> = Vec::new();
    let mut first_at: HashMap<i64, usize> = HashMap::new();
    let mut settled = i64::MIN;
    for (i, p) in packets.iter().enumerate() {
        if p.pts < p.dts || (i > 0 && p.dts <= packets[i - 1].dts) {
            return None;
        }
        if i >= WINDOW {
            settled = settled.max(packets[i - WINDOW].pts);
        }
        if p.pts <= settled {
            return None;
        }
        if let Some(&first) = first_at.get(&p.pts) {
            pairs.push([first, i]);
        } else {
            first_at.insert(p.pts, i);
        }
    }

    let keys: Vec<usize> = packets
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.key.then_some(i))
        .collect();
    for n in (0..keys.len()).rev() {
        let key = packets[keys[n]];
        // past this keyframe by pts and dts and short of the next by both so the seek lands on it either way
        let lo = key.pts.max(key.dts) + 1;
        let hi = if n + 1 < keys.len() {
            packets[keys[n + 1]].pts.min(packets[keys[n + 1]].dts)
        } else {
            i64::MAX
        };
        let num = (lo as i128 - offset as i128) * 1_000_000;
        let step_den = (den as i128) * (unit as i128);
        let us = ceil_div(num, step_den) * (unit as i128);
        if us > from_us as i128 - 1_000_000 {
            continue;
        }
        if us <= 0 {
            return None;
        }
        if (offset as i128) + (us * (den as i128)) / 1_000_000 >= hi as i128 {
            continue;
        }
        if same(packets, &pairs, keys[n], cut_scaled) {
            return i64::try_from(us).ok();
        }
    }
    None
}

// whether a read from the keyframe at index key gives every frame from the cut on the same timestamp as a full read
fn same(packets: &[Packet], pairs: &[[usize; 2]], key: usize, cut_scaled: i128) -> bool {
    let key_pts = packets[key].pts;
    let mut before = false;
    let mut first: Option<[usize; 2]> = None;
    for &pair in pairs {
        if pair[0] >= key && packets[pair[0]].pts >= key_pts {
            if first.is_none() || packets[pair[0]].pts < packets[first.unwrap()[0]].pts {
                first = Some(pair);
            }
        } else {
            before = true;
        }
    }
    let Some(first) = first else {
        return !before;
    };
    // the decoder pipeline is still filling right after a seek, so a fault that close to the keyframe is not taken as timed the same
    if first[0] < key + WINDOW {
        return false;
    }
    if !before {
        return true;
    }
    // until that fault the seeked read times by pts and the full read by dts, so those frames must fall before the cut either way
    let mut reach = packets[first[0]].pts;
    let end = packets.len().min(first[1] + WINDOW);
    for p in &packets[first[1]..end] {
        reach = reach.max(p.dts);
    }
    ((reach as i128) + 1) * 1_000_000 < cut_scaled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_clean_packets(count: usize, key_every: usize, step: i64) -> Vec<Packet> {
        (0..count)
            .map(|i| Packet {
                pts: i as i64 * step,
                dts: i as i64 * step,
                key: i % key_every == 0,
            })
            .collect()
    }

    #[test]
    fn clean_stream_picks_latest_keyframe_before_cut_minus_one_sec() {
        // 30fps at time_base 1/90000 => 3000 ticks per frame, keyframes every 2s (60 frames)
        let packets = make_clean_packets(360, 60, 3000);
        // cut at 10.0s -> must be <= 9.0s -> keyframe at 8.0s (index 240, pts=720000)
        // lo = 720001 ticks = 8.000011... s; common grid for 90000 and 48000 is lcm(100, 125) = 500 us
        let pt = read_point(&packets, &[90000, 48000], 0, 10_000_000).unwrap();
        assert!(pt > 8_000_000);
        assert!(pt <= 9_000_000);
        assert_eq!(pt % 500, 0);
        assert_eq!(pt, 8_000_500);
    }

    #[test]
    fn duplicate_pts_before_keyframe_rejects_seek_without_later_fault() {
        let mut packets = make_clean_packets(360, 60, 3000);
        // duplicate pts at index 10 and 11 (before all keyframes after 0)
        packets[11].pts = packets[10].pts;
        // dts stays strictly increasing, pts stays >= dts? make pts slightly higher on 10 and 11
        packets[10].pts = packets[11].dts;
        packets[11].pts = packets[11].dts;
        // keyframe at 8s has a fault before it and none after -> rejected; keyframe at 0s has us <= 0 -> None
        let pt = read_point(&packets, &[90000], 0, 10_000_000);
        assert!(pt.is_none());
    }

    #[test]
    fn duplicate_pts_both_before_and_after_keyframe_allowed_when_resolved_before_cut() {
        let mut packets = make_clean_packets(360, 60, 3000);
        // fault 1 at index 10/11 (0.33s)
        packets[10].pts = packets[11].dts;
        packets[11].pts = packets[11].dts;
        // fault 2 at index 150/151 (5.0s, which is >= key at 120 (4.0s) + 16 and well before cut at 10.0s)
        packets[150].pts = packets[151].dts;
        packets[151].pts = packets[151].dts;
        // keyframe at 8s (240) and 6s (180) have no fault after them so they are skipped; keyframe at 4s (120) succeeds
        let pt = read_point(&packets, &[90000], 0, 10_000_000).unwrap();
        assert_eq!(pt, 4_000_100);
    }

    #[test]
    fn rejects_pts_below_dts_and_non_monotonic_dts() {
        let mut packets = make_clean_packets(200, 60, 3000);
        packets[50].pts = packets[50].dts - 1;
        assert!(read_point(&packets, &[90000], 0, 5_000_000).is_none());

        let mut packets2 = make_clean_packets(200, 60, 3000);
        packets2[50].dts = packets2[49].dts;
        assert!(read_point(&packets2, &[90000], 0, 5_000_000).is_none());
    }

    #[test]
    fn parse_start_us_handles_decimals_and_rounding() {
        assert_eq!(parse_start_us("0.000000"), Some(0));
        assert_eq!(parse_start_us("1.5"), Some(1_500_000));
        assert_eq!(parse_start_us("0.0000005"), Some(1));
        assert_eq!(parse_start_us("-1.0"), None);
        assert_eq!(parse_start_us("N/A"), None);
    }
}
