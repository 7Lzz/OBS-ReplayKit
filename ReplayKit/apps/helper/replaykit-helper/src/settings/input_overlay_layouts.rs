// input-overlay preset files, custom keyboard layout builder and native key sheet png generator
use crate::config;
use crate::locales;
use crate::log;
use crate::shared::overlay_scene::{
    self, CUSTOM_FILE, CUSTOM_LAYOUT, CUSTOM_SHEET_FILE, GAP, GROUP_HEIGHT, GROUP_WIDTH,
    KEYBOARDS, LayoutDef, MICE, PickedLayout,
};
use crate::win32;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, DrawTextW, FF_SWISS, FillRect, GM_ADVANCED, HGDIOBJ, OUT_TT_PRECIS,
    SetBkMode, SetGraphicsMode, SetTextColor, SetWorldTransform, SelectObject, TRANSPARENT,
    XFORM, DT_CENTER, DT_NOCLIP, DT_SINGLELINE, DT_VCENTER,
};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::core::PCWSTR;

#[derive(Clone, Debug)]
struct CustomKey {
    id: String,
    label: String,
    board: String,
    code: i32,
    col: i32,
    row: i32,
    w: i32,
    arrow: i32,
    nudge: i32,
    u: i32,
    v: i32,
}

impl CustomKey {
    fn x(&self) -> i32 {
        self.col * 137 + self.nudge
    }
    fn y(&self) -> i32 {
        self.row * 133
    }
}

pub const DEFAULT_CUSTOM_KEYS: &[&str] = &["q", "w", "e", "shift", "a", "s", "d", "ctrl", "space"];

#[allow(clippy::too_many_arguments)]
fn make_key(
    id: &str,
    label: &str,
    code: i32,
    col: i32,
    row: i32,
    w: i32,
    arrow: i32,
    board: Option<&str>,
    nudge: i32,
) -> CustomKey {
    CustomKey {
        id: id.to_string(),
        label: label.to_string(),
        board: board.unwrap_or(label).to_string(),
        code,
        col,
        row,
        w,
        arrow,
        nudge,
        u: 0,
        v: 0,
    }
}

