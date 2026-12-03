// local file edits on clips: precise and fast trims, composed video/audio/layer/look/subtitle renders, screenshots, keyframe cache, and clipboard copy. both trim modes leave the source untouched by default; overwrite mode atomically replaces the source via a temp file + atomic replace so a crashed ffmpeg can never leave the original half-written
use crate::editor::audio_plan::{self, AudioRendering};
use crate::editor::frame;
use crate::editor::layer_plan::LayerPlan;
use crate::editor::video_plan::{self, SourceInfo, VideoPlan};
use crate::storage::file_util::{self};
use std::path::Path;


pub(super) fn speed_filter(video_speed: f64) -> String {
    format!("setpts=(PTS-STARTPTS)/{}", file_util::fmt_num(video_speed, 6))
}

// the filters the video of a plain or planned save goes through: its speed first, then whatever is drawn over it; None when there are none
pub(super) fn video_chain(video_speed: f64, video_tail: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if (video_speed - 1.0).abs() > 1e-6 {
        parts.push(speed_filter(video_speed));
    }
    if let Some(tail) = video_tail {
        parts.push(tail.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

// the audio part of a trim command that has no plan: a clip with one audio track is left to ffmpeg as before and a clip with several keeps them all; a video at another speed takes its audio along, which cannot be a stream copy
pub(crate) fn add_audio_args(
    argv: &mut Vec<String>,
    audio_count: usize,
    remove_audio: bool,
    video_speed: f64,
) {
    if remove_audio {
        argv.push("-an".into());
        return;
    }
    if audio_count > 1 {
        argv.extend(["-map".into(), "0:v:0".into(), "-map".into(), "0:a".into()]);
    }
    if audio_count > 0 && (video_speed - 1.0).abs() > 1e-6 {
        let tempo = audio_plan::tempo_chain(video_speed);
        let chain = tempo.strip_prefix(',').unwrap_or(&tempo).to_string();
        argv.extend([
            "-af".into(),
            chain,
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "160k".into(),
        ]);
        return;
    }
    argv.extend(["-c:a".into(), "copy".into()]);
}

// the audio part of a trim command that has a plan: the audio is cut together by the filter graph from a second read of the source, which is not seeked, so the plan can use any time of the source; the video comes from the first read, and when it plays at another speed its filter is part of the same graph
pub(crate) fn add_plan_args(
    argv: &mut Vec<String>,
    rendering: Option<&AudioRendering>,
    video_speed: f64,
    video_tail: Option<&str>,
) {
    let chain = video_chain(video_speed, video_tail);
    let Some(rendering) = rendering else {
        argv.extend(["-map".into(), "0:v:0".into()]);
        if let Some(c) = chain {
            argv.extend(["-vf".into(), c]);
        }
        argv.push("-an".into());
        return;
    };
    let graph = match &chain {
        Some(c) => format!("[0:v:0]{c}[vout];{}", rendering.graph),
        None => rendering.graph.clone(),
    };
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        if chain.is_some() {
            "[vout]".into()
        } else {
            "0:v:0".into()
        },
    ]);
    for map in &rendering.maps {
        argv.extend(["-map".into(), map.clone()]);
    }
    argv.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]);
    for (k, name) in rendering.names.iter().enumerate() {
        argv.extend([format!("-metadata:s:a:{k}"), format!("handler_name={name}")]);
    }
}

