// what the editor lays over the video: other clips of the folder, and pictures or gifs (shapes and stickers the page drew among them), each for a stretch of the saved clip, placed by its centre and its width as shares of the frame
use crate::editor::limits;
use crate::editor::media_imports;
use crate::editor::video_imports;
use crate::editor::video_look::VideoLook;
use crate::locales;
use crate::storage::file_util;
use serde_json::{Map, Value};
use std::path::PathBuf;

#[derive(Clone, Debug)]
struct Layer {
    path: PathBuf,
    clip: bool,
    gif: bool,
    at: f64,
    end: f64,
    src: f64,
    x: f64,
    y: f64,
    w: f64,
    opacity: f64,
    rotate: f64,
    speed: f64,
    look: Option<VideoLook>,
    aspect: f64,
}

#[derive(Clone, Debug, Default)]
pub struct LayerPlan {
    layers: Vec<Layer>,
}

fn n(v: f64) -> String {
    file_util::fmt_num(v, 6)
}

fn num(parent: &Map<String, Value>, key: &str, min: f64, max: f64) -> Result<f64, String> {
    let Some(t) = parent.get(key) else {
        return Err(format!("{key} is missing"));
    };
    let Some(v) = t.as_f64() else {
        return Err(format!("{key} is missing"));
    };
    if v.is_nan() || v < min || v > max {
        return Err(format!("{key} is out of range"));
    }
    Ok(v)
}

// the footage of a clip layer that falls inside a span of the render, with where its source starts there
pub struct ClipSpan {
    pub path: PathBuf,
    pub at: f64,
    pub end: f64,
    pub src: f64,
    pub speed: f64,
}

impl LayerPlan {
    pub fn clip_spans(&self, start: f64, end: f64, single_frame: bool) -> Vec<ClipSpan> {
        let mut out = Vec::new();
        for layer in &self.layers {
            if !layer.clip || layer.opacity <= 0.0 || (single_frame && (start < layer.at || start >= layer.end)) {
                continue;
            }
            let left = start.max(layer.at);
            let right = end.min(layer.end);
            if right > left {
                out.push(ClipSpan { path: layer.path.clone(), at: left, end: right, src: layer.src + (left - layer.at) * layer.speed, speed: layer.speed });
            }
        }
        out
    }

    pub fn count(&self) -> usize {
        self.layers.len()
    }

    pub fn parse(token: &Value, length: f64) -> Result<Self, String> {
        let Some(list) = token.as_array() else {
            return Err(locales::message("editor.badLayerError", &[("error", "the list is empty".into())]));
        };
        if list.is_empty() {
            return Err(locales::message("editor.badLayerError", &[("error", "the list is empty".into())]));
        }
        if list.len() > limits::LAYERS_MAX {
            return Err(locales::message("editor.badLayerError", &[("error", "there are too many".into())]));
        }
        let mut plan = Self::default();
        for item in list {
            let Some(o) = item.as_object() else {
                return Err(locales::message("editor.badLayerError", &[("error", "one is not readable".into())]));
            };
            let kind = o.get("kind").and_then(Value::as_str).unwrap_or("");
            let reference = o.get("ref").and_then(Value::as_str).unwrap_or("");
            let parse_fields = || -> Result<Layer, String> {
                let at = num(o, "at", 0.0, length)?;
                let end = num(o, "end", 0.0, length + 0.01)?;
                let src = num(o, "src", 0.0, 86400.0)?;
                let x = num(o, "x", limits::LAYER_POS_MIN, limits::LAYER_POS_MAX)?;
                let y = num(o, "y", limits::LAYER_POS_MIN, limits::LAYER_POS_MAX)?;
                let w = num(o, "w", limits::LAYER_WIDTH_MIN, limits::LAYER_WIDTH_MAX)?;
                let opacity = num(o, "opacity", 0.0, 1.0)?;
                let rotate = num(o, "rotate", -180.0, 180.0)?;
                if end - at < 0.04 {
                    return Err("one is too short".into());
                }
                let mut look = None;
                let mut aspect = 0.0;
                if let Some(lk) = o.get("look")
                    && !lk.is_null()
                {
                    look = Some(VideoLook::parse(lk)?);
                    aspect = num(o, "aspect", 0.01, 100.0)?;
                }
                Ok(Layer {
                    path: PathBuf::new(),
                    clip: kind == "clip",
                    gif: false,
                    at, end, src, x, y, w, opacity, rotate, speed: 1.0, look, aspect,
                })
            };
            let mut layer = match parse_fields() {
                Ok(l) => l,
                Err(e) => return Err(locales::message("editor.badLayerError", &[("error", e)])),
            };
            if kind == "clip" {
                let Some(clip) = video_imports::resolve_editor_source(reference).filter(|c| c.full.is_file()) else {
                    let msg = if video_imports::is_ref(reference) {
                        locales::message("editor.addedVideoMoved", &[])
                    } else {
                        locales::message("editor.addedClipNotInFolder", &[])
                    };
                    return Err(msg);
                };
                if let Some(sp) = o.get("speed")
                    && !sp.is_null()
                {
                    layer.speed = match num(o, "speed", limits::VIDEO_SPEED_MIN, limits::VIDEO_SPEED_MAX) {
                        Ok(v) => v,
                        Err(e) => return Err(locales::message("editor.badLayerError", &[("error", e)])),
                    };
                }
                layer.path = clip.full;
            } else if kind == "media" {
                let Some(media) = media_imports::path_for(reference) else {
                    return Err(locales::message("editor.addedMediaNotAvailable", &[]));
                };
                layer.gif = media_imports::is_gif(&media);
                layer.path = media;
            } else {
                return Err(locales::message(
                    "editor.badLayerError",
                    &[("error", "one is of an unknown kind".into())],
                ));
            }
            plan.layers.push(layer);
        }
        Ok(plan)
    }