fn custom_keys() -> &'static [CustomKey] {
    static KEYS: OnceLock<Vec<CustomKey>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys = vec![make_key("esc", "ESC", 1, 0, 0, 157, -1, Some("Esc"), 0)];
        let f_codes = [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88];
        for (i, &code) in f_codes.iter().enumerate() {
            let n = i + 1;
            keys.push(make_key(&format!("f{n}"), &format!("F{n}"), code, n as i32, 0, 157, -1, None, 0));
        }
        keys.push(make_key("grave", "~", 41, 0, 1, 157, -1, None, 0));
        for i in 0..10 {
            let d = ((i + 1) % 10).to_string();
            keys.push(make_key(&d, &d, i + 2, i + 1, 1, 157, -1, None, 0));
        }
        keys.push(make_key("minus", "-", 12, 11, 1, 157, -1, None, 0));
        keys.push(make_key("equal", "=", 13, 12, 1, 157, -1, None, 0));
        keys.push(make_key("backspace", "BACK", 14, 13, 1, 294, -1, Some("Back"), 0));
        keys.push(make_key("tab", "TAB", 15, 0, 2, 157, -1, Some("Tab"), 0));
        for (i, ch) in "qwertyuiop".chars().enumerate() {
            let id = ch.to_string();
            let up = ch.to_ascii_uppercase().to_string();
            keys.push(make_key(&id, &up, 16 + i as i32, 1 + i as i32, 2, 157, -1, None, 0));
        }
        keys.push(make_key("lbracket", "[", 26, 11, 2, 157, -1, None, 0));
        keys.push(make_key("rbracket", "]", 27, 12, 2, 157, -1, None, 0));
        keys.push(make_key("backslash", "\\", 43, 13, 2, 157, -1, None, 0));
        keys.push(make_key("shift", "SHIFT", 42, 0, 3, 157, -1, Some("Shift"), 0));
        for (i, ch) in "asdfghjkl".chars().enumerate() {
            let id = ch.to_string();
            let up = ch.to_ascii_uppercase().to_string();
            keys.push(make_key(&id, &up, 30 + i as i32, 1 + i as i32, 3, 157, -1, None, 0));
        }
        keys.push(make_key("semicolon", ";", 39, 10, 3, 157, -1, None, 0));
        keys.push(make_key("quote", "'", 40, 11, 3, 157, -1, None, 0));
        keys.push(make_key("enter", "ENTER", 28, 12, 3, 294, -1, Some("Enter"), 0));
        keys.push(make_key("alt", "ALT", 56, 0, 4, 157, -1, Some("Alt"), 0));
        for (i, ch) in "zxcvbnm".chars().enumerate() {
            let id = ch.to_string();
            let up = ch.to_ascii_uppercase().to_string();
            keys.push(make_key(&id, &up, 44 + i as i32, 1 + i as i32, 4, 157, -1, None, 0));
        }
        keys.push(make_key("comma", ",", 51, 8, 4, 157, -1, None, 0));
        keys.push(make_key("period", ".", 52, 9, 4, 157, -1, None, 0));
        keys.push(make_key("slash", "/", 53, 10, 4, 157, -1, None, 0));
        keys.push(make_key("rshift", "SHIFT", 54, 11, 4, 294, -1, Some("R Shift"), 0));
        keys.push(make_key("up", "", 57416, 15, 4, 157, 0, Some("\u{2191}"), 34));
        keys.push(make_key("ctrl", "CTRL", 29, 0, 5, 157, -1, Some("Ctrl"), 0));
        keys.push(make_key("space", "", 57, 1, 5, 421, -1, Some("Space"), 0));
        keys.push(make_key("ralt", "ALT", 3640, 4, 5, 157, -1, Some("R Alt"), 0));
        keys.push(make_key("rctrl", "CTRL", 3613, 5, 5, 157, -1, Some("R Ctrl"), 0));
        keys.push(make_key("left", "", 57419, 14, 5, 157, 1, Some("\u{2190}"), 0));
        keys.push(make_key("down", "", 57424, 15, 5, 157, 2, Some("\u{2193}"), 0));
        keys.push(make_key("right", "", 57421, 16, 5, 157, 3, Some("\u{2192}"), 0));

        let mut u = 1;
        let mut v = 1;
        for key in &mut keys {
            if u + key.w > 2048 {
                u = 1;
                v += 2 * 128 + 6;
            }
            key.u = u;
            key.v = v;
            u += key.w + 4;
        }
        keys
    })
}

pub fn presets_root() -> PathBuf {
    config::get_replaykit_root().join("input-overlay-presets")
}

pub fn normalize_custom_keys(token: Option<&Value>) -> Value {
    let mut picked: HashSet<String> = HashSet::new();
    if let Some(arr) = token.and_then(Value::as_array) {
        for entry in arr {
            if let Some(s) = entry.as_str() {
                picked.insert(s.to_string());
            }
        }
    }
    let ordered: Vec<Value> = custom_keys()
        .iter()
        .filter(|k| picked.contains(&k.id))
        .map(|k| Value::String(k.id.clone()))
        .collect();
    if ordered.is_empty() {
        Value::Array(DEFAULT_CUSTOM_KEYS.iter().map(|s| json!(s)).collect())
    } else {
        Value::Array(ordered)
    }
}

