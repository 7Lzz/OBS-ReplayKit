// the colour settings, filter and effects of the editor, burned into the saved copy. the page sends the numbers its shader draws the preview with (_editor-fx.html works them out from the filters and effects it defines), and this writes the same steps as ffmpeg filters in the same order on 8 bit rgb frames, so the saved copy looks like the preview; every number is checked against its range and anything missing or out of range stops the save
use crate::locales;
use crate::storage::file_util;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicI32, Ordering};

use replaykit_shared::schema_data::{EDITOR_COLOR_LUMA as LUMA, EDITOR_COLOR_SEPIA as SEPIA};
static LAST_TAG: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Debug)]
pub struct VideoLook {
    hue: [f64; 9],
    sat: [f64; 9],
    gain: [f64; 3],
    vib: f64,
    gamma: f64,
    bright: f64,
    contrast: f64,
    looked: bool,
    look_m: [f64; 9],
    look_mo: [f64; 3],
    look_off: [f64; 3],
    look_gamma: f64,
    look_contrast: f64,
    zoom: f64,
    lens: f64,
    blur: f64,
    motion: f64,
    zblur: f64,
    tilt: f64,
    glow: f64,
    glow_s: f64,
    bloom_t: f64,
    bloom_s: f64,
    pixel: f64,
    shift: f64,
    sharp: f64,
    sepia: f64,
    invert: f64,
    solar: f64,
    vignette: f64,
    scan_p: f64,
    scan_a: f64,
    flip: bool,
    reflect: bool,
    emboss: bool,
    sketch: bool,
    edges: bool,
    thermal: bool,
    poster: i32,
    noise: i32,
}

fn n(v: f64) -> String {
    file_util::fmt_num(v, 6)
}

