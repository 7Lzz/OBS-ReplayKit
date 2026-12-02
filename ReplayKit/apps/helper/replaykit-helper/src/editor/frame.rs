// aspect ratio catalog, cropped even dimensions, and crop filter for the clip editor
use crate::locales;
use serde_json::{Value, json};

pub const RATIOS: &[(&str, i32, i32)] = &[
    ("9:16", 9, 16),
    ("16:9", 16, 9),
    ("16:10", 8, 5),
    ("21:9", 7, 3),
    ("4:3", 4, 3),
    ("1:1", 1, 1),
];

pub fn is_valid(aspect: &str) -> bool {
    aspect == "original" || RATIOS.iter().any(|(k, _, _)| *k == aspect)
}

pub fn to_json() -> Value {
    let list: Vec<Value> = RATIOS
        .iter()
        .map(|(k, w, h)| json!({ "value": k, "w": w, "h": h }))
        .collect();
    Value::Array(list)
}

// the size of the picture once it is cut to the aspect, which is what the look, the layers and the subtitles are laid out on; the editor works it out the same way
pub fn size(aspect: &str, width: i32, height: i32) -> Result<(i32, i32), String> {
    if aspect == "original" {
        return Ok((width, height));
    }
    let Some((_, rw, rh)) = RATIOS.iter().find(|(k, _, _)| *k == aspect) else {
        return Err(locales::message("editor.unknownAspectRatio", &[]));
    };
    let unit = (((width as f64 / *rw as f64).min(height as f64 / *rh as f64)) / 2.0).floor() as i32 * 2;
    if unit < 2 {
        return Err(locales::message("editor.theVideoIsTooSmallFor", &[]));
    }
    Ok((unit * *rw, unit * *rh))
}

pub fn filter(aspect: &str, width: i32, height: i32) -> Result<Option<String>, String> {
    if aspect == "original" {
        return Ok(None);
    }
    let (w, h) = size(aspect, width, height)?;
    Ok(Some(format!("crop={w}:{h}:(iw-ow)/2:(ih-oh)/2,setsar=1")))
}