pub fn custom_layout(keys_token: Option<&Value>) -> Value {
    let norm = normalize_custom_keys(keys_token);
    let ids: HashSet<String> = norm
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();
    let picked: Vec<&CustomKey> = custom_keys().iter().filter(|k| ids.contains(&k.id)).collect();
    let mut rows: Vec<i32> = picked.iter().map(|k| k.y()).collect();
    rows.sort_unstable();
    rows.dedup();

    let mut by_x = picked.clone();
    by_x.sort_by_key(|k| k.x());
    let mut spans: Vec<[i32; 2]> = Vec::new();
    for k in &by_x {
        if let Some(last) = spans.last_mut()
            && k.x() <= last[1] + 2 * 137
        {
            last[1] = last[1].max(k.x() + k.w);
        } else {
            spans.push([k.x(), k.x() + k.w]);
        }
    }
    let mut shift = vec![0i32; spans.len()];
    let mut at = 0i32;
    for (i, span) in spans.iter().enumerate() {
        shift[i] = at - span[0];
        at += span[1] - span[0] + 40;
    }
    let moved = |k: &CustomKey| -> i32 {
        let idx = spans
            .iter()
            .position(|span| k.x() >= span[0] && k.x() < span[1])
            .unwrap_or(0);
        k.x() + shift[idx]
    };

    let w = picked.iter().map(|k| moved(k) + k.w).max().unwrap_or(157);
    let h = ((rows.len().saturating_sub(1)) as i32) * 133 + 128;
    let elements: Vec<Value> = picked
        .iter()
        .map(|k| {
            let row_idx = rows.iter().position(|&r| r == k.y()).unwrap_or(0) as i32;
            json!({
                "code": k.code,
                "id": k.id,
                "mapping": [k.u, k.v, k.w, 128],
                "pos": [moved(k), row_idx * 133],
                "type": 1,
                "z_level": 1,
            })
        })
        .collect();

    json!({
        "default_width": 157,
        "default_height": 128,
        "space_h": 0,
        "space_v": 0,
        "flags": 0,
        "overlay_width": w,
        "overlay_height": h,
        "elements": Value::Array(elements),
    })
}

pub fn custom_key_table() -> Value {
    Value::Array(
        custom_keys()
            .iter()
            .map(|k| {
                json!({
                    "id": k.id,
                    "label": k.board,
                    "x": k.col * 137,
                    "y": k.y(),
                    "w": k.w,
                    "h": 128,
                })
            })
            .collect(),
    )
}

