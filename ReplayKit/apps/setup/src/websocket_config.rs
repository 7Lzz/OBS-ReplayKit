// replaykit asks obs through its own plugin, so the obs-websocket server it used to turn on is turned off, which closes the port it listened on for the whole network
use crate::config;
use crate::error::SetupError;
use crate::setup_locale;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

pub fn websocket_config_path() -> PathBuf {
    config::obs_config()
        .join("plugin_config")
        .join("obs-websocket")
        .join("config.json")
}

// keeps every other value of the config; no config means obs never ran obs-websocket, whose server is off until someone turns it on
pub fn turn_server_off(mut log: Option<&mut dyn FnMut(&str)>) -> Result<bool, SetupError> {
    let path = websocket_config_path();
    if !path.is_file() {
        return Ok(true);
    }
    // a config that cannot be read is left as it is, and the step is tried again on the next update
    let raw = fs::read_to_string(&path)?;
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let mut cfg: Value = serde_json::from_str(clean)?;
    let Some(obj) = cfg.as_object_mut() else {
        return Err(setup_locale::error("setup.websocketConfigInvalid", &[]));
    };
    if obj.get("server_enabled").and_then(Value::as_bool) == Some(false) {
        return Ok(true);
    }
    obj.insert("server_enabled".into(), json!(false));
    replaykit_shared::win32_common::write_file_atomic(
        &path,
        serde_json::to_string_pretty(&cfg)?.as_bytes(),
    )?;
    if let Some(ref mut l) = log {
        l("obs-websocket server turned off");
    }
    Ok(true)
}
