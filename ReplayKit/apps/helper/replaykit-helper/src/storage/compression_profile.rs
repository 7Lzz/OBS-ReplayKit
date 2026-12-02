// resource limits, encoder ffmpeg arguments, and target-size bitrate math for local and upload compression
use crate::locales;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resources {
    pub workers: i32,
    pub decoder_threads: i32,
    pub frame_threads: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetBitrates {
    pub target_bytes: i64,
    pub total_kbps: i32,
    pub audio_kbps: i32,
    pub video_kbps: i32,
}

pub fn limits_for(processors: i32, available_memory: i64, hevc: bool) -> Resources {
    let count = processors.clamp(1, 1024);
    let mut workers = if hevc {
        count - (count / 4).max(1)
    } else {
        count / 2
    };
    workers = workers.clamp(1, 16);
    let mut frames = 0;
    if available_memory <= 0 {
        workers = workers.min((count / 2).max(1));
        frames = 2;
    } else if available_memory < 2 * 1024 * 1024 * 1024_i64 {
        workers = workers.min(2);
        frames = 1;
    } else if available_memory < 4 * 1024 * 1024 * 1024_i64 {
        workers = workers.min(4);
        frames = 2;
    }
    if count <= 2 {
        frames = 1;
    }
    Resources {
        workers,
        decoder_threads: workers.clamp(1, 4),
        frame_threads: frames,
    }
}

pub fn limits(hevc: bool) -> Resources {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let available = if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
        mem.ullAvailPhys.min(i64::MAX as u64) as i64
    } else {
        0
    };
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4);
    limits_for(cpus, available, hevc)
}

pub fn is_software(encoder: &str) -> bool {
    encoder == "libx264" || encoder == "libx265"
}

pub fn arguments(encoder: &str, mode: &str, workers: i32, frame_threads: i32) -> Result<Vec<String>, String> {
    let s = |v: &str| v.to_string();
    match encoder {
        "hevc_nvenc" => Ok(vec![
            s("-c:v"), s(encoder), s("-preset"), s("p4"), s("-tune"), s("hq"),
            s("-rc"), s("constqp"), s("-qp"), s("28"), s("-bf"), s("2"),
            s("-spatial-aq"), s("1"), s("-rc-lookahead"), s("16"),
            s("-multipass"), s("disabled"), s("-profile:v"), s("main"),
            s("-tag:v"), s("hvc1"), s("-pix_fmt"), s("yuv420p"),
        ]),
        "h264_nvenc" => Ok(vec![
            s("-c:v"), s(encoder), s("-preset"), s("p4"), s("-tune"), s("hq"),
            s("-rc"), s("constqp"), s("-qp"), s("28"), s("-bf"), s("2"),
            s("-spatial-aq"), s("1"), s("-rc-lookahead"), s("16"),
            s("-multipass"), s("disabled"), s("-profile:v"), s("high"),
            s("-pix_fmt"), s("yuv420p"),
        ]),
        "hevc_amf" => Ok(vec![
            s("-c:v"), s(encoder), s("-usage"), s("transcoding"), s("-quality"), s("quality"),
            s("-rc"), s("cqp"), s("-qp_i"), s("28"), s("-qp_p"), s("28"),
            s("-profile:v"), s("main"), s("-tag:v"), s("hvc1"),
        ]),
        "h264_amf" => Ok(vec![
            s("-c:v"), s(encoder), s("-usage"), s("transcoding"), s("-quality"), s("quality"),
            s("-rc"), s("cqp"), s("-qp_i"), s("28"), s("-qp_p"), s("28"), s("-qp_b"), s("28"),
            s("-profile:v"), s("high"),
        ]),
        "hevc_qsv" => Ok(vec![
            s("-c:v"), s(encoder), s("-preset"), s("medium"), s("-global_quality"), s("26"),
            s("-profile:v"), s("main"), s("-tag:v"), s("hvc1"),
        ]),
        "h264_qsv" => Ok(vec![
            s("-c:v"), s(encoder), s("-preset"), s("medium"), s("-global_quality"), s("25"),
            s("-look_ahead"), s("0"), s("-profile:v"), s("high"),
        ]),
        "libx265" => Ok(vec![
            s("-c:v"), s(encoder), s("-preset"), s("medium"), s("-crf"), s("25"),
            s("-tag:v"), s("hvc1"), s("-x265-params"),
            format!("pools={}:frame-threads={}:info=0:log-level=error", workers.max(1), frame_threads.max(0)),
        ]),
        "libx264" => Ok(vec![
            s("-c:v"), s(encoder),
            s("-preset"), s(if mode == "fast" { "veryfast" } else { "medium" }),
            s("-crf"), s(if mode == "fast" { "23" } else { "21" }),
            s("-threads"), workers.max(1).to_string(),
        ]),
        _ => Err(locales::message("storage.noCompatibleCompressionEncoderIsAvailable2", &[])),
    }
}

