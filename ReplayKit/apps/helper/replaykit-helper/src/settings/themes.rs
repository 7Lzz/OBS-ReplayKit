// themes: helper-side wrappers over replaykit_shared::theme_engine for OBS .ovt generation, dock CSS, user theme storage, and pending apply
use crate::config;
use crate::locales;
use crate::log;
use crate::settings::obs_user_ini;
use crate::shared_values::{
    THEME_SHEET_FILE_NAME, THEME_SHEET_OBS_THEME_FILE_PREFIX, THEME_SHEET_OBS_THEME_ID_PREFIX,
};
use crate::state::constants;
pub use replaykit_shared::theme_engine::{
    GRADIENT_TARGETS, GradientSpec, GradientStop, PRESET_ORDER, Tokens, background_css, build_ovt,
    clean_angle, clean_hex, clean_label, clean_optional_hex, default_custom, derive_bar, dock_css,
    from_custom, is_preset, mix, on_color, paint, rgb, shift, slug, theme_swatch, to_color_ref,
};
use serde_json::Value;
use std::fs;
use std::io;
use std::path::PathBuf;

pub fn resolve(settings: &Value) -> Tokens {
    replaykit_shared::theme_engine::resolve_in(settings, &constants::user_themes_dir())
}

pub fn load_user_theme(id: &str) -> Option<Tokens> {
    replaykit_shared::theme_engine::load_user_theme_in(id, &constants::user_themes_dir())
}

pub fn user_theme_label(file_name: &str) -> String {
    replaykit_shared::theme_engine::user_theme_label_in(file_name, &constants::user_themes_dir())
}

pub fn shown_preset_label(key: &str, value: &str) -> String {
    if key == "light" {
        locales::message("settings.themeLight", &[])
    } else {
        value.to_string()
    }
}

pub fn preset_label(id: &str) -> String {
    let light = locales::message("settings.themeLight", &[]);
    replaykit_shared::theme_engine::preset_label_in(id, &constants::user_themes_dir(), &light)
}

pub fn write_dock_theme_css(settings: &Value) {
    let dock_dir = config::get_dock_dir();
    if !dock_dir.is_dir() {
        return;
    }
    let css = format!("{}\n", dock_css(&resolve(settings)));
    if let Err(e) = replaykit_shared::win32_common::write_file_atomic(
        &dock_dir.join(THEME_SHEET_FILE_NAME),
        css.as_bytes(),
    ) {
        log::write(&format!("Themes.WriteDockThemeCss: {e}"));
    }
}

pub fn dock_style_tag(settings: &Value) -> String {
    format!("<style id=\"rk-theme\">{}</style>", dock_css(&resolve(settings)))
}

pub fn window_colors(norm: &Value) -> (i32, i32, i32, bool) {
    let t = resolve(norm);
    (
        to_color_ref(&t.panel),
        to_color_ref(&t.border),
        to_color_ref(&t.text),
        t.dark,
    )
}

pub fn bg_colorref(norm: &Value) -> i32 {
    to_color_ref(&resolve(norm).bg)
}

pub fn pending_theme_marker() -> PathBuf {
    constants::obs_config_dir().join(".replaykit-theme-pending")
}

pub fn apply_to_obs(settings: &Value) -> String {
    let id = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
    let themes_dir = constants::obs_config_dir().join("themes");
    if let Err(e) = fs::create_dir_all(&themes_dir) {
        log::write(&format!("Themes.ApplyToObs: {e}"));
        return String::new();
    }
    let mut obs_id = String::new();
    if id != "default" {
        let t = resolve(settings);
        let s = slug(id);
        obs_id = format!("{THEME_SHEET_OBS_THEME_ID_PREFIX}{s}");
        let ovt_path = themes_dir.join(format!("{THEME_SHEET_OBS_THEME_FILE_PREFIX}{s}.ovt"));
        let content = build_ovt(&t, &obs_id, &preset_label(id));
        if let Err(e) = replaykit_shared::win32_common::write_file_atomic(&ovt_path, content.as_bytes()) {
            log::write(&format!("Themes.ApplyToObs: {e}"));
            return String::new();
        }
    }
    if let Err(e) = obs_user_ini::set("Appearance", "Theme", &obs_id) {
        log::write(&format!("Themes.ApplyToObs ini: {e}"));
        return String::new();
    }
    if let Err(e) = replaykit_shared::win32_common::write_file_atomic(&pending_theme_marker(), obs_id.as_bytes()) {
        log::write(&format!("Themes.ApplyToObs marker: {e}"));
    }
    write_dock_theme_css(settings);
    "theme".into()
}

pub fn apply_pending_theme() {
    let marker = pending_theme_marker();
    if !marker.is_file() {
        return;
    }
    match fs::read_to_string(&marker) {
        Ok(raw) => {
            let want = raw.trim();
            if let Err(e) = obs_user_ini::set("Appearance", "Theme", want) {
                log::write(&format!("Themes.ApplyPendingTheme: {e}"));
                return;
            }
            let _ = fs::remove_file(&marker);
            log::write(&format!(
                "Themes.ApplyPendingTheme: user.ini [Appearance] Theme={}",
                if want.is_empty() { "(cleared)" } else { want }
            ));
        }
        Err(e) => log::write(&format!("Themes.ApplyPendingTheme: {e}")),
    }
}