    pub fn at_frame(&self, t: f64) -> Self {
        let mut plan = Self::default();
        for l in &self.layers {
            if t < l.at || t >= l.end {
                continue;
            }
            let skip = if l.gif { 0.0 } else { (t - l.at - 0.5).max(0.0) };
            plan.layers.push(Layer {
                path: l.path.clone(),
                clip: l.clip,
                gif: l.gif,
                at: l.at + skip,
                end: l.end,
                src: if l.clip { l.src + skip * l.speed } else { l.src },
                speed: l.speed,
                x: l.x,
                y: l.y,
                w: l.w,
                opacity: l.opacity,
                rotate: l.rotate,
                look: l.look.clone(),
                aspect: l.aspect,
            });
        }
        plan
    }

    pub fn inputs(&self) -> Vec<String> {
        let mut argv = Vec::new();
        for l in &self.layers {
            let p = l.path.to_string_lossy().into_owned();
            let dur = n(l.end - l.at);
            if l.clip {
                argv.extend([
                    "-ss".into(), n(l.src),
                    "-t".into(), n((l.end - l.at) * l.speed),
                    "-i".into(), p,
                ]);
            } else if l.gif {
                argv.extend([
                    "-stream_loop".into(), "-1".into(),
                    "-ignore_loop".into(), "1".into(),
                    "-t".into(), n(l.end - l.at + l.src),
                    "-i".into(), p,
                ]);
            } else {
                argv.extend([
                    "-loop".into(), "1".into(),
                    "-framerate".into(), "30".into(),
                    "-t".into(), dur,
                    "-i".into(), p,
                ]);
            }
        }
        argv
    }

    pub fn graph(
        &self,
        first: usize,
        input: &str,
        output: &str,
        width: i32,
        height: i32,
    ) -> Result<String, String> {
        let _ = height;
        let mut parts = Vec::new();
        let mut current = input.to_string();
        for (i, l) in self.layers.iter().enumerate() {
            let pw = (((l.w * width as f64 / 2.0).round_ties_even() as i32) * 2).max(2);
            // a gif starting partway in decodes from the start and its earlier frames are dropped, since a looping gif cannot be seeked into
            let cut = if l.gif && l.src > 0.0 {
                format!("trim=start={},", n(l.src))
            } else {
                String::new()
            };
            let look = match &l.look {
                Some(lk) => {
                    let ph = (((pw as f64 * l.aspect / 2.0).round_ties_even() as i32) * 2).max(2);
                    format!(",{}", lk.filter(pw, ph)?)
                }
                None => String::new(),
            };
            let pts = if l.speed == 1.0 {
                "PTS-STARTPTS".to_string()
            } else {
                format!("(PTS-STARTPTS)/{}", n(l.speed))
            };
            let mut chain = format!(
                "[{}:v]{cut}setpts={pts}+{}/TB,scale={pw}:-2{look},format=rgba",
                first + i,
                n(l.at)
            );
            if l.opacity < 1.0 {
                chain.push_str(&format!(",colorchannelmixer=aa={}", n(l.opacity)));
            }
            // turned clockwise about its centre like the preview turns it, on a canvas grown to hold it with clear corners, so laying it on by its centre keeps it in place
            if l.rotate != 0.0 {
                let a = format!("{}*PI/180", n(l.rotate));
                chain.push_str(&format!(",rotate={a}:ow=rotw({a}):oh=roth({a}):c=none"));
            }
            parts.push(format!("{chain}[ly{i}]"));
            let next = if i == self.layers.len() - 1 {
                output.to_string()
            } else {
                format!("[lo{i}]")
            };
            parts.push(format!(
                "{current}[ly{i}]overlay=x='{}*main_w-overlay_w/2':y='{}*main_h-overlay_h/2':enable='between(t,{},{})':eof_action=pass:format=auto{next}",
                n(l.x),
                n(l.y),
                n(l.at),
                n(l.end)
            ));
            current = next;
        }
        Ok(parts.join(";"))
    }
}
