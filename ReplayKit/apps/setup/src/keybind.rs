// writes a hotkey combo into the qt-flavored json obs persists for hotkeys (OBS_KEY_<x> + shift/control/alt/command booleans). the combo shape (lowercase shift/control/alt/command/key fields, in that order) is a contract with the helpers settings json
use crate::error::SetupError;
use crate::setup_locale;
use replaykit_shared::values::{DEFAULT_CLIP_KEY, HOTKEY_MODIFIERS_ORDER};
use serde_json::{Map, Value, json};

// builds {mod:true, ..., key:"..."} in obs field order, no whitespace -- shared by both basic.ini and hotkey-frontend json serialization below.
fn ordered_combo_json(combo: &Map<String, Value>) -> Result<String, SetupError> {
    let mut out = String::from("{");
    let mut first = true;
    for &mod_name in HOTKEY_MODIFIERS_ORDER {
        if combo.get(mod_name).and_then(Value::as_bool) == Some(true) {
            if !first {
                out.push(',');
            }
            out.push('"');
            out.push_str(mod_name);
            out.push_str("\":true");
            first = false;
        }
    }
    if !first {
        out.push(',');
    }
    let Some(key) = combo.get("key").and_then(Value::as_str) else {
        return Err(SetupError::plain(setup_locale::message(
            "setup.hotkeyKeyMustBeAString",
            &[],
        )));
    };
    out.push_str("\"key\":");
    out.push_str(&serde_json::to_string(key).unwrap());
    out.push('}');
    Ok(out)
}

fn bindings_json(
    combo: Option<&Map<String, Value>>,
    extra: Option<&Map<String, Value>>,
) -> Result<String, SetupError> {
    let mut list = Vec::new();
    if let Some(c) = combo
        && c.contains_key("key")
    {
        list.push(ordered_combo_json(c)?);
    }
    if let Some(e) = extra
        && e.contains_key("key")
    {
        let second = ordered_combo_json(e)?;
        if !list.contains(&second) {
            list.push(second);
        }
    }
    Ok(list.join(","))
}

// the json obs writes for ReplayBuffer and for a frontend hotkey such as OBSBasic.StartRecording, with the extra binding of the settings as a second entry, the way the helper writes them; the same combo twice is written once, and only true-valued modifiers are emitted
pub fn to_basic_ini_value(
    combo: Option<&Map<String, Value>>,
    extra: Option<&Map<String, Value>>,
) -> Result<String, SetupError> {
    Ok(format!("{{\"ReplayBuffer.Save\":[{}]}}", bindings_json(combo, extra)?))
}

pub fn to_obs_hotkey_value(
    combo: Option<&Map<String, Value>>,
    extra: Option<&Map<String, Value>>,
) -> Result<String, SetupError> {
    Ok(format!("{{\"bindings\":[{}]}}", bindings_json(combo, extra)?))
}

// the clip keybind the bundled basic.ini ships with.
pub fn default_combo() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("key".into(), json!(DEFAULT_CLIP_KEY));
    m
}
