// the audio tracks of a clip as the editor uses them: which tracks the clip has, and every track the editor lays out cut into a small audio file that the page plays next to the muted video, with the waveform of each one
use crate::clips::{clip_cache, library, mp4_tracks, saved_clip_audio, util};
pub use crate::editor::preview_jobs::PreviewJobs;
use crate::locales;
use crate::log;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const AUDIO_TRACK_LABELS: [&str; 4] = ["All audio", "PC audio", "Discord", "Microphone"];
pub const SINGLE_TRACK_LABEL: &str = "Audio";
const NUMBERED_TRACK_LABEL: &str = "Track ";

// the waveform is read from the track at a low sample rate and kept as the loudest sample of every 40 ms
const PEAK_SAMPLE_RATE: usize = 8000;
const PEAK_RATE: usize = 25;

pub fn numbered_audio_track_label(index: usize) -> String {
    format!("{NUMBERED_TRACK_LABEL}{}", index + 1)
}

pub fn audio_track_label(index: usize) -> String {
    if index < AUDIO_TRACK_LABELS.len() {
        AUDIO_TRACK_LABELS[index].to_string()
    } else {
        numbered_audio_track_label(index)
    }
}

pub fn audio_track_name(label: &str) -> String {
    if label == AUDIO_TRACK_LABELS[0] {
        return locales::message("editor.allAudio", &[]);
    }
    if label == AUDIO_TRACK_LABELS[1] {
        return locales::message("editor.trackPcAudio", &[]);
    }
    if label == AUDIO_TRACK_LABELS[3] {
        return locales::message("common.microphone", &[]);
    }
    if label == SINGLE_TRACK_LABEL {
        return locales::message("common.audio", &[]);
    }
    if let Some(rest) = label.strip_prefix(NUMBERED_TRACK_LABEL)
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = rest.parse::<i32>()
    {
        return locales::message("editor.trackNumber", &[("number", num.to_string())]);
    }
    label.to_string()
}

fn jobs() -> &'static PreviewJobs {
    static J: OnceLock<PreviewJobs> = OnceLock::new();
    J.get_or_init(PreviewJobs::new)
}

fn root_dir() -> PathBuf {
    clip_cache::kind_dir("tracks")
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

pub fn read_audio_labels(path: &Path) -> Option<Vec<String>> {
    if let Some(mp4) = mp4_tracks::read_file(path) {
        return Some(
            mp4.into_iter()
                .filter(|t| t.audio)
                .map(|t| t.handler_name)
                .collect(),
        );
    }
    let ffprobe = util::resolve_ffprobe()?;
    let path_str = path.to_string_lossy().to_string();
    let args = [
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "stream=index:stream_tags=title",
        "-of",
        "json",
        &path_str,
    ];
    let probe = match util::run_native_capture(&ffprobe, &args, 15_000, false, None) {
        Ok(p) => p,
        Err(e) => {
            log::write(&format!("Could not probe clip audio: {e}"));
            return None;
        }
    };
    if probe.timed_out || probe.exit_code != 0 {
        return None;
    }
    let raw = probe.output.join("\n");
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            log::write(&format!("Could not probe clip audio: {e}"));
            return None;
        }
    };
    let streams = parsed.get("streams")?.as_array()?;
    Some(
        streams
            .iter()
            .map(|s| {
                s.get("tags")
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            })
            .collect(),
    )
}

