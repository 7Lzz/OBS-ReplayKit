// replaykit_settings.json schema: defaults, per-field validation/coercion, normalization, read/write,
// icon helpers, auto-game-list window-token codec, and live OBS scene item helpers
use crate::locales;
use crate::shared_values::*;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

use super::*;

pub fn convert_to_obs_window_token_part(value: &str) -> String {
    value.replace('#', "#22").replace(':', "#3A")
}

pub fn convert_from_obs_window_token_part(value: &str) -> String {
    value.replace("#3A", ":").replace("#22", "#")
}

pub fn new_obs_window_token(title: &str, class_name: &str, exe_name: &str) -> String {
    format!(
        "{}:{}:{}",
        convert_to_obs_window_token_part(title),
        convert_to_obs_window_token_part(class_name),
        convert_to_obs_window_token_part(exe_name)
    )
}

pub fn get_window_label_from_token(token: &str) -> String {
    if token.trim().is_empty() {
        return locales::message("settings.savedGameWindow", &[]);
    }
    let parts: Vec<&str> = token.splitn(3, ':').collect();
    if parts.len() < 3 {
        return locales::message("settings.savedGameWindow", &[]);
    }
    let title = convert_from_obs_window_token_part(parts[0]);
    let exe = convert_from_obs_window_token_part(parts[2]);
    if title.trim().is_empty() {
        format!("[{exe}]")
    } else {
        format!("[{exe}]: {title}")
    }
}

pub fn test_blocked_game_window_exe(exe_name: &str) -> bool {
    let exe = exe_name.trim().to_ascii_lowercase();
    if exe.is_empty() {
        return true;
    }
    const BLOCKED: &[&str] = &[
        "applicationframehost.exe",
        "discord.exe",
        "discordcanary.exe",
        "discorddevelopment.exe",
        "discordptb.exe",
        "discordsystemhelper.exe",
        "explorer.exe",
        "lockapp.exe",
        "obs.exe",
        "obs32.exe",
        "obs64.exe",
        "searchapp.exe",
        "searchhost.exe",
        "shellexperiencehost.exe",
        "startmenuexperiencehost.exe",
        "systemsettings.exe",
        "textinputhost.exe",
        "time.exe",
        "video.ui.exe",
    ];
    BLOCKED.contains(&exe.as_str()) || exe == SHARE_WINDOW_EXE_NAME.to_ascii_lowercase()
}

pub(super) fn exe_filename_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)^[^\\/:*?"<>|]+\.exe$"#).unwrap())
}

pub fn convert_from_obs_window_token(token: &str) -> Result<Option<Value>, String> {
    let raw = token.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > 512 || has_control_char(raw) {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    let parts: Vec<&str> = raw.splitn(3, ':').collect();
    if parts.len() < 3 {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    let title = convert_from_obs_window_token_part(parts[0]).trim().to_string();
    let class_name = convert_from_obs_window_token_part(parts[1]).trim().to_string();
    let exe = convert_from_obs_window_token_part(parts[2]).trim().to_string();
    if title.chars().count() > GAME_WINDOW_TITLE_MAX
        || class_name.chars().count() > GAME_WINDOW_CLASS_MAX
        || exe.chars().count() > GAME_WINDOW_EXE_MAX
        || has_control_char(&title)
        || has_control_char(&class_name)
        || has_control_char(&exe)
    {
        return Err(locales::message("settings.invalidGameWindowToken", &[]));
    }
    if !exe_filename_re().is_match(&exe) {
        return Err(locales::message("settings.invalidGameWindowExecutable", &[]));
    }
    if test_blocked_game_window_exe(&exe) {
        return Err(locales::message("settings.thatApplicationCannotBeAddedTo", &[]));
    }
    let clean_token = new_obs_window_token(&title, &class_name, &exe);
    Ok(Some(json!({
        "token": clean_token,
        "value": clean_token,
        "label": get_window_label_from_token(&clean_token),
        "title": title,
        "className": class_name,
        "exeName": exe,
    })))
}

// live OBS helpers shared across recording, overlay_live and live_apply
