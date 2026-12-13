// the film strip of the editor made ahead of time: a row of small frames of the clip in one picture, kept in the cache, so the editor draws the video row from a file instead of seeking the video once for every frame, which takes seconds on a long clip every time it is opened
use crate::clips::{clip_cache, library, util};
use crate::editor::preview_jobs::PreviewJobs;
use crate::locales;
use crate::storage::compression;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const STRIP_FILE: &str = "strip.jpg";
const MANIFEST_FILE: &str = "strip.json";
// how many frames the strip holds; the timeline draws every cell of its video row from the nearest of them
const FRAMES: usize = 24;
// the width of a frame in pixels, which is what the editor draws them at
const FRAME_WIDTH: i32 = 160;

// frames are cut out a few at a time, quickly when the editor waits for them and gently when it is only a warm up after a recording
fn parallel_workers(gentle: bool) -> usize {
    if gentle {
        return 1;
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cpus / 2).clamp(2, 4)
}

fn jobs() -> &'static PreviewJobs {
    static J: OnceLock<PreviewJobs> = OnceLock::new();
    J.get_or_init(PreviewJobs::new)
}

fn root_dir() -> PathBuf {
    clip_cache::kind_dir("film")
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

// what the editor asks for: the key of the strip, whether it is ready and the time of every frame in it; asking also starts making it when that has not been done
pub fn describe(clip_name: &str, low_priority: bool) -> Value {
    let Some(clip) = library::resolve_safe_clip_path(clip_name) else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    if !clip.full.is_file() {
        return fail(locales::message("common.clipNotFound", &[]));
    }
    let tag = format!("film{FRAMES}");
    let Some(key) = clip_cache::key_for(&clip.name, &clip.full, &tag)
        .filter(|k| clip_cache::is_valid_key(k))
    else {
        return fail(locales::message("common.clipNotFound", &[]));
    };
    let dir = root_dir().join(&key);

    let mut ready = false;
    let mut times_val: Option<Value> = None;
    if dir.join(clip_cache::DONE_MARKER).is_file()
        && let Ok(text) = fs::read_to_string(dir.join(MANIFEST_FILE))
        && let Ok(parsed) = serde_json::from_str::<Value>(&text)
        && let Some(t) = parsed.get("times")
    {
        times_val = Some(t.clone());
        ready = true;
        clip_cache::touch(&dir);
    }

    let mut res = json!({
        "ok": true,
        "key": key,
        "ready": ready,
        "count": FRAMES,
    });
    if let Some(t) = times_val
        && let Some(obj) = res.as_object_mut()
    {
        obj.insert("times".into(), t);
    }
    if !ready {
        let source = clip.full.clone();
        let dir_clone = dir.clone();
        if let Some(err) = jobs().ensure(&key, source.clone(), move || {
            make(&source, &dir_clone, low_priority)
        }) && let Some(obj) = res.as_object_mut()
        {
            obj.insert("error".into(), Value::String(err));
        }
    }
    res
}

// the picture of a finished strip, or None when the key is not one this helper made or the strip is not finished
pub fn path_for(key: &str) -> Option<PathBuf> {
    if !clip_cache::is_valid_key(key) {
        return None;
    }
    let dir = root_dir().join(key);
    if !dir.join(clip_cache::DONE_MARKER).is_file() {
        return None;
    }
    let strip = dir.join(STRIP_FILE);
    if strip.is_file() { Some(strip) } else { None }
}

fn make(source: &Path, dir: &Path, gentle: bool) -> Result<(), String> {
    let caps = compression::get_tool_paths();
    let ffmpeg_str = caps
        .get("ffmpeg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ffprobe_str = caps
        .get("ffprobe")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ffmpeg = PathBuf::from(&ffmpeg_str);
    if ffmpeg_str.trim().is_empty() || !ffmpeg.is_file() {
        return Err(locales::message("common.ffmpegWasNotFound", &[]));
    }
    let meta = compression::get_video_metadata(&ffprobe_str, &ffmpeg_str, source);
    if !meta.ok || !meta.duration.is_finite() || meta.duration <= 0.0 {
        return Err(locales::message("editor.clipLengthCouldNotBeRead", &[]));
    }
    let duration = meta.duration;
    clip_cache::prune(dir);
    if dir.exists() {
        let _ = fs::remove_dir_all(dir);
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;

    // the middle of every one of equal parts of the clip
    let mut times = [0.0f64; FRAMES];
    for (i, slot) in times.iter_mut().enumerate() {
        *slot = (duration * (i as f64 + 0.5) / FRAMES as f64)
            .min(duration - 0.04)
            .max(0.0);
    }

    let made = Arc::new(Mutex::new([false; FRAMES]));
    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = parallel_workers(gentle);

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let ffmpeg_c = ffmpeg.clone();
        let source_c = source.to_path_buf();
        let dir_c = dir.to_path_buf();
        let made_c = Arc::clone(&made);
        let idx_c = Arc::clone(&next_idx);
        handles.push(std::thread::spawn(move || {
            loop {
                let i = idx_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= FRAMES {
                    break;
                }
                let frame = dir_c.join(format!("f{i:02}.jpg"));
                // the frame at the key frame before the time, since decoding on to the exact frame costs far more on a clip with long gaps between key frames and a strip does not need it
                let argv = vec![
                    "-y".into(),
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "error".into(),
                    "-ss".into(),
                    util::trim_decimal(times[i], 3),
                    "-noaccurate_seek".into(),
                    "-i".into(),
                    source_c.to_string_lossy().to_string(),
                    "-frames:v".into(),
                    "1".into(),
                    "-vf".into(),
                    format!("scale={FRAME_WIDTH}:-2:flags=fast_bilinear"),
                    "-q:v".into(),
                    "5".into(),
                    frame.to_string_lossy().to_string(),
                ];
                let ok = util::run_native_capture(&ffmpeg_c, &argv, 60_000, gentle, None)
                    .is_ok_and(|r| !r.timed_out && r.exit_code == 0 && frame.is_file());
                made_c.lock().unwrap_or_else(|e| e.into_inner())[i] = ok;
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }

    let flags = *made.lock().unwrap_or_else(|e| e.into_inner());
    if !flags.iter().any(|&m| m) {
        return Err(locales::message("editor.noFrameCouldBeRead", &[]));
    }
    // a frame that could not be read is the one next to it, so the strip never has a hole
    for i in 0..FRAMES {
        if flags[i] {
            continue;
        }
        let from = (0..FRAMES)
            .filter(|&j| flags[j])
            .min_by_key(|&j| i.abs_diff(j))
            .unwrap();
        let src_f = dir.join(format!("f{from:02}.jpg"));
        let dst_f = dir.join(format!("f{i:02}.jpg"));
        let _ = fs::copy(&src_f, &dst_f);
    }

    let pattern = dir.join("f%02d.jpg");
    let strip = dir.join(STRIP_FILE);
    let join_args = [
        "-y".to_string(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-framerate".into(),
        "1".into(),
        "-i".into(),
        pattern.to_string_lossy().to_string(),
        "-vf".into(),
        format!("tile={FRAMES}x1"),
        "-frames:v".into(),
        "1".into(),
        "-q:v".into(),
        "4".into(),
        strip.to_string_lossy().to_string(),
    ];
    let join = util::run_native_capture(&ffmpeg, &join_args, 60_000, gentle, None)
        .map_err(|e| e.to_string())?;
    if join.timed_out || join.exit_code != 0 || !strip.is_file() {
        let text = join.output.join(" ");
        let short: String = text.chars().take(300).collect();
        return Err(format!("ffmpeg exit {}: {short}", join.exit_code));
    }
    for i in 0..FRAMES {
        let _ = fs::remove_file(dir.join(format!("f{i:02}.jpg")));
    }
    let rounded: Vec<f64> = times.iter().map(|t| (t * 1000.0).round() / 1000.0).collect();
    let manifest = json!({ "count": FRAMES, "times": rounded });
    fs::write(dir.join(MANIFEST_FILE), manifest.to_string()).map_err(|e| e.to_string())?;
    fs::write(dir.join(clip_cache::DONE_MARKER), "ok").map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_workers_is_bounded() {
        assert_eq!(parallel_workers(true), 1);
        let normal = parallel_workers(false);
        assert!((2..=4).contains(&normal), "unexpected worker count {normal}");
    }
}
