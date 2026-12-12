// obs sometimes muxes hevc under the hev1 sample entry instead of hvc1, which ios and avfoundation (and so the iphone app of discord) will not decode; the fix is a lossless retag of the container, never a re-encode
use crate::clips::{clip_files, mp4_tracks, util};
use crate::games;
use crate::log;
use crate::settings::schema;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::Path;

// mp4 and mov are the containers with sample entries; matroska names the codec another way and has nothing to retag
fn is_retag_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mov"))
}

pub fn enabled() -> bool {
    schema::read_settings()
        .get("hevcFixEnabled")
        .and_then(Value::as_bool)
        == Some(true)
}

// true when the first video track is hevc under the hev1 name; read from the header of the file, so no tool runs for a clip that needs nothing
pub fn needs_fix(path: &Path) -> bool {
    if !is_retag_ext(path) {
        return false;
    }
    let Some(tracks) = mp4_tracks::read_file(path) else {
        return false;
    };
    tracks
        .into_iter()
        .find(|t| t.video)
        .is_some_and(|v| v.sample_entry == "hev1")
}

pub fn needs_fix_checked(path: &Path) -> io::Result<bool> {
    if !is_retag_ext(path) {
        return Ok(false);
    }
    let Some(tracks) = mp4_tracks::read_file_checked(path)? else {
        return Ok(false);
    };
    Ok(tracks
        .into_iter()
        .find(|t| t.video)
        .is_some_and(|v| v.sample_entry == "hev1"))
}

// remuxes the clip with the video tagged hvc1 and puts the copy in its place; false when the clip stays as it was
pub fn fix(path: &Path) -> bool {
    // only the copy replaykit installed and verified, never one found in the clip folder or on the path
    let Some(ffmpeg) = util::bundled_ffmpeg() else {
        return false;
    };
    if crate::editor::job_coordinator::is_path_busy(path) {
        return false;
    }
    let Ok(orig) = clip_files::OriginalFileSnapshot::from_path(path) else {
        return false;
    };
    if util::is_reparse_point(path) {
        return false;
    }
    // beside the clip, so the replace is one rename on the same volume, and under a name the library never lists
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let temp = clip_files::finalize_temp_path(dir, ".rkpart");
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");

    let ready = (|| -> bool {
        // guard against concurrent replacements while probing and remuxing, then drop before replace_keeping_dates
        let _reader = clip_files::read_source_guard(path);
        if crate::editor::job_coordinator::is_path_busy(path) {
            return false;
        }
        let Some(tracks) = mp4_tracks::read_file(path) else {
            return false;
        };
        let format = if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mov"))
        {
            "mov"
        } else {
            "mp4"
        };
        // a recording of many gigabytes takes longer to copy than a clip, so the time allowed grows with the file
        let allowed_ms = (orig.length / 20_000).clamp(120_000, i32::MAX as u64);
        let path_str = path.to_string_lossy().to_string();
        let temp_str = temp.to_string_lossy().to_string();
        let args = [
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-copyts",
            "-i",
            &path_str,
            "-map",
            "0",
            "-c",
            "copy",
            "-tag:v:0",
            "hvc1",
            "-movflags",
            "+faststart",
            "-f",
            format,
            &temp_str,
        ];
        let run = match util::run_native_capture(&ffmpeg, &args, allowed_ms, true, None) {
            Ok(r) if r.timed_out => {
                log::write(&format!("HEVC tag fix: {fname} was left as it was: timed out"));
                return false;
            }
            Ok(r) => r,
            Err(e) => {
                log::write(&format!("HEVC tag fix: {fname} was left as it was: {e}"));
                return false;
            }
        };
        let result = if run.exit_code == 0 {
            mp4_tracks::read_file(&temp)
        } else {
            None
        };
        // every track came across, the audio kept its names and the video now carries the hvc1 name
        let verified = result.as_ref().is_some_and(|res| {
            if res.len() != tracks.len() {
                return false;
            }
            let old_audio: Vec<&str> = tracks
                .iter()
                .filter(|t| t.audio)
                .map(|t| t.handler_name.as_str())
                .collect();
            let new_audio: Vec<&str> = res
                .iter()
                .filter(|t| t.audio)
                .map(|t| t.handler_name.as_str())
                .collect();
            if old_audio != new_audio {
                return false;
            }
            res.iter()
                .find(|t| t.video)
                .is_some_and(|v| v.sample_entry == "hvc1")
        });
        if !verified {
            log::write(&format!(
                "HEVC tag fix: the remux of {fname} could not be verified, the clip was left as it was"
            ));
            return false;
        }
        let norm = mp4_tracks::normalize_audio(&temp);
        !(norm == mp4_tracks::Fix::Busy || norm == mp4_tracks::Fix::Failed)
    })();

    let ok = if ready {
        match clip_files::replace_keeping_dates(path, &temp, &orig, None) {
            Ok(true) => {
                log::write(&format!("HEVC tag fix: hev1 -> hvc1 for {fname}"));
                games::refreshed_retag(path, orig.length, orig.mtime_ticks, orig.ctime_ticks);
                true
            }
            Ok(false) => false,
            Err(e) => {
                log::write(&format!("HEVC tag fix: {fname} was left as it was: {e}"));
                false
            }
        }
    } else {
        false
    };

    if temp.exists()
        && let Err(e) = fs::remove_file(&temp)
    {
        log::write(&format!("HEVC tag fix scratch cleanup: {e}"));
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clips::mp4_tracks::{make_box, make_trak};

    fn write_synthetic(ext: &str, video_fourcc: &[u8; 4]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rk_hevc_test_{}.{ext}",
            uuid::Uuid::new_v4().simple()
        ));
        let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0");
        let v = make_trak(1, b"vide", "", 3, 0, 90000, video_fourcc, 0);
        let moov = make_box(b"moov", &v);
        let mut data = Vec::new();
        data.extend_from_slice(&ftyp);
        data.extend_from_slice(&moov);
        fs::write(&path, &data).unwrap();
        path
    }

    #[test]
    fn detects_hev1_and_ignores_hvc1_and_mkv() {
        let hev1_mp4 = write_synthetic("mp4", b"hev1");
        let hvc1_mp4 = write_synthetic("mp4", b"hvc1");
        let avc1_mov = write_synthetic("mov", b"avc1");
        let hev1_mov = write_synthetic("mov", b"hev1");
        let hev1_mkv = write_synthetic("mkv", b"hev1");

        assert!(needs_fix(&hev1_mp4));
        assert!(!needs_fix(&hvc1_mp4));
        assert!(!needs_fix(&avc1_mov));
        assert!(needs_fix(&hev1_mov));
        assert!(!needs_fix(&hev1_mkv));

        for p in [hev1_mp4, hvc1_mp4, avc1_mov, hev1_mov, hev1_mkv] {
            let _ = fs::remove_file(p);
        }
    }
}