// target bitrate computation for two-pass size-capped upload compression
pub fn compute_target_bitrates(cap_bytes: i64, duration_sec: f64) -> Result<TargetBitrates, String> {
    if !duration_sec.is_finite() || duration_sec < 1.0 {
        return Err(locales::message("storage.couldNotReadVideoDurationFor", &[]));
    }
    let target_bytes = (cap_bytes as f64 * 0.88).floor() as i64;
    if target_bytes < 5 * 1024 * 1024 {
        return Err(locales::message("storage.uploadSizeLimitIsTooSmall", &[]));
    }
    let total_kbps = ((target_bytes as f64 * 8.0 / duration_sec) / 1000.0).floor() as i32;
    let audio_kbps = if total_kbps < 400 {
        48
    } else if total_kbps < 900 {
        64
    } else {
        96
    };
    let video_kbps = total_kbps - audio_kbps;
    if video_kbps < 120 {
        let cap_mb = cap_bytes / 1024 / 1024;
        return Err(locales::message(
            "storage.clipIsTooLongToCompress",
            &[("size", cap_mb.to_string())],
        ));
    }
    Ok(TargetBitrates {
        target_bytes,
        total_kbps,
        audio_kbps,
        video_kbps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_scale_with_cores_and_memory() {
        let high = limits_for(16, 16 * 1024 * 1024 * 1024, true);
        assert_eq!(high.workers, 12);
        assert_eq!(high.decoder_threads, 4);
        assert_eq!(high.frame_threads, 0);

        let low_mem = limits_for(16, 1024 * 1024 * 1024, true);
        assert_eq!(low_mem.workers, 2);
        assert_eq!(low_mem.decoder_threads, 2);
        assert_eq!(low_mem.frame_threads, 1);

        let dual_core = limits_for(2, 8 * 1024 * 1024 * 1024, false);
        assert_eq!(dual_core.workers, 1);
        assert_eq!(dual_core.frame_threads, 1);
    }

    #[test]
    fn encoder_args_match_csharp() {
        let nv = arguments("hevc_nvenc", "fast", 2, 0).unwrap();
        assert!(nv.contains(&"-tag:v".to_string()));
        assert!(nv.contains(&"hvc1".to_string()));
        let x265 = arguments("libx265", "smaller", 6, 2).unwrap();
        assert_eq!(x265.last().unwrap(), "pools=6:frame-threads=2:info=0:log-level=error");
        let x264_fast = arguments("libx264", "fast", 4, 0).unwrap();
        assert_eq!(x264_fast, vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-threads", "4"]);
        assert!(arguments("av1_nvenc", "fast", 2, 0).is_err());
    }

    #[test]
    fn target_bitrate_math_tiers_and_guards() {
        // 250 MiB cap, 60s clip -> target 220 MiB -> ~30756 kbps -> audio 96, video 30660
        let b = compute_target_bitrates(250 * 1024 * 1024, 60.0).unwrap();
        assert_eq!(b.audio_kbps, 96);
        assert_eq!(b.video_kbps, b.total_kbps - 96);
        assert!(b.video_kbps > 30_000);

        // 10 MiB cap, 100s clip -> target ~8.8 MiB -> ~738 kbps -> audio 64
        let mid = compute_target_bitrates(10 * 1024 * 1024, 100.0).unwrap();
        assert_eq!(mid.audio_kbps, 64);
        assert_eq!(mid.video_kbps, mid.total_kbps - 64);

        // 10 MiB cap, 300s clip -> ~246 kbps -> audio 48, video 198
        let low = compute_target_bitrates(10 * 1024 * 1024, 300.0).unwrap();
        assert_eq!(low.audio_kbps, 48);
        assert_eq!(low.video_kbps, low.total_kbps - 48);

        // tiny cap rejected
        assert!(compute_target_bitrates(4 * 1024 * 1024, 30.0).is_err());
        // ultra-long clip falling below 120 kbps video rejected
        assert!(compute_target_bitrates(10 * 1024 * 1024, 1000.0).is_err());
    }
}
