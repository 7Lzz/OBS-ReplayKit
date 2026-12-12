// drops the silent Discord audio track from saved MP4s when Discord was closed at save time
use crate::clips::{clip_audio_tracks, clip_files, mp4_tracks, util};
use crate::games;
use crate::log;
use crate::shared_values::DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS;
use crate::win32;
use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

const DISCORD_TRACK: usize = 2;
pub const OBS_AUDIO_HANDLER: &str = "OBS Audio Handler";

pub fn discord_closed() -> bool {
    let procs = win32::list_processes();
    if procs.is_empty() {
        log::write("Discord process state unavailable");
        return false;
    }
    !procs.iter().any(|p| {
        DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS
            .iter()
            .any(|d| p.exe_name.eq_ignore_ascii_case(d))
    })
}

pub fn finish_obs_file(path: &Path, discord_closed_at_save: bool) {
    if !discord_closed_at_save || !path.is_absolute() {
        return;
    }
    if !path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let bytes = meta.len();
    let written = util::meta_mtime_ticks(&meta);
    let created = util::meta_ctime_ticks(&meta);
    let Some(ffmpeg) = util::bundled_ffmpeg() else {
        return;
    };
    if remove_silent_discord(path, &ffmpeg, true) {
        games::refreshed_retag(path, bytes, written, created);
    }
}

pub fn remove_silent_discord(path: &Path, ffmpeg: &Path, discord_closed_at_save: bool) -> bool {
    if !discord_closed_at_save
        || !ffmpeg.is_file()
        || crate::editor::job_coordinator::is_path_busy(path)
    {
        return false;
    }
    let Ok(orig) = clip_files::OriginalFileSnapshot::from_path(path) else {
        return false;
    };
    if util::is_reparse_point(path) {
        return false;
    }

    let mut temp_path: Option<std::path::PathBuf> = None;
    let ready = (|| -> bool {
        // guard against concurrent file replacements while probing and remuxing, and release before replace_keeping_dates
        let _reader = clip_files::read_source_guard(path);
        if crate::editor::job_coordinator::is_path_busy(path) {
            return false;
        }
        // hold a read-shared handle across inspection and stream copy so no writer can modify the file in place
        let Ok(mut source) = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(path)
        else {
            return false;
        };
        let Some(tracks) = mp4_tracks::read(&mut source) else {
            return false;
        };
        let audio: Vec<&mp4_tracks::Track> = tracks.iter().filter(|t| t.audio).collect();
        if audio.len() != clip_audio_tracks::AUDIO_TRACK_LABELS.len()
            || !tracks.iter().any(|t| t.video)
        {
            return false;
        }
        for (i, t) in audio.iter().enumerate() {
            let name = t.handler_name.as_str();
            if name != OBS_AUDIO_HANDLER && name != clip_audio_tracks::audio_track_label(i) {
                return false;
            }
        }
        let stream = format!("0:a:{DISCORD_TRACK}");
        if !is_silent(path, ffmpeg, &stream) {
            return false;
        }

        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let temp = clip_files::finalize_temp_path(dir, ".rkpart");
        temp_path = Some(temp.clone());

        let mut args: Vec<String> = vec![
            "-nostdin".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-xerror".into(),
            "-copyts".into(),
            "-i".into(),
            path.to_string_lossy().to_string(),
            "-map".into(),
            "0".into(),
            "-map".into(),
            format!("-{stream}"),
            "-c".into(),
            "copy".into(),
        ];
        if tracks
            .iter()
            .find(|t| t.video)
            .is_some_and(|v| v.sample_entry == "hvc1")
        {
            args.push("-tag:v:0".into());
            args.push("hvc1".into());
        }
        let labels: Vec<&str> = clip_audio_tracks::AUDIO_TRACK_LABELS
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != DISCORD_TRACK)
            .map(|(_, &l)| l)
            .collect();
        for (i, label) in labels.iter().enumerate() {
            args.push(format!("-metadata:s:a:{i}"));
            args.push(format!("handler_name={label}"));
        }
        args.push("-movflags".into());
        args.push("+faststart".into());
        args.push("-f".into());
        args.push("mp4".into());
        args.push(temp.to_string_lossy().to_string());

        let remux = match util::run_native_capture(ffmpeg, &args, 120_000, false, None) {
            Ok(r) if !r.timed_out && r.exit_code == 0 => r,
            Ok(r) if r.timed_out => {
                log::write("Silent Discord track kept: TimeoutException");
                return false;
            }
            Ok(_) => {
                log::write("Silent Discord track kept: the MP4 stream copy could not be verified.");
                return false;
            }
            Err(e) => {
                log::write(&format!("Silent Discord track kept: {e}"));
                return false;
            }
        };
        let _ = remux;
        let result = mp4_tracks::read_file(&temp);
        let verified = result.as_ref().is_some_and(|res| {
            if res.len() != tracks.len() - 1 {
                return false;
            }
            let got_audio: Vec<&str> = res
                .iter()
                .filter(|t| t.audio)
                .map(|t| t.handler_name.as_str())
                .collect();
            let got_video: Vec<&str> = res
                .iter()
                .filter(|t| t.video)
                .map(|t| t.sample_entry.as_str())
                .collect();
            let orig_video: Vec<&str> = tracks
                .iter()
                .filter(|t| t.video)
                .map(|t| t.sample_entry.as_str())
                .collect();
            got_audio == labels && got_video == orig_video
        });
        if !verified {
            log::write("Silent Discord track kept: the MP4 stream copy could not be verified.");
            return false;
        }
        let norm = mp4_tracks::normalize_audio(&temp);
        !(norm == mp4_tracks::Fix::Busy || norm == mp4_tracks::Fix::Failed)
    })();

    let ok = if ready && let Some(ref temp) = temp_path {
        match clip_files::replace_keeping_dates(path, temp, &orig, Some(&discord_closed)) {
            Ok(v) => v,
            Err(e) => {
                log::write(&format!("Silent Discord track kept: {e}"));
                false
            }
        }
    } else {
        false
    };

    if let Some(ref temp) = temp_path
        && temp.exists()
        && let Err(e) = fs::remove_file(temp)
    {
        log::write(&format!("Clip audio scratch cleanup: {e}"));
    }
    ok
}

