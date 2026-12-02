// 0-200% volume <-> dB / gain conversion and OBS gain filter preparation
use crate::values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use serde_json::{Map, Value, json};

pub const MAX: i32 = 200;
pub const SAVED_LEVEL: &str = "volume_before_zero";
// the gain filter that carries the volume of each audio source of the scene collection
pub const MIC_FILTER_NAME: &str = "ReplayKit Mic Volume";
pub const DESKTOP_FILTER_NAME: &str = "ReplayKit Desktop Volume";
pub const DISCORD_FILTER_NAME: &str = "ReplayKit Discord Volume";
pub const GAIN_FILTER_KIND: &str = "gain_filter";

pub fn to_db(percent: i32) -> Result<f64, String> {
    if !(0..=MAX).contains(&percent) {
        return Err(format!("percent out of range: {percent}"));
    }
    Ok((percent - 100) as f64 * 0.3)
}

pub fn from_db(db: f64) -> Result<i32, String> {
    if !db.is_finite() {
        return Err("non-finite dB".into());
    }
    let clamped = (100.0 + db / 0.3).clamp(0.0, MAX as f64);
    Ok(clamped.round() as i32)
}

pub fn to_gain(percent: i32) -> Result<f64, String> {
    if percent == 0 {
        return Ok(0.0);
    }
    Ok(10.0_f64.powf(to_db(percent)? / 20.0))
}

pub fn from_gain(gain: f64) -> Result<i32, String> {
    if !gain.is_finite() || gain < 0.0 {
        return Err("invalid gain".into());
    }
    if gain == 0.0 {
        return Ok(0);
    }
    from_db(20.0 * gain.log10())
}

pub fn level(token: Option<&Value>) -> Result<f64, String> {
    let Some(v) = token.and_then(Value::as_f64) else {
        return Err("Invalid OBS input volume.".into());
    };
    if !v.is_finite() || !(0.0..=20.0).contains(&v) {
        return Err("Invalid OBS input volume.".into());
    }
    Ok(v)
}

pub fn prepare(
    current: Option<&Map<String, Value>>,
    percent: i32,
    input_level: f64,
) -> Result<(Map<String, Value>, f64), String> {
    let mut next = current.cloned().unwrap_or_default();
    next.insert("db".into(), json!(to_db(percent)?));
    let mut output_level = input_level;
    if percent == 0 {
        // the -30 dB floor of the gain filter is not silence; preserve the fader before setting it to zero.
        if input_level != 0.0 || !next.contains_key(SAVED_LEVEL) {
            next.insert(SAVED_LEVEL.into(), json!(input_level));
        }
        level(next.get(SAVED_LEVEL))?;
        output_level = 0.0;
    } else if let Some(saved_tok) = next.get(SAVED_LEVEL) {
        let saved = level(Some(saved_tok))?;
        if input_level == 0.0 {
            output_level = saved;
        }
        next.remove(SAVED_LEVEL);
    }
    Ok((next, output_level))
}

pub fn repair_source(source: &mut Map<String, Value>) -> bool {
    let name = source.get("name").and_then(Value::as_str).unwrap_or("");
    let filter_name = match name {
        n if n == OVERLAY_SCENE_MIC_SOURCE_NAME => MIC_FILTER_NAME,
        n if n == OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME => DESKTOP_FILTER_NAME,
        n if n == OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME => DISCORD_FILTER_NAME,
        _ => return false,
    };
    let current = match source.get("volume") {
        None => 1.0,
        Some(v) => match level(Some(v)) {
            Ok(l) => l,
            Err(_) => return false,
        },
    };
    let Some(filters) = source.get_mut("filters").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut new_volume: Option<f64> = None;
    let mut changed = false;
    for token in filters.iter_mut() {
        let Some(filter) = token.as_object_mut() else {
            continue;
        };
        if filter.get("name").and_then(Value::as_str) != Some(filter_name)
            || filter.get("id").and_then(Value::as_str) != Some(GAIN_FILTER_KIND)
            || filter.get("enabled").and_then(Value::as_bool) == Some(false)
        {
            continue;
        }
        let Some(settings) = filter.get("settings").and_then(Value::as_object) else {
            continue;
        };
        let db = settings.get("db").and_then(Value::as_f64).unwrap_or(0.0);
        let Ok(vol) = from_db(db) else { return false };
        if vol != 0 && !settings.contains_key(SAVED_LEVEL) {
            return false;
        }
        let Ok((next, lvl)) = prepare(Some(settings), vol, current) else {
            return false;
        };
        if &next != settings || (lvl - current).abs() > f64::EPSILON {
            filter.insert("settings".into(), Value::Object(next));
            new_volume = Some(lvl);
            changed = true;
        }
        break;
    }
    if let Some(lvl) = new_volume {
        source.insert("volume".into(), json!(lvl));
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_roundtrip() {
        assert_eq!(to_db(100).unwrap(), 0.0);
        assert_eq!(to_db(0).unwrap(), -30.0);
        assert_eq!(to_db(200).unwrap(), 30.0);
        assert_eq!(from_db(0.0).unwrap(), 100);
        assert_eq!(from_db(-30.0).unwrap(), 0);
        assert_eq!(from_db(30.0).unwrap(), 200);
    }
}