// what the editor asks for: the tracks it lays out and whether their audio files and waveforms are ready; asking also starts cutting them out when that has not been done. a clip with separate tracks lists the ones after the mix, since the mix is what they add up to, and a clip with one audio stream lists that stream. the warm up after a recording asks the same way at a lower priority, so a game running meanwhile does not notice
pub fn describe(clip_name: &str, low_priority: bool) -> Value {
    let Some(clip) = library::resolve_safe_clip_path(clip_name) else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    if !clip.full.is_file() {
        return fail(locales::message("common.clipNotFound", &[]));
    }
    let audio = read_audio_labels(&clip.full);
    let count = audio.as_ref().map(|v| v.len()).unwrap_or(0);
    let obs_mix = count == AUDIO_TRACK_LABELS.len()
        && audio
            .as_ref()
            .is_some_and(|v| v.iter().all(|l| l == saved_clip_audio::OBS_AUDIO_HANDLER));
    let first = if count >= 2
        && (obs_mix
            || audio
                .as_ref()
                .and_then(|v| v.first())
                .is_some_and(|l| l == AUDIO_TRACK_LABELS[0]))
    {
        1
    } else {
        0
    };

    let mut tracks = Vec::new();
    for i in first..count {
        let mut label = if obs_mix {
            audio_track_label(i)
        } else {
            audio
                .as_ref()
                .and_then(|v| v.get(i))
                .cloned()
                .unwrap_or_default()
        };
        if label.trim().is_empty() {
            label = if count >= 2 {
                numbered_audio_track_label(i)
            } else {
                SINGLE_TRACK_LABEL.to_string()
            };
        }
        tracks.push(json!({
            "index": i,
            "label": label,
            "name": audio_track_name(&label),
        }));
    }

    if count < 1 {
        // a clip with no audio at all takes audio from outside, but only when its boxes could be read; one that could not may hold audio that is not seen
        return json!({
            "ok": true,
            "audioTracks": count,
            "tracks": tracks,
            "readable": audio.is_some(),
        });
    }

    // one folder per state of a clip, so an edited or replaced clip never plays the audio of its old self
    let tag = if first == 0 { "peaks-all" } else { "peaks" };
    let Some(key) = clip_cache::key_for(&clip.name, &clip.full, tag)
        .filter(|k| clip_cache::is_valid_key(k))
    else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    let dir = root_dir().join(&key);
    let ready = dir.join(clip_cache::DONE_MARKER).is_file();
    let mut res = json!({
        "ok": true,
        "audioTracks": count,
        "tracks": tracks,
        "key": key,
        "ready": ready,
    });
    if ready {
        clip_cache::touch(&dir);
    } else {
        let source = clip.full.clone();
        let dir_clone = dir.clone();
        if let Some(err) = jobs().ensure(&key, source.clone(), move || {
            extract(&source, first, count, &dir_clone, low_priority)
        }) && let Some(obj) = res.as_object_mut()
        {
            obj.insert("error".into(), Value::String(err));
        }
    }
    res
}

// the audio file of one track, or None when the key or the number is not one this helper made or the file is not finished
pub fn path_for(key: &str, index_text: &str) -> Option<PathBuf> {
    if !clip_cache::is_valid_key(key) {
        return None;
    }
    if index_text.is_empty() || !index_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let idx = index_text.parse::<usize>().ok()?;
    if idx > 15 {
        return None;
    }
    let dir = root_dir().join(key);
    if !dir.join(clip_cache::DONE_MARKER).is_file() {
        return None;
    }
    let path = dir.join(format!("t{idx}.m4a"));
    if path.is_file() { Some(path) } else { None }
}

// the waveform file of one track, under the same rules as the audio file
pub fn peaks_path_for(key: &str, index_text: &str) -> Option<PathBuf> {
    let audio = path_for(key, index_text)?;
    let peaks = audio.with_extension("peaks.json");
    if peaks.is_file() { Some(peaks) } else { None }
}

fn extract(
    source: &Path,
    first: usize,
    count: usize,
    dir: &Path,
    low_priority: bool,
) -> Result<(), String> {
    let Some(ffmpeg) = util::resolve_ffmpeg() else {
        return Err(locales::message("common.ffmpegWasNotFound", &[]));
    };
    clip_cache::prune(dir);
    if dir.exists() {
        let _ = fs::remove_dir_all(dir);
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;

    // a track that is aac already is copied as it is, which takes a fraction of a second where encoding it again takes seconds on a long clip; any other codec is encoded to aac for the page
    let codecs = mp4_tracks::audio_sample_entries(source);
    let mut run = run_extract(&ffmpeg, source, first, count, dir, &codecs, low_priority)?;
    if run.exit_code != 0 && codecs.iter().any(|c| c == "mp4a") {
        // something the copy did not take, so every track is encoded this time
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        run = run_extract(&ffmpeg, source, first, count, dir, &[], low_priority)?;
    }
    if run.exit_code != 0 {
        let text = run.output.join(" ");
        let short: String = text.chars().take(300).collect();
        return Err(format!("ffmpeg exit {}: {short}", run.exit_code));
    }
    for i in first..count {
        let raw = dir.join(format!("t{i}.raw"));
        let peaks = dir.join(format!("t{i}.peaks.json"));
        write_peaks(&raw, &peaks).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&raw);
    }
    fs::write(dir.join(clip_cache::DONE_MARKER), "ok").map_err(|e| e.to_string())?;
    Ok(())
}