fn alpha_blend_bgra(buf: &mut [u8], idx: usize, sr: u8, sg: u8, sb: u8, sa: f32) {
    if sa <= 0.0 {
        return;
    }
    let sa = sa.clamp(0.0, 1.0);
    let da = buf[idx + 3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0001 {
        return;
    }
    let blend = |sc: u8, dc: u8| -> u8 {
        ((sc as f32 * sa + dc as f32 * da * (1.0 - sa)) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    buf[idx] = blend(sb, buf[idx]);
    buf[idx + 1] = blend(sg, buf[idx + 1]);
    buf[idx + 2] = blend(sr, buf[idx + 2]);
    buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

// signed distance to a rounded parallelogram leaning right by a quarter of its height,
// the shape of the keys in the WASD presets
fn key_sdf(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32) -> f32 {
    let inset = 2.0f32;
    let radius = 9.0f32;
    let inner_h = h - 2.0 * inset;
    let lean = inner_h * 0.26;
    let cy = y + h * 0.5;
    let dy = py - cy;
    // un-shear horizontally around center so the parallelogram becomes an axis-aligned box
    let ux = px + dy * 0.26;
    let cx = x + w * 0.5;
    let half_w = (w - 2.0 * inset - lean) * 0.5 - radius;
    let half_h = inner_h * 0.5 - radius;
    let qx = (ux - cx).abs() - half_w;
    let qy = dy.abs() - half_h;
    let outside = (qx.max(0.0).hypot(qy.max(0.0))).max(0.0);
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

fn point_in_poly(px: f32, py: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let l2 = vx * vx + vy * vy;
    if l2 <= 1e-6 {
        return (px - ax).hypot(py - ay);
    }
    let t = (((px - ax) * vx + (py - ay) * vy) / l2).clamp(0.0, 1.0);
    (px - (ax + t * vx)).hypot(py - (ay + t * vy))
}

fn poly_sdf(px: f32, py: f32, poly: &[(f32, f32)]) -> f32 {
    let mut min_d = f32::MAX;
    for i in 0..poly.len() {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[(i + 1) % poly.len()];
        min_d = min_d.min(dist_to_segment(px, py, ax, ay, bx, by));
    }
    if point_in_poly(px, py, poly) {
        -min_d
    } else {
        min_d
    }
}

fn draw_key_shape_and_arrow(buf: &mut [u8], img_w: usize, key: &CustomKey, kx: i32, ky: i32, pressed: bool) {
    let kw = key.w as usize;
    let kh = 128usize;
    for ly in 0..kh {
        for lx in 0..kw {
            let px = (kx + lx as i32) as f32 + 0.5;
            let py = (ky + ly as i32) as f32 + 0.5;
            let d = key_sdf(px, py, kx as f32, ky as f32, key.w as f32, 128.0);
            let idx = ((ky as usize + ly) * img_w + (kx as usize + lx)) * 4;
            if pressed {
                let fill_cov = (0.5 - d).clamp(0.0, 1.0);
                if fill_cov > 0.0 {
                    alpha_blend_bgra(buf, idx, 255, 250, 87, fill_cov * (179.0 / 255.0));
                }
            }
            let rim_cov = (2.5 - d.abs()).clamp(0.0, 1.0);
            if rim_cov > 0.0 {
                alpha_blend_bgra(buf, idx, 255, 255, 255, rim_cov);
            }
        }
    }

    if key.arrow >= 0 {
        let base: [(f32, f32); 7] = [
            (0.0, -30.0),
            (24.0, -2.0),
            (9.0, -2.0),
            (9.0, 30.0),
            (-9.0, 30.0),
            (-9.0, -2.0),
            (-24.0, -2.0),
        ];
        let angle_deg = match key.arrow {
            1 => -90.0f32,
            2 => 180.0f32,
            3 => 90.0f32,
            _ => 0.0f32,
        };
        let rad = angle_deg.to_radians();
        let (sa, ca) = rad.sin_cos();
        let cx = kx as f32 + key.w as f32 * 0.5;
        let cy = ky as f32 + 64.0;
        let poly: Vec<(f32, f32)> = base
            .iter()
            .map(|&(x, y)| {
                let rx = x * ca - y * sa;
                let ry = x * sa + y * ca;
                // shear horizontally by -0.26 to match the leaning key
                (cx + rx - 0.26 * ry, cy + ry)
            })
            .collect();
        let (er, eg, eb, ea) = if pressed {
            (95u8, 93u8, 33u8, 220.0 / 255.0)
        } else {
            (0u8, 0u8, 0u8, 138.0 / 255.0)
        };
        for ly in 16..112 {
            for lx in 16..kw.saturating_sub(16) {
                let px = (kx + lx as i32) as f32 + 0.5;
                let py = (ky + ly as i32) as f32 + 0.5;
                let d = poly_sdf(px, py, &poly);
                let idx = ((ky as usize + ly) * img_w + (kx as usize + lx)) * 4;
                let edge_cov = (2.8 - d).clamp(0.0, 1.0);
                if edge_cov > 0.0 {
                    alpha_blend_bgra(buf, idx, er, eg, eb, edge_cov * ea);
                }
                let fill_cov = (0.5 - d).clamp(0.0, 1.0);
                if fill_cov > 0.0 {
                    alpha_blend_bgra(buf, idx, 233, 234, 229, fill_cov);
                }
            }
        }
    }
}

fn draw_key_label_gdi(buf: &mut [u8], img_w: usize, key: &CustomKey, kx: i32, ky: i32, pressed: bool) {
    if key.arrow >= 0 || key.label.is_empty() {
        return;
    }
    let kw = key.w;
    let kh = 128i32;
    let font_height = if key.label.len() >= 4 {
        -48
    } else if key.label.len() >= 2 {
        -58
    } else {
        -76
    };
    let face = win32::to_wide("Bahnschrift Condensed");
    let mut wide_face = [0u16; 32];
    for (i, &c) in face.iter().take(31).enumerate() {
        wide_face[i] = c;
    }
    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: kw,
                biHeight: -kh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            let _ = DeleteDC(hdc);
            return;
        }
        let old_bmp = SelectObject(hdc, HGDIOBJ(hbmp.0));
        let black = CreateSolidBrush(COLORREF(0));
        let full_rc = RECT { left: 0, top: 0, right: kw, bottom: kh };
        let _ = FillRect(hdc, &full_rc, black);
        let _ = DeleteObject(HGDIOBJ(black.0));

        let hfont = CreateFontW(
            font_height,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::FONT_CHARSET(0),
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            FF_SWISS.0 as u32,
            PCWSTR(wide_face.as_ptr()),
        );
        let old_font = SelectObject(hdc, HGDIOBJ(hfont.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        let _ = SetGraphicsMode(hdc, GM_ADVANCED);
        let cx = kw as f32 * 0.5;
        let cy = kh as f32 * 0.5;
        // shear around center by -0.26 horizontally
        let xf = XFORM {
            eM11: 1.0,
            eM12: 0.0,
            eM21: -0.26,
            eM22: 1.0,
            eDx: 0.26 * cy,
            eDy: 0.0,
        };
        let _ = SetWorldTransform(hdc, &xf);
        let mut text_w: Vec<u16> = key.label.encode_utf16().collect();
        let mut rc = RECT {
            left: (cx - kw as f32 * 0.5) as i32,
            top: 0,
            right: (cx + kw as f32 * 0.5) as i32,
            bottom: kh,
        };
        let _ = DrawTextW(
            hdc,
            &mut text_w,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP,
        );

        let mask_slice = std::slice::from_raw_parts(bits as *const u8, (kw * kh * 4) as usize);
        let mut mask = vec![0u8; (kw * kh) as usize];
        for i in 0..mask.len() {
            mask[i] = mask_slice[i * 4 + 2];
        }

        let (er, eg, eb, ea) = if pressed {
            (95u8, 93u8, 33u8, 220.0 / 255.0)
        } else {
            (0u8, 0u8, 0u8, 138.0 / 255.0)
        };
        let kw_u = kw as usize;
        let kh_u = kh as usize;
        // composite dark outline (2px dilation) then light label fill
        for ly in 0..kh_u {
            for lx in 0..kw_u {
                let mut max_nb = 0u8;
                for dy in -2i32..=2 {
                    let ny = ly as i32 + dy;
                    if ny < 0 || ny >= kh {
                        continue;
                    }
                    for dx in -2i32..=2 {
                        if dx * dx + dy * dy > 5 {
                            continue;
                        }
                        let nx = lx as i32 + dx;
                        if nx < 0 || nx >= kw {
                            continue;
                        }
                        max_nb = max_nb.max(mask[ny as usize * kw_u + nx as usize]);
                    }
                }
                let cov = mask[ly * kw_u + lx];
                if max_nb == 0 && cov == 0 {
                    continue;
                }
                let idx = ((ky as usize + ly) * img_w + (kx as usize + lx)) * 4;
                if max_nb > 0 {
                    alpha_blend_bgra(buf, idx, er, eg, eb, (max_nb as f32 / 255.0) * ea);
                }
                if cov > 0 {
                    alpha_blend_bgra(buf, idx, 233, 234, 229, cov as f32 / 255.0);
                }
            }
        }

        SelectObject(hdc, old_font);
        SelectObject(hdc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(hfont.0));
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(hdc);
    }
}

pub fn custom_sheet() -> Option<PathBuf> {
    let path = config::get_replaykit_root().join(CUSTOM_SHEET_FILE);
    if path.is_file() {
        return Some(path);
    }
    let keys = custom_keys();
    let width = keys.iter().map(|k| k.u + k.w).max().unwrap_or(158) + 1;
    let height = keys.iter().map(|k| k.v).max().unwrap_or(1) + 2 * 128 + 4;
    let mut buf = vec![0u8; (width * height * 4) as usize];
    for key in keys {
        draw_key_shape_and_arrow(&mut buf, width as usize, key, key.u, key.v, false);
        draw_key_label_gdi(&mut buf, width as usize, key, key.u, key.v, false);
        draw_key_shape_and_arrow(&mut buf, width as usize, key, key.u, key.v + 128 + 3, true);
        draw_key_label_gdi(&mut buf, width as usize, key, key.u, key.v + 128 + 3, true);
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let temp = path.with_extension("png.tmp");
    let init = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        )
    };
    let enc = win32::encode_bgra_wic(&buf, width as u32, height as u32, &temp, false);
    if init.is_ok() {
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
    match enc {
        Ok(()) => {
            if let Err(e) = win32::move_file_replace(&temp, &path) {
                let _ = fs::remove_file(&temp);
                log::write(&format!("InputOverlayLayouts.CustomSheet move: {e}"));
                return None;
            }
            Some(path)
        }
        Err(e) => {
            let _ = fs::remove_file(&temp);
            log::write(&format!("InputOverlayLayouts.CustomSheet: {e}"));
            None
        }
    }
}

fn under(root: &std::path::Path, relative: &str) -> PathBuf {
    root.join(relative.replace('/', "\\"))
}

pub fn keyboard(settings: Option<&Value>) -> Option<PickedLayout> {
    let root = presets_root();
    let id = settings
        .and_then(|s| s.get("inputOverlayKeyboard"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let layout = overlay_scene::find_keyboard(id);
    let json_path = if layout.id == CUSTOM_LAYOUT {
        let path = config::get_replaykit_root().join(CUSTOM_FILE);
        let text = serde_json::to_string_pretty(&custom_layout(
            settings.and_then(|s| s.get("inputOverlayCustomKeys")),
        ))
        .unwrap_or_default();
        let needs_write = fs::read_to_string(&path).ok().as_deref() != Some(text.as_str());
        if needs_write {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Err(e) = fs::write(&path, text.as_bytes()) {
                log::write(&format!("InputOverlayLayouts.Keyboard: {e}"));
                return None;
            }
        }
        path
    } else {
        under(&root, layout.json?)
    };
    let sheet_path = if layout.id == CUSTOM_LAYOUT {
        custom_sheet()?
    } else {
        under(&root, layout.sheet?)
    };
    let json_s = json_path.to_string_lossy().to_string();
    let sheet_s = sheet_path.to_string_lossy().to_string();
    overlay_scene::pick_layout(
        Some(&json_s),
        Some(&sheet_s),
        |p| fs::read_to_string(p).ok(),
        |p| std::path::Path::new(p).is_file(),
    )
}

pub fn mouse(settings: Option<&Value>) -> Option<PickedLayout> {
    let id = settings
        .and_then(|s| s.get("inputOverlayMouse"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let layout = overlay_scene::find_mouse(id);
    let json_rel = layout.json?;
    let sheet_rel = layout.sheet?;
    let root = presets_root();
    let json_s = under(&root, json_rel).to_string_lossy().to_string();
    let sheet_s = under(&root, sheet_rel).to_string_lossy().to_string();
    overlay_scene::pick_layout(
        Some(&json_s),
        Some(&sheet_s),
        |p| fs::read_to_string(p).ok(),
        |p| std::path::Path::new(p).is_file(),
    )
}

pub fn group_size(settings: Option<&Value>) -> (f64, f64) {
    let kb = keyboard(settings);
    let ms = mouse(settings);
    let (_, _, w, h) = overlay_scene::place_input_overlay(kb.as_ref(), ms.as_ref());
    (w, h)
}

pub fn served_file(relative: &str) -> Option<PathBuf> {
    if relative.trim().is_empty() || relative.len() > 200 {
        return None;
    }
    if relative.contains("..") || relative.contains(':') {
        return None;
    }
    let lower = relative.to_ascii_lowercase();
    if !lower.ends_with(".json") && !lower.ends_with(".png") {
        return None;
    }
    let root = fs::canonicalize(presets_root()).ok()?;
    let full = fs::canonicalize(root.join(relative.replace('/', "\\"))).ok()?;
    let root_s = format!("{}\\", root.to_string_lossy().trim_end_matches('\\'));
    if full
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(&root_s.to_ascii_lowercase())
        && full.is_file()
    {
        Some(full)
    } else {
        None
    }
}

fn shown_label(l: &LayoutDef) -> String {
    match l.id {
        "wasd-minimal" => locales::message("settings.layoutWasd", &[]),
        "wasd-full" => locales::message("settings.layoutWasdFull", &[]),
        "wasd-valorant" => locales::message("settings.layoutValorant", &[]),
        "wasd-valorant-micro" => locales::message("settings.layoutValorantSmall", &[]),
        "wasd-numbers" => locales::message("settings.layoutNumbers", &[]),
        "wasd-numbers-small" => locales::message("settings.layoutNumbersSmall", &[]),
        CUSTOM_LAYOUT => locales::message("settings.layoutCustom", &[]),
        "buttons" => locales::message("settings.layoutButtons", &[]),
        "off" => locales::message("settings.off", &[]),
        other => other.to_string(),
    }
}

fn blurb(id: &str) -> String {
    match id {
        "wasd-minimal" => locales::message("settings.layoutWasdBlurb", &[]),
        "wasd-full" => locales::message("settings.layoutWasdFullBlurb", &[]),
        "wasd-valorant" => locales::message("settings.layoutValorantBlurb", &[]),
        "wasd-valorant-micro" => locales::message("settings.layoutValorantSmallBlurb", &[]),
        "wasd-numbers" => locales::message("settings.layoutNumbersBlurb", &[]),
        "wasd-numbers-small" => locales::message("settings.layoutNumbersSmallBlurb", &[]),
        CUSTOM_LAYOUT => locales::message("settings.layoutCustomBlurb", &[]),
        "buttons" => locales::message("settings.layoutButtonsBlurb", &[]),
        "off" => locales::message("settings.layoutMouseOffBlurb", &[]),
        _ => String::new(),
    }
}

pub fn options() -> Value {
    let keyboards: Vec<Value> = KEYBOARDS
        .iter()
        .map(|l| {
            json!({
                "value": l.id,
                "label": shown_label(l),
                "blurb": blurb(l.id),
                "json": l.json,
                "sheet": l.sheet,
            })
        })
        .collect();
    let mice: Vec<Value> = MICE
        .iter()
        .map(|l| {
            json!({
                "value": l.id,
                "label": shown_label(l),
                "blurb": blurb(l.id),
                "json": l.json,
                "sheet": l.sheet,
            })
        })
        .collect();
    json!({
        "keyboards": Value::Array(keyboards),
        "mice": Value::Array(mice),
        "customKeys": custom_key_table(),
        "group": { "width": GROUP_WIDTH, "height": GROUP_HEIGHT, "gap": GAP },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_keys_normalize_and_layout() {
        let norm = normalize_custom_keys(Some(&json!(["d", "w", "invalid", "a"])));
        let ids: Vec<&str> = norm.as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(ids, vec!["w", "a", "d"]);

        let empty = normalize_custom_keys(Some(&json!([])));
        assert_eq!(empty.as_array().unwrap().len(), DEFAULT_CUSTOM_KEYS.len());

        let layout = custom_layout(Some(&json!(["w", "a", "s", "d"])));
        assert_eq!(layout["elements"].as_array().unwrap().len(), 4);
        assert!(layout["overlay_width"].as_i64().unwrap() > 0);
        assert!(layout["overlay_height"].as_i64().unwrap() > 0);
    }
}