// whole pixels the way the page works them out: half rounds up
fn px(v: f64, k: f64) -> i32 {
    (v * k + 0.5).floor() as i32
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

fn flag(parent: &Map<String, Value>, key: &str) -> Result<bool, String> {
    let v = num(parent, key, 0.0, 1.0)?;
    if v != 0.0 && v != 1.0 {
        return Err(format!("{key} is out of range"));
    }
    Ok(v == 1.0)
}

fn list_n<const N: usize>(parent: &Map<String, Value>, key: &str, min: f64, max: f64) -> Result<[f64; N], String> {
    let Some(arr) = parent.get(key).and_then(Value::as_array) else {
        return Err(format!("{key} is missing"));
    };
    if arr.len() != N {
        return Err(format!("{key} is missing"));
    }
    let mut out = [0.0; N];
    for (i, tok) in arr.iter().enumerate() {
        let Some(v) = tok.as_f64() else {
            return Err(format!("{key} is missing"));
        };
        if v.is_nan() || v < min || v > max {
            return Err(format!("{key} is out of range"));
        }
        out[i] = v;
    }
    Ok(out)
}

fn plain(m: &[f64; 9]) -> bool {
    m.iter()
        .enumerate()
        .all(|(i, &v)| (v - if i % 4 == 0 { 1.0 } else { 0.0 }).abs() < 1e-4)
}

fn mixer(m: &[f64; 9]) -> String {
    const NAMES: [&str; 9] = ["rr", "rg", "rb", "gr", "gg", "gb", "br", "bg", "bb"];
    let parts: Vec<String> = NAMES
        .iter()
        .enumerate()
        .map(|(i, name)| format!("{name}={}", n(m[i])))
        .collect();
    format!("colorchannelmixer={}", parts.join(":"))
}

// a lookup table per channel from an expression of v (the channel from 0 to 1) to a value from 0 to 1; lutrgb drops the fraction, so a half is added to round like the preview does
fn lut(r: &str, g: &str, b: &str) -> String {
    format!("lutrgb=r='clip({r},0,1)*255+0.5':g='clip({g},0,1)*255+0.5':b='clip({b},0,1)*255+0.5'")
}

// the expressions below are written in v, which no function name they use contains
fn v_expr(expr: &str) -> String {
    expr.replace('v', "(val/255)")
}

impl VideoLook {
    // the grain draws new noise for each frame from where the frames before left it, so what it adds depends on how many frames went through first; every other step works on one frame alone
    pub fn temporal(&self) -> bool {
        self.noise > 0
    }

    pub fn parse(token: &Value) -> Result<Self, String> {
        let inner = (|| -> Result<Self, String> {
            let o = token.as_object().ok_or_else(|| "look is missing".to_string())?;
            let hue = list_n::<9>(o, "hue", -2.0, 2.0)?;
            let sat = list_n::<9>(o, "sat", -2.0, 2.0)?;
            let gain = list_n::<3>(o, "gain", 0.0, 2.0)?;
            let vib = num(o, "vib", -2.0, 2.0)?;
            let gamma = num(o, "gamma", 0.2, 3.0)?;
            let bright = num(o, "bright", 0.0, 2.0)?;
            let contrast = num(o, "contrast", 0.0, 3.0)?;

            let mut looked = false;
            let mut look_m = [0.0; 9];
            let mut look_mo = [0.0; 3];
            let mut look_off = [0.0; 3];
            let mut look_gamma = 1.0;
            let mut look_contrast = 1.0;
            if let Some(lk) = o.get("look")
                && !lk.is_null()
            {
                let lko = lk.as_object().ok_or_else(|| "m is missing".to_string())?;
                looked = true;
                look_m = list_n::<9>(lko, "m", -2.0, 2.0)?;
                look_mo = list_n::<3>(lko, "mo", -1.0, 1.0)?;
                look_off = list_n::<3>(lko, "off", -1.0, 1.0)?;
                look_gamma = num(lko, "gamma", 0.2, 3.0)?;
                look_contrast = num(lko, "contrast", 0.0, 3.0)?;
            }

            let s = o
                .get("steps")
                .and_then(Value::as_object)
                .ok_or_else(|| "steps are missing".to_string())?;
            let zoom = num(s, "zoom", 1.0, 2.0)?;
            let lens = num(s, "lens", -1.0, 1.0)?;
            let flip = flag(s, "flip")?;
            let reflect = flag(s, "reflect")?;
            let blur = num(s, "blur", 0.0, 20.0)?;
            let motion = num(s, "motion", 0.0, 40.0)?;
            let zblur = num(s, "zblur", 0.0, 0.3)?;
            let tilt = num(s, "tilt", 0.0, 20.0)?;
            let glow = num(s, "glow", 0.0, 1.0)?;
            let glow_s = num(s, "glowS", 0.0, 30.0)?;
            let bloom_t = num(s, "bloomT", 0.0, 0.95)?;
            let bloom_s = num(s, "bloomS", 0.0, 30.0)?;
            let pixel = num(s, "pixel", 0.0, 64.0)?;
            let shift = num(s, "shift", 0.0, 20.0)?;
            let sharp = num(s, "sharp", 0.0, 3.0)?;
            let emboss = flag(s, "emboss")?;
            let sketch = flag(s, "sketch")?;
            let edges = flag(s, "edges")?;
            let sepia = num(s, "sepia", 0.0, 1.0)?;
            let invert = num(s, "invert", 0.0, 1.0)?;
            let solar = num(s, "solar", 0.0, 1.0)?;
            let poster_f = num(s, "poster", 0.0, 16.0)?;
            if poster_f != poster_f.floor() || poster_f == 1.0 {
                return Err("poster is out of range".into());
            }
            let thermal = flag(s, "thermal")?;
            let vignette = num(s, "vignette", 0.0, 1.6)?;
            let noise_f = num(s, "noise", 0.0, 100.0)?;
            if noise_f != noise_f.floor() {
                return Err("noise is out of range".into());
            }
            let scan_p = num(s, "scanP", 0.0, 8.0)?;
            let scan_a = num(s, "scanA", 0.0, 1.0)?;

            Ok(Self {
                hue, sat, gain, vib, gamma, bright, contrast,
                looked, look_m, look_mo, look_off, look_gamma, look_contrast,
                zoom, lens, blur, motion, zblur, tilt, glow, glow_s, bloom_t, bloom_s,
                pixel, shift, sharp, sepia, invert, solar, vignette, scan_p, scan_a,
                flip, reflect, emboss, sketch, edges, thermal,
                poster: poster_f as i32,
                noise: noise_f as i32,
            })
        })();
        inner.map_err(|detail| {
            crate::log::write(&format!("VideoLook: {detail}"));
            locales::message(
                "editor.badVideoLookError",
                &[("error", locales::message("editor.badVideoLookInvalid", &[]))],
            )
        })
    }

    fn overlays(&self, width: i32, height: i32, k: f64, tag: &str) -> Option<String> {
        let tilted = self.tilt > 0.0;
        let glowing = self.glow > 0.0 && self.glow_s > 0.0;
        let blooming = self.bloom_s > 0.0;
        if !tilted && !glowing && !blooming {
            return None;
        }
        let mut heads = vec![format!("[{tag}s]")];
        let mut chains = Vec::new();
        let mut merges: Vec<(String, String)> = Vec::new();

        if tilted {
            heads.push(format!("[{tag}t]"));
            heads.push(format!("[{tag}m]"));
            chains.push(format!(
                "[{tag}t]gblur=sigma={}:steps=3,format=gbrp[{tag}tb]",
                n(self.tilt * k / self.zoom)
            ));
            let d = "clip((abs((Y+0.5)/H-0.5)-0.12)/0.2,0,1)";
            let m = format!("'round(255*{d}*{d}*(3-2*{d}))'");
            chains.push(format!(
                "[{tag}m]scale=2:{height}:flags=neighbor,format=gbrp,geq=r={m}:g={m}:b={m},scale={width}:{height}:flags=neighbor,format=gbrp[{tag}tm]"
            ));
            merges.push((format!("[{tag}tb][{tag}tm]"), "maskedmerge".to_string()));
        }
        if glowing {
            heads.push(format!("[{tag}g]"));
            chains.push(format!(
                "[{tag}g]gblur=sigma={}:steps=3,format=gbrp[{tag}gb]",
                n(self.glow_s * k / self.zoom)
            ));
            merges.push((
                format!("[{tag}gb]"),
                format!("blend=all_mode=screen:all_opacity={}", n(self.glow)),
            ));
        }
        if blooming {
            heads.push(format!("[{tag}b]"));
            let e = v_expr(&format!("(v-{})/{}", n(self.bloom_t), n(1.0 - self.bloom_t)));
            chains.push(format!(
                "[{tag}b]{},format=gbrp,gblur=sigma={}:steps=3,format=gbrp[{tag}bb]",
                lut(&e, &e, &e),
                n(self.bloom_s * k / self.zoom)
            ));
            merges.push((format!("[{tag}bb]"), "blend=all_mode=addition".to_string()));
        }
        for (i, (over, flt)) in merges.iter().enumerate() {
            let input = if i == 0 {
                format!("[{tag}s]")
            } else {
                format!("[{tag}c{}]", i - 1)
            };
            let tail = if i == merges.len() - 1 {
                String::new()
            } else {
                format!("[{tag}c{i}]")
            };
            chains.push(format!("{input}{over}{flt},format=gbrp{tail}"));
        }
        Some(format!("split={}{};{}", heads.len(), heads.concat(), chains.join(";")))
    }

    fn zoom_blur(&self, width: i32, height: i32, tag: &str) -> String {
        let mut parts = Vec::with_capacity(6);
        let splits: String = (0..5).map(|i| format!("[{tag}z{i}]")).collect();
        parts.push(format!("split=5{splits}"));
        for i in 1..5 {
            let z = 1.0 + self.zblur * i as f64 / 4.0;
            let cw = ((width as f64 / z + 0.5).floor() as i32).max(2);
            let ch = ((height as f64 / z + 0.5).floor() as i32).max(2);
            parts.push(format!(
                "[{tag}z{i}]crop={cw}:{ch}:{}:{},scale={width}:{height}:flags=bilinear,format=gbrp[{tag}y{i}]",
                (width - cw) / 2,
                (height - ch) / 2
            ));
        }
        let ys: String = (1..5).map(|i| format!("[{tag}y{i}]")).collect();
        parts.push(format!("[{tag}z0]{ys}mix=inputs=5"));
        parts.join(";")
    }

    pub fn filter(&self, width: i32, height: i32) -> Result<String, String> {
        let tag_num = LAST_TAG.fetch_add(1, Ordering::Relaxed) + 1;
        self.filter_with_tag(width, height, &format!("fx{tag_num}_"))
    }

    pub fn filter_with_tag(&self, width: i32, height: i32, tag: &str) -> Result<String, String> {
        if width <= 0 || height <= 0 {
            return Err(locales::message("editor.videoSizeUnknown", &[]));
        }
        let k = height as f64 / 1080.0;
        let mut f: Vec<String> = Vec::new();
        if let Some(ov) = self.overlays(width, height, k, tag) {
            f.push(ov);
        }
        if self.zblur > 0.0 {
            f.push(self.zoom_blur(width, height, tag));
        } else if self.motion > 0.0 {
            f.push(format!("gblur=sigma={}:sigmaV=0:steps=3", n(self.motion * k / self.zoom)));
        } else if self.blur > 0.0 {
            f.push(format!("gblur=sigma={}:steps=3", n(self.blur * k / self.zoom)));
        }
        if self.zoom > 1.0 {
            let cw = ((width as f64 / self.zoom + 0.5).floor() as i32).max(2);
            let ch = ((height as f64 / self.zoom + 0.5).floor() as i32).max(2);
            f.push(format!("crop={cw}:{ch}:{}:{}", (width - cw) / 2, (height - ch) / 2));
            f.push(format!("scale={width}:{height}:flags=bicubic"));
        }
        if self.lens != 0.0 {
            f.push(format!("lenscorrection=k1={}:k2=0:i=bilinear", n(self.lens)));
        }
        if self.flip {
            f.push("hflip".into());
        }
        if self.reflect {
            let top = (height + 1) / 2;
            f.push(format!(
                "split[{tag}ra][{tag}rb];[{tag}ra]crop=iw:{top}:0:0[{tag}rt];[{tag}rb]crop=iw:{}:0:0,vflip[{tag}ru];[{tag}rt][{tag}ru]vstack",
                height - top
            ));
        }
        if self.pixel > 0.0 {
            let b = px(self.pixel, k).max(1);
            if b > 1 {
                f.push(format!("pixelize=w={b}:h={b}:m=avg"));
            }
        }
        if self.shift > 0.0 {
            let d = px(self.shift, k);
            if d > 0 {
                f.push(format!("rgbashift=rh={}:bh={d}:edge=smear", -d));
            }
        }
        if self.emboss {
            const M: &str = "'-2 -1 0 -1 1 1 0 1 2'";
            f.push(format!("convolution=0m={M}:1m={M}:2m={M}:0rdiv=1:1rdiv=1:2rdiv=1"));
        } else if self.sketch {
            f.push("sobel=planes=7".into());
            let e = v_expr("1-clip((v-0.1)/0.2,0,1)");
            f.push(lut(&e, &e, &e));
        } else if self.edges {
            f.push("sobel=planes=7".into());
            let e = v_expr("(v-0.04)/0.3");
            f.push(lut(&e, &e, &e));
        } else if self.sharp > 0.0 {
            let c = (1000.0 * (1.0 + self.sharp) + 0.5).floor() as i32;
            let t = -((250.0 * self.sharp + 0.5).floor() as i32);
            let mut cells = [0i32; 25];
            cells[12] = c;
            cells[2] = t;
            cells[10] = t;
            cells[14] = t;
            cells[22] = t;
            let m = format!(
                "'{}'",
                cells.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" ")
            );
            f.push(format!("convolution=0m={m}:1m={m}:2m={m}:0rdiv=0.001:1rdiv=0.001:2rdiv=0.001"));
        }
        if !plain(&self.hue) {
            f.push(mixer(&self.hue));
        }
        if !plain(&self.sat) {
            f.push(mixer(&self.sat));
        }
        if self.gain.iter().any(|&v| v != 1.0) {
            f.push(mixer(&[self.gain[0], 0.0, 0.0, 0.0, self.gain[1], 0.0, 0.0, 0.0, self.gain[2]]));
        }
        if self.vib != 0.0 {
            f.push(format!(
                "vibrance=intensity={}:rlum={}:glum={}:blum={}",
                n(self.vib),
                n(LUMA[0]),
                n(LUMA[1]),
                n(LUMA[2])
            ));
        }
        if self.gamma != 1.0 || self.bright != 1.0 || self.contrast != 1.0 {
            let e = v_expr(&format!(
                "(pow(v,{})*{}-0.5)*{}+0.5",
                n(1.0 / self.gamma),
                n(self.bright),
                n(self.contrast)
            ));
            f.push(lut(&e, &e, &e));
        }
        if self.looked {
            if self.look_mo.iter().any(|&v| v != 0.0) {
                f.push(format!(
                    "format=gbrap,{}:ra={}:ga={}:ba={}",
                    mixer(&self.look_m),
                    n(self.look_mo[0]),
                    n(self.look_mo[1]),
                    n(self.look_mo[2])
                ));
            } else if !plain(&self.look_m) {
                f.push(mixer(&self.look_m));
            }
            let ch: Vec<String> = (0..3)
                .map(|i| {
                    v_expr(&format!(
                        "(pow(clip(v+{},0,1),{})-0.5)*{}+0.5",
                        n(self.look_off[i]),
                        n(1.0 / self.look_gamma),
                        n(self.look_contrast)
                    ))
                })
                .collect();
            f.push(lut(&ch[0], &ch[1], &ch[2]));
        }
        if self.sepia > 0.0 {
            let mut m = [0.0; 9];
            for i in 0..9 {
                m[i] = (if i % 4 == 0 { 1.0 - self.sepia } else { 0.0 }) + SEPIA[i] * self.sepia;
            }
            f.push(mixer(&m));
        }
        if self.invert > 0.0 {
            let e = v_expr(&format!("v*{}+{}", n(1.0 - 2.0 * self.invert), n(self.invert)));
            f.push(lut(&e, &e, &e));
        }
        if self.solar > 0.0 {
            let e = v_expr(&format!("if(gt(v,{}),1-v,v)", n(self.solar)));
            f.push(lut(&e, &e, &e));
        }
        if self.poster > 0 {
            let e = format!("floor(val*{}/256)/{}", self.poster, self.poster - 1);
            f.push(lut(&e, &e, &e));
        }
        if self.thermal {
            f.push(mixer(&[
                LUMA[0], LUMA[1], LUMA[2],
                LUMA[0], LUMA[1], LUMA[2],
                LUMA[0], LUMA[1], LUMA[2],
            ]));
            f.push(lut(&v_expr("3*v-1"), &v_expr("3*v-2"), &v_expr("1-abs(3*v-1)")));
        }
        if self.vignette > 0.0 {
            f.push(format!("vignette=angle={}:dither=0", n(self.vignette)));
        }
        if self.noise > 0 {
            f.push(format!("noise=alls={}:allf=t+u", self.noise));
        }
        if self.scan_a > 0.0 {
            let per = px(self.scan_p, k).max(1);
            let th = ((per as f64 / 3.0 + 0.5).floor() as i32).max(1);
            f.push(format!(
                "drawgrid=x={}:y=0:w={}:h={per}:t={th}:c=black@{}",
                -th,
                width + 2 * th,
                n(self.scan_a)
            ));
        }
        let mut out = String::from("format=gbrp");
        for step in f {
            out.push(',');
            out.push_str(&step);
            out.push_str(",format=gbrp");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn neutral_look() -> Value {
        json!({
            "hue": [1,0,0, 0,1,0, 0,0,1],
            "sat": [1,0,0, 0,1,0, 0,0,1],
            "gain": [1,1,1],
            "vib": 0,
            "gamma": 1,
            "bright": 1,
            "contrast": 1,
            "steps": {
                "zoom": 1, "lens": 0, "flip": 0, "reflect": 0,
                "blur": 0, "motion": 0, "zblur": 0, "tilt": 0,
                "glow": 0, "glowS": 0, "bloomT": 0.5, "bloomS": 0,
                "pixel": 0, "shift": 0, "sharp": 0, "emboss": 0,
                "sketch": 0, "edges": 0, "sepia": 0, "invert": 0,
                "solar": 0, "poster": 0, "thermal": 0, "vignette": 0,
                "noise": 0, "scanP": 4, "scanA": 0
            }
        })
    }

    #[test]
    fn neutral_look_produces_plain_gbrp() {
        let look = VideoLook::parse(&neutral_look()).unwrap();
        assert!(!look.temporal());
        assert_eq!(look.filter_with_tag(1920, 1080, "fx1_").unwrap(), "format=gbrp");
    }

    #[test]
    fn validates_bounds_and_builds_filters() {
        let mut bad = neutral_look();
        bad["steps"]["poster"] = json!(1);
        assert!(VideoLook::parse(&bad).is_err());

        let mut v = neutral_look();
        v["steps"]["flip"] = json!(1);
        v["steps"]["noise"] = json!(15);
        v["steps"]["vignette"] = json!(0.5);
        let look = VideoLook::parse(&v).unwrap();
        assert!(look.temporal());
        let flt = look.filter_with_tag(1920, 1080, "fx1_").unwrap();
        assert_eq!(
            flt,
            "format=gbrp,hflip,format=gbrp,vignette=angle=0.5:dither=0,format=gbrp,noise=alls=15:allf=t+u,format=gbrp"
        );
    }
}