fn is_silent(path: &Path, ffmpeg: &Path, stream: &str) -> bool {
    let path_str = path.to_string_lossy().to_string();
    let args = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "info",
        "-nostats",
        "-xerror",
        "-i",
        &path_str,
        "-map",
        stream,
        "-af",
        "astats=measure_perchannel=none:measure_overall=Peak_level+Number_of_samples+Number_of_NaNs+Number_of_Infs",
        "-c:a",
        "pcm_f32le",
        "-f",
        "null",
        "NUL",
    ];
    let Ok(scan) = util::run_native_capture(ffmpeg, &args, 120_000, false, None) else {
        return false;
    };
    if scan.timed_out || scan.exit_code != 0 {
        return false;
    }
    let stats: Vec<String> = scan
        .output
        .iter()
        .filter(|l| l.starts_with("[Parsed_astats_"))
        .filter_map(|l| l.find(']').map(|idx| l[idx + 1..].trim().to_string()))
        .collect();
    stats.iter().any(|s| s == "Peak level dB: -inf")
        && read_stat(&stats, "Number of samples: ") > 0.0
        && read_stat(&stats, "Number of NaNs: ") == 0.0
        && read_stat(&stats, "Number of Infs: ") == 0.0
}

fn read_stat(stats: &[String], name: &str) -> f64 {
    stats
        .iter()
        .find_map(|s| s.strip_prefix(name))
        .and_then(|rest| rest.trim().parse::<f64>().ok())
        .unwrap_or(f64::NAN)
}