fn run_extract(
    ffmpeg: &Path,
    source: &Path,
    first: usize,
    count: usize,
    dir: &Path,
    codecs: &[String],
    low_priority: bool,
) -> Result<util::NativeCaptureResult, String> {
    let mut argv: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        source.to_string_lossy().to_string(),
    ];
    for i in first..count {
        let copy = codecs.get(i).is_some_and(|c| c == "mp4a");
        argv.push("-map".into());
        argv.push(format!("0:a:{i}"));
        if copy {
            argv.extend(["-c:a".into(), "copy".into()]);
        } else {
            argv.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "128k".into()]);
        }
        argv.extend([
            "-movflags".into(),
            "+faststart".into(),
            dir.join(format!("t{i}.m4a")).to_string_lossy().to_string(),
        ]);
        // the same stream once more as raw samples for the waveform, in the same pass over the file
        argv.extend([
            "-map".into(),
            format!("0:a:{i}"),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            PEAK_SAMPLE_RATE.to_string(),
            "-f".into(),
            "s16le".into(),
            dir.join(format!("t{i}.raw")).to_string_lossy().to_string(),
        ]);
    }
    util::run_native_capture(ffmpeg, &argv, 20 * 60 * 1000, low_priority, None)
        .map_err(|e| e.to_string())
}

// the loudest sample of every 40 ms of a raw 16 bit mono file, scaled to 0-255, as json the page can draw from; gives back how long the samples run in seconds
pub fn write_peaks(raw_path: &Path, json_path: &Path) -> io::Result<f64> {
    let bucket = PEAK_SAMPLE_RATE / PEAK_RATE;
    let mut peaks: Vec<u32> = Vec::new();
    let mut samples: u64 = 0;
    let mut max_val: i32 = 0;
    let mut in_bucket: usize = 0;

    let mut f = File::open(raw_path)?;
    let mut buf = vec![0u8; 65536];
    loop {
        // a read can come back short, and a sample is two bytes, so the buffer is filled as far as the file goes
        let mut got = 0;
        while got < buf.len() {
            let n = f.read(&mut buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got < 2 {
            break;
        }
        let mut i = 0;
        while i + 1 < got {
            let sample = (i16::from_le_bytes([buf[i], buf[i + 1]]) as i32).abs();
            if sample > max_val {
                max_val = sample;
            }
            samples += 1;
            in_bucket += 1;
            if in_bucket == bucket {
                peaks.push(((max_val as i64 * 255) / 32767).min(255) as u32);
                max_val = 0;
                in_bucket = 0;
            }
            i += 2;
        }
        if got < buf.len() {
            break;
        }
    }
    if in_bucket > 0 {
        peaks.push(((max_val as i64 * 255) / 32767).min(255) as u32);
    }
    let duration = samples as f64 / PEAK_SAMPLE_RATE as f64;
    let dur_str = util::trim_decimal(duration, 3);
    let mut out = format!("{{\"rate\":{PEAK_RATE},\"duration\":{dur_str},\"peaks\":[");
    for (idx, p) in peaks.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&p.to_string());
    }
    out.push_str("]}");
    fs::write(json_path, out.as_bytes())?;
    Ok(duration)
}

// the track boxes of a clip as they are in the file, for whoever needs to see why a player picks the track it does
pub fn inspect(clip_name: &str) -> Value {
    let Some(clip) = library::resolve_safe_clip_path(clip_name) else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    if !clip.full.is_file() {
        return fail(locales::message("common.clipNotFound", &[]));
    }
    match mp4_tracks::read_file_checked(&clip.full) {
        Ok(Some(tracks)) => {
            let list: Vec<Value> = tracks
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "kind": if t.audio { "audio" } else if t.video { "video" } else { "other" },
                        "enabled": (t.flags & 1) != 0,
                        "flags": t.flags,
                        "alternateGroup": t.alternate_group,
                    })
                })
                .collect();
            json!({
                "ok": true,
                "name": clip.name,
                "tracks": list,
            })
        }
        Ok(None) => fail(locales::message("editor.notAnMp4WithAReadable", &[])),
        Err(e) => fail(e.to_string()),
    }
}