pub fn prepare_for_launch(settings: &Value) -> io::Result<()> {
    let light = locales::message("settings.themeLight", &[]);
    replaykit_shared::theme_engine::prepare_for_launch_in(
        settings,
        &constants::obs_config_dir(),
        &config::get_dock_dir(),
        &constants::user_themes_dir(),
        &light,
    )
    .map_err(|_| {
        io::Error::other(locales::message(
            "settings.theSelectedObsThemeCouldNot",
            &[],
        ))
    })
}

pub fn ensure_obs_in_sync(settings: &Value) {
    write_dock_theme_css(settings);
    let id = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
    let cur = obs_user_ini::read("Appearance", "Theme");
    if id == "default" {
        if cur
            .as_deref()
            .is_some_and(|c| c.starts_with(THEME_SHEET_OBS_THEME_ID_PREFIX))
        {
            let _ = obs_user_ini::set("Appearance", "Theme", "");
        }
        return;
    }
    let s = slug(id);
    let obs_id = format!("{THEME_SHEET_OBS_THEME_ID_PREFIX}{s}");
    let ovt = constants::obs_config_dir()
        .join("themes")
        .join(format!("{THEME_SHEET_OBS_THEME_FILE_PREFIX}{s}.ovt"));
    if cur.as_deref() != Some(obs_id.as_str()) || !ovt.is_file() {
        let _ = apply_to_obs(settings);
        return;
    }
    let want = build_ovt(&resolve(settings), &obs_id, &preset_label(id));
    if fs::read_to_string(&ovt).ok().as_deref() != Some(want.as_str()) {
        let _ = replaykit_shared::win32_common::write_file_atomic(&ovt, want.as_bytes());
    }
}

pub fn save_user_theme(label: &str, custom_payload: &Value, existing_id: &str) -> Option<String> {
    let t = from_custom(custom_payload)?;
    let dir = constants::user_themes_dir();
    let _ = fs::create_dir_all(&dir);
    let clean_lbl = clean_label(label);
    let name = if !existing_id.is_empty() {
        let stem = replaykit_shared::theme_engine::safe_user_theme_stem(existing_id)?.to_string();
        if !dir.join(format!("{stem}.json")).is_file() {
            return None;
        }
        stem
    } else {
        let base = slug(if clean_lbl.is_empty() { "theme" } else { &clean_lbl });
        let mut cand = base.clone();
        let mut n = 2;
        while dir.join(format!("{cand}.json")).is_file() {
            cand = format!("{base}-{n}");
            n += 1;
        }
        cand
    };
    let mut j = t.to_json();
    if let Some(obj) = j.as_object_mut() {
        obj.insert(
            "label".into(),
            Value::String(if clean_lbl.is_empty() { name.clone() } else { clean_lbl }),
        );
    }
    let path = dir.join(format!("{name}.json"));
    let text = serde_json::to_string_pretty(&j).ok()?;
    replaykit_shared::win32_common::write_file_atomic(&path, text.as_bytes()).ok()?;
    Some(format!("user/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_presets_and_color_math() {
        let def = resolve(&json!({ "theme": "default" }));
        assert_eq!(def.bg, "#1D1F26");
        assert_eq!(def.accent, "#284CB8");
        assert!(def.dark);
        assert_eq!(to_color_ref("#272A33"), 0x0033_2A27);

        let medal = resolve(&json!({ "theme": "medal" }));
        assert_eq!(medal.accent, "#BFF83E");
        assert_eq!(on_color(&medal.accent), "#101014");
        assert_eq!(on_color(&def.accent), "#FFFFFF");
        assert_eq!(medal.bar_color(), "#121214");

        let light = resolve(&json!({ "theme": "light" }));
        assert!(!light.dark);
        assert!(dock_css(&light).contains("color-scheme:light!important"));
    }

    #[test]
    fn custom_theme_gradients_and_ovt() {
        let custom = json!({
            "theme": "custom",
            "themeCustom": {
                "bg": "#101218",
                "panel": "#1a1d26",
                "field": "#2b3040",
                "text": "#ffffff",
                "accent": "#bff83e",
                "border": "#383d4d",
                "danger": "#e33b57",
                "dark": true,
                "gradients": {
                    "bg": {
                        "type": "linear",
                        "angle": 135,
                        "stops": [
                            { "color": "#101218", "position": 0 },
                            { "color": "#202430", "position": 100 }
                        ]
                    }
                }
            }
        });
        let t = resolve(&custom);
        assert!(t.gradient_for("bg").is_some());
        let css = dock_css(&t);
        assert!(css.contains("linear-gradient(135deg,#101218 0%,#202430 100%)"));
        let ovt = build_ovt(&t, "com.replaykit.theme.custom", "Custom");
        assert!(ovt.contains("extends: 'com.obsproject.Yami';"));
        assert!(ovt.contains("qlineargradient("));
        assert!(ovt.contains("selection-color: #101014;"));
    }
}