pub(crate) fn plan_reads(
    composed: bool,
    audio_count: usize,
    source_path: &Path,
    import_args: &[String],
) -> Vec<String> {
    let mut reads = Vec::new();
    if !composed && audio_count > 0 {
        reads.extend(["-i".into(), source_path.to_string_lossy().into_owned()]);
    }
    reads.extend(import_args.iter().cloned());
    reads
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_graph(
    look: Option<&str>,
    layers: Option<&LayerPlan>,
    first_layer_input: usize,
    width: i32,
    height: i32,
    subtitles: Option<&str>,
    frame_flt: Option<&str>,
    output: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let mut steps = Vec::new();
    let mut label = "[vout]".to_string();
    if let Some(f) = frame_flt {
        steps.push(format!("{label}{f}[vframe]"));
        label = "[vframe]".into();
    }
    if let Some(lk) = look {
        steps.push(format!("{label}{lk}[vlook]"));
        label = "[vlook]".into();
    }
    if let Some(ly) = layers {
        steps.push(ly.graph(first_layer_input, &label, "[vlayers]", width, height)?);
        label = "[vlayers]".into();
    }
    if let Some(sub) = subtitles {
        steps.push(format!("{label}{sub}[vfinal]"));
        label = "[vfinal]".into();
    }
    if let Some(out) = output {
        steps.push(format!("{label}{out}[vrender]"));
        label = "[vrender]".into();
    }
    let graph = if steps.is_empty() {
        None
    } else {
        Some(steps.join(";"))
    };
    Ok((graph, label))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn screenshot_args(
    plan: &VideoPlan,
    info: &SourceInfo,
    mut speed: f64,
    frame_time: f64,
    source_path: &Path,
    look: Option<&str>,
    layers: Option<&LayerPlan>,
    subtitles: Option<&str>,
    frame_flt: Option<&str>,
    aspect: &str,
) -> Result<Vec<String>, String> {
    let n = |x: f64| file_util::fmt_num(x, 6);
    let rate = info.frame_rate();
    let t = frame_time - plan.start;
    let mut argv: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    let mut inputs = 0usize;
    let video = if let Some(piece) = plan.piece_at(frame_time, speed) {
        speed = piece.rate(speed);
        let a = piece.at.max(plan.start);
        let src_a = piece.src_start + (a - piece.at) * speed;
        let k = (((frame_time - a) * rate + 1e-6).floor() - (0.5 * rate).ceil()).max(0.0);
        let seek_at = a + k / rate;
        let seek_src = src_a + (seek_at - a) * speed;
        let p_str = piece
            .path
            .as_deref()
            .unwrap_or(source_path)
            .to_string_lossy()
            .into_owned();
        argv.extend(["-ss".into(), n(seek_src), "-i".into(), p_str]);
        inputs = 1;
        let stretch = if (speed - 1.0).abs() > 1e-6 {
            format!("setpts=(PTS-STARTPTS)/{}", n(speed))
        } else {
            "setpts=PTS-STARTPTS".to_string()
        };
        let piece_look = match &piece.look {
            Some(lk) => format!(",{}", lk.filter(info.width, info.height)?),
            None => String::new(),
        };
        let fit_str = if piece.path.is_none() {
            String::new()
        } else {
            video_plan::fit(info)
        };
        format!(
            "[0:v:0]{stretch}{fit_str}{piece_look},fps={},setsar=1,format=yuv420p,setpts=PTS+{}/TB[vout]",
            info.fps,
            n(seek_at - plan.start)
        )
    } else {
        format!(
            "color=c=black:s={}x{}:r={}:d={},setsar=1,format=yuv420p,setpts=PTS+{}/TB[vout]",
            info.width,
            info.height,
            info.fps,
            n(2.0 / rate),
            n(t)
        )
    };
    let shown_owned = layers.map(|l| l.at_frame(t)).filter(|l| l.count() > 0);
    if let Some(ref shown) = shown_owned {
        argv.extend(shown.inputs());
    }
    let (sw, sh) = if frame_flt.is_some() {
        frame::size(aspect, info.width, info.height)?
    } else {
        (info.width, info.height)
    };
    let (finish, label) = finish_graph(
        look,
        shown_owned.as_ref(),
        inputs,
        sw,
        sh,
        subtitles,
        frame_flt,
        None,
    )?;
    let mut graph = video;
    if let Some(fin) = finish {
        graph.push(';');
        graph.push_str(&fin);
    }
    graph.push(';');
    graph.push_str(&format!(
        "{label}trim=start={}[shot]",
        n((t - 0.5 / rate).max(0.0))
    ));
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        "[shot]".into(),
        "-an".into(),
    ]);
    Ok(argv)
}

pub(super) fn add_composed_args(
    argv: &mut Vec<String>,
    mut video_graph: String,
    rendering: Option<&AudioRendering>,
    finish: Option<&str>,
    final_label: &str,
) {
    if let Some(fin) = finish {
        video_graph.push(';');
        video_graph.push_str(fin);
    }
    let graph = match rendering {
        Some(r) => format!("{video_graph};{}", r.graph),
        None => video_graph,
    };
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        final_label.to_string(),
    ]);
    let Some(rendering) = rendering else {
        argv.push("-an".into());
        return;
    };
    for map in &rendering.maps {
        argv.extend(["-map".into(), map.clone()]);
    }
    argv.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]);
    for (k, name) in rendering.names.iter().enumerate() {
        argv.extend([format!("-metadata:s:a:{k}"), format!("handler_name={name}")]);
    }
}

