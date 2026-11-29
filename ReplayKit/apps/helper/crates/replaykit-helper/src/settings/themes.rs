// themes: built-in presets, custom palette derivation, dock CSS, OBS .ovt generation, and pending theme apply
use crate::config;
use crate::locales;
use crate::log;
use crate::settings::obs_user_ini;
use crate::shared_values::{
    THEME_SHEET_FILE_NAME, THEME_SHEET_OBS_THEME_FILE_PREFIX, THEME_SHEET_OBS_THEME_ID_PREFIX,
};
use crate::state::constants;
use crate::win32;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const GRADIENT_TARGETS: &[&str] = &["bg", "panel", "field", "accent"];
const OFFSET_NAMES: &[&str] = &[
    "field2",
    "borderStrong",
    "muted",
    "disabled",
    "accent2",
    "success",
    "warning",
];

pub const PRESET_ORDER: &[(&str, &str)] = &[
    ("default", "OBS Default"),
    ("obs-darker", "OBS Darker"),
    ("obs-black", "OBS Black"),
    ("medal", "Medal"),
    ("discord", "Discord"),
    ("light", "Light"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GradientStop {
    pub color: String,
    pub position: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GradientSpec {
    pub kind: String,
    pub angle: i32,
    pub center_x: i32,
    pub center_y: i32,
    pub stops: Vec<GradientStop>,
}

impl GradientSpec {
    pub fn is_set(&self) -> bool {
        self.stops.len() >= 2
    }

    pub fn to_json(&self) -> Value {
        let stops: Vec<Value> = self
            .stops
            .iter()
            .map(|s| json!({ "color": s.color, "position": s.position }))
            .collect();
        json!({
            "type": self.kind,
            "angle": self.angle,
            "centerX": self.center_x,
            "centerY": self.center_y,
            "stops": Value::Array(stops),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Tokens {
    pub bg: String,
    pub panel: String,
    pub field: String,
    pub field2: String,
    pub border: String,
    pub border_strong: String,
    pub text: String,
    pub muted: String,
    pub disabled: String,
    pub accent: String,
    pub accent2: String,
    pub danger: String,
    pub success: String,
    pub warning: String,
    pub bar: String,
    pub dark: bool,
    pub offsets: Option<Map<String, Value>>,
    pub gradients: HashMap<String, GradientSpec>,
}

impl Tokens {
    pub fn bar_color(&self) -> String {
        if self.bar.is_empty() {
            derive_bar(&self.bg)
        } else {
            self.bar.clone()
        }
    }

    pub fn gradient_for(&self, target: &str) -> Option<&GradientSpec> {
        let key = target.to_ascii_lowercase();
        self.gradients.get(&key).filter(|g| g.is_set())
    }

    pub fn gradients_json(&self) -> Value {
        let mut obj = Map::new();
        for &target in GRADIENT_TARGETS {
            if let Some(spec) = self.gradient_for(target) {
                obj.insert(target.to_string(), spec.to_json());
            }
        }
        Value::Object(obj)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "bg": self.bg,
            "panel": self.panel,
            "field": self.field,
            "field2": self.field2,
            "border": self.border,
            "borderStrong": self.border_strong,
            "text": self.text,
            "muted": self.muted,
            "disabled": self.disabled,
            "accent": self.accent,
            "accent2": self.accent2,
            "danger": self.danger,
            "success": self.success,
            "warning": self.warning,
            "bar": self.bar_color(),
            "gradient": "",
            "gradients": self.gradients_json(),
            "dark": self.dark,
        })
    }

    pub fn to_seed_json(&self) -> Value {
        let offsets = match &self.offsets {
            Some(m) => Value::Object(m.clone()),
            None => Value::Object(self.seed_offsets()),
        };
        json!({
            "bg": self.bg,
            "panel": self.panel,
            "field": self.field,
            "text": self.text,
            "accent": self.accent,
            "border": self.border,
            "danger": self.danger,
            "bar": self.bar_color(),
            "gradient": "",
            "gradients": self.gradients_json(),
            "dark": self.dark,
            "offsets": offsets,
        })
    }

    fn seed_offsets(&self) -> Map<String, Value> {
        let derived = from_custom(&json!({
            "bg": self.bg,
            "panel": self.panel,
            "field": self.field,
            "text": self.text,
            "accent": self.accent,
            "border": self.border,
            "danger": self.danger,
            "dark": self.dark,
        }))
        .unwrap();
        let mut offsets = Map::new();
        record_offset(&mut offsets, "field2", &self.field2, &derived.field2);
        record_offset(&mut offsets, "borderStrong", &self.border_strong, &derived.border_strong);
        record_offset(&mut offsets, "muted", &self.muted, &derived.muted);
        record_offset(&mut offsets, "disabled", &self.disabled, &derived.disabled);
        record_offset(&mut offsets, "accent2", &self.accent2, &derived.accent2);
        record_offset(&mut offsets, "success", &self.success, &derived.success);
        record_offset(&mut offsets, "warning", &self.warning, &derived.warning);
        offsets
    }
}

fn preset_tokens(id: &str) -> Option<Tokens> {
    let make = |bar: &str,
                bg: &str,
                panel: &str,
                field: &str,
                field2: &str,
                border: &str,
                border_strong: &str,
                text: &str,
                muted: &str,
                disabled: &str,
                accent: &str,
                accent2: &str,
                danger: &str,
                success: &str,
                warning: &str,
                dark: bool| Tokens {
        bg: bg.into(),
        panel: panel.into(),
        field: field.into(),
        field2: field2.into(),
        border: border.into(),
        border_strong: border_strong.into(),
        text: text.into(),
        muted: muted.into(),
        disabled: disabled.into(),
        accent: accent.into(),
        accent2: accent2.into(),
        danger: danger.into(),
        success: success.into(),
        warning: warning.into(),
        bar: bar.into(),
        dark,
        offsets: None,
        gradients: HashMap::new(),
    };
    match id.to_ascii_lowercase().as_str() {
        "default" => Some(make(
            "", "#1D1F26", "#272A33", "#3C404D", "#323540", "#3C404D", "#5B6273",
            "#FFFFFF", "#969696", "#7E828C", "#284CB8", "#476BD7", "#E33B57", "#37D247", "#E2A33B", true,
        )),
        "obs-darker" => Some(make(
            "", "#14161B", "#1B1D24", "#2A2D36", "#23252D", "#2A2D36", "#404551",
            "#FFFFFF", "#969696", "#7E828C", "#284CB8", "#476BD7", "#E33B57", "#37D247", "#E2A33B", true,
        )),
        "obs-black" => Some(make(
            "#12141A", "#0A0B0F", "#16181E", "#22242C", "#1E2028", "#282A33", "#3C3F49",
            "#FFFFFF", "#9597A1", "#696B75", "#284CB8", "#476BD7", "#E33B57", "#37D247", "#E2A33B", true,
        )),
        "medal" => Some(make(
            "#121214", "#09090B", "#18181B", "#232327", "#1C1C1F", "#27272A", "#3F3F46",
            "#FAFAFA", "#A1A1AA", "#71717A", "#BFF83E", "#CFFF53", "#EB4D55", "#01D28E", "#FFCA49", true,
        )),
        "discord" => Some(make(
            "", "#1E1F22", "#2B2D31", "#383A40", "#313338", "#3F4147", "#4E5058",
            "#DBDEE1", "#B5BAC1", "#80848E", "#5865F2", "#7984F5", "#F23F43", "#23A559", "#F0B232", true,
        )),
        "light" => Some(make(
            "", "#F2F3F5", "#FFFFFF", "#E9EBEF", "#DFE2E7", "#CDD0D6", "#B4B8C0",
            "#1A1D24", "#5C6270", "#9AA0AC", "#2F6FE8", "#5590F5", "#E23B2E", "#1E8A3C", "#C05A0B", false,
        )),
        _ => None,
    }
}

pub fn is_preset(id: &str) -> bool {
    preset_tokens(id).is_some()
}

pub fn default_custom() -> Value {
    json!({
        "bg": "#161617",
        "panel": "#1D1F26",
        "field": "#2F323C",
        "text": "#FFFFFF",
        "accent": "#284CB8",
        "border": "#3C404D",
        "danger": "#E33B57",
        "gradient": "",
        "gradients": {},
        "dark": true,
    })
}

pub fn resolve(settings: &Value) -> Tokens {
    let id = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
    if let Some(p) = preset_tokens(id) {
        return p;
    }
    if id.starts_with("user/")
        && let Some(t) = load_user_theme(id)
    {
        return t;
    }
    if id == "custom"
        && let Some(c) = settings.get("themeCustom")
        && let Some(t) = from_custom(c)
    {
        return t;
    }
    preset_tokens("default").unwrap()
}

pub fn from_custom(c: &Value) -> Option<Tokens> {
    let obj = c.as_object()?;
    let d = default_custom();
    let hex_field = |k: &str| {
        let fb = d.get(k).and_then(Value::as_str).unwrap_or("#000000");
        clean_hex(obj.get(k).and_then(Value::as_str), fb)
    };
    let bg = hex_field("bg");
    let panel = hex_field("panel");
    let field = hex_field("field");
    let text = hex_field("text");
    let accent = hex_field("accent");
    let border = hex_field("border");
    let danger = hex_field("danger");
    let dark = obj.get("dark").and_then(Value::as_bool).unwrap_or(true);
    let mut tokens = Tokens {
        field2: shift(&field, if dark { -0.06 } else { -0.04 }),
        border_strong: shift(&border, if dark { 0.16 } else { -0.16 }),
        muted: mix(&text, &bg, 0.42),
        disabled: mix(&text, &bg, 0.6),
        accent2: shift(&accent, if dark { 0.14 } else { 0.1 }),
        success: if dark { "#3BA55D" } else { "#1A7F37" }.into(),
        warning: if dark { "#E2A33B" } else { "#B45309" }.into(),
        bar: clean_optional_hex(obj.get("bar").and_then(Value::as_str)),
        bg,
        panel,
        field,
        border,
        text,
        accent,
        danger,
        dark,
        offsets: clean_offsets(obj.get("offsets")),
        gradients: HashMap::new(),
    };
    apply_offsets(&mut tokens);
    apply_gradient(obj, &mut tokens);
    Some(tokens)
}

fn clean_offsets(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let src = raw?.as_object()?;
    let mut clean = Map::new();
    for &name in OFFSET_NAMES {
        let Some(steps) = src.get(name).and_then(Value::as_array) else {
            continue;
        };
        if steps.len() != 3 {
            continue;
        }
        let mut ch = [0i64; 3];
        let mut ok = true;
        for (i, item) in steps.iter().enumerate() {
            if let Some(n) = item.as_i64()
                && (-255..=255).contains(&n)
            {
                ch[i] = n;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            clean.insert(name.to_string(), json!([ch[0], ch[1], ch[2]]));
        }
    }
    if clean.is_empty() { None } else { Some(clean) }
}

fn record_offset(offsets: &mut Map<String, Value>, name: &str, own: &str, derived: &str) {
    let (or, og, ob) = to_rgb(own);
    let (dr, dg, db) = to_rgb(derived);
    if or == dr && og == dg && ob == db {
        return;
    }
    offsets.insert(name.to_string(), json!([or - dr, og - dg, ob - db]));
}

fn step_color(hex: &str, offsets: Option<&Map<String, Value>>, name: &str) -> String {
    let Some(steps) = offsets.and_then(|m| m.get(name)).and_then(Value::as_array) else {
        return hex.to_string();
    };
    if steps.len() != 3 {
        return hex.to_string();
    }
    let (r, g, b) = to_rgb(hex);
    to_hex(
        r + steps[0].as_i64().unwrap_or(0) as i32,
        g + steps[1].as_i64().unwrap_or(0) as i32,
        b + steps[2].as_i64().unwrap_or(0) as i32,
    )
}

fn apply_offsets(t: &mut Tokens) {
    let off = t.offsets.as_ref();
    t.field2 = step_color(&t.field2, off, "field2");
    t.border_strong = step_color(&t.border_strong, off, "borderStrong");
    t.muted = step_color(&t.muted, off, "muted");
    t.disabled = step_color(&t.disabled, off, "disabled");
    t.accent2 = step_color(&t.accent2, off, "accent2");
    t.success = step_color(&t.success, off, "success");
    t.warning = step_color(&t.warning, off, "warning");
}

pub fn dock_css(t: &Tokens) -> String {
    let grey8 = shift(&t.bg, if t.dark { -0.28 } else { -0.06 });
    let grey5 = mix(&t.panel, &t.field, 0.45);
    let grey2 = mix(&t.border, &t.border_strong, 0.5);
    let page_bg = background_css(t);
    let bg_paint = paint(t, "bg", &t.bg);
    let panel_paint = paint(t, "panel", &t.panel);
    let field_paint = paint(t, "field", &t.field);
    let accent_paint = paint(t, "accent", &t.accent);
    let on_accent = on_color(&t.accent);
    let danger_deep = shift(&t.danger, if t.dark { -0.45 } else { -0.25 });

    let mut sb = String::with_capacity(2048);
    sb.push_str(&format!(
        "html,body{{background:{page_bg}!important;color:{}!important;}}",
        t.text
    ));
    sb.push_str(&format!(
        "body,.shell{{background-image:{}!important;background-attachment:fixed!important;}}",
        if t.gradient_for("bg").is_some() { page_bg.as_str() } else { "none" }
    ));
    sb.push_str(&format!(
        "html{{color-scheme:{}!important;}}",
        if t.dark { "dark" } else { "light" }
    ));
    sb.push_str(":root{");
    sb.push_str(&format!("--window-solid:{};", t.bg));
    sb.push_str(&format!("--panel-solid:{};", t.panel));
    sb.push_str(&format!("--field-solid:{};", t.field));
    sb.push_str(&format!("--selected-solid:{};", t.accent));
    sb.push_str(&format!("--grey4-solid:{};", t.field));
    sb.push_str(&format!("--grey6-solid:{};", t.panel));
    sb.push_str(&format!("--grey7-solid:{};", t.bg));
    sb.push_str(&format!("--blue3-solid:{};", t.accent));
    sb.push_str(&format!("--primary-solid:{};", t.accent));
    sb.push_str(&format!("--button_bg-solid:{};", t.field));
    sb.push_str(&format!("--window:{bg_paint};"));
    sb.push_str(&format!("--side:{panel_paint};"));
    sb.push_str(&format!("--panel:{panel_paint};"));
    sb.push_str(&format!("--field:{field_paint};"));
    sb.push_str(&format!("--field2:{};", t.field2));
    sb.push_str(&format!("--field-dark:{bg_paint};"));
    sb.push_str(&format!("--line:{};", t.border));
    sb.push_str(&format!("--line2:{};", t.border_strong));
    sb.push_str(&format!("--selected:{accent_paint};"));
    sb.push_str(&format!("--selected2:{};", t.accent2));
    sb.push_str(&format!("--text:{};", t.text));
    sb.push_str(&format!("--muted:{};", t.muted));
    sb.push_str(&format!("--disabled:{};", t.disabled));
    sb.push_str(&format!("--danger:{};", t.danger));
    sb.push_str(&format!("--danger-deep:{danger_deep};"));
    sb.push_str(&format!("--success:{};", t.success));
    sb.push_str(&format!("--warning:{};", t.warning));
    sb.push_str(&format!("--link:{};", t.accent2));
    sb.push_str(&format!("--button:{field_paint};"));
    sb.push_str(&format!("--button-hover:{};", t.border_strong));
    sb.push_str(&format!("--grey1:{};", t.border_strong));
    sb.push_str(&format!("--grey2:{grey2};"));
    sb.push_str(&format!("--grey3:{};", t.border));
    sb.push_str(&format!("--grey4:{field_paint};"));
    sb.push_str(&format!("--grey5:{grey5};"));
    sb.push_str(&format!("--grey6:{panel_paint};"));
    sb.push_str(&format!("--grey7:{bg_paint};"));
    sb.push_str(&format!("--grey8:{grey8};"));
    sb.push_str(&format!("--blue2:{};", t.accent2));
    sb.push_str(&format!("--blue3:{accent_paint};"));
    sb.push_str(&format!("--green:{};", t.success));
    sb.push_str(&format!("--red:{};", t.danger));
    sb.push_str(&format!("--amber:{};", t.warning));
    sb.push_str(&format!("--white1:{};", t.text));
    sb.push_str(&format!("--white5:{};", t.muted));
    sb.push_str(&format!("--bg_window:{bg_paint};"));
    sb.push_str(&format!("--bg_card:{grey5};"));
    sb.push_str(&format!("--card:{grey5};"));
    sb.push_str(&format!("--bg_dock:{panel_paint};"));
    sb.push_str(&format!("--text_muted:{};", t.muted));
    sb.push_str(&format!("--button_bg:{field_paint};"));
    sb.push_str(&format!("--button_bg_hover:{};", t.border));
    sb.push_str(&format!("--button_bg_down:{};", t.bg));
    sb.push_str(&format!("--button_border:{};", t.field));
    sb.push_str(&format!("--button_border_hover:{};", t.border_strong));
    sb.push_str(&format!("--primary:{accent_paint};"));
    sb.push_str(&format!("--primary_light:{};", t.accent2));
    sb.push_str(&format!("--link_accent:{};", t.accent2));
    sb.push_str(&format!("--input_bg:{field_paint};"));
    sb.push_str(&format!("--input_border:{};", t.border));
    sb.push_str(&format!("--theme-background:{page_bg};"));
    sb.push_str(&format!("--on-accent:{on_accent};"));
    sb.push_str(&format!("--on-accent-rgb:{};", rgb(&on_accent)));
    sb.push_str(&format!("--text-rgb:{};", rgb(&t.text)));
    sb.push_str(&format!("--bg-rgb:{};", rgb(&t.bg)));
    sb.push_str(&format!("--accent-rgb:{};", rgb(&t.accent)));
    sb.push_str(&format!("--danger-rgb:{};", rgb(&t.danger)));
    sb.push_str(&format!(
        "--hairline:rgba({},{});",
        rgb(&t.text),
        if t.dark { ".08" } else { ".12" }
    ));
    sb.push_str(&format!(
        "--overlay-soft:rgba({},{});",
        rgb(&t.text),
        if t.dark { ".06" } else { ".05" }
    ));
    sb.push_str(&format!(
        "--overlay-strong:rgba({},{});",
        rgb(&t.text),
        if t.dark { ".14" } else { ".10" }
    ));
    sb.push_str(&format!(
        "--shadow:rgba(0,0,0,{});",
        if t.dark { ".45" } else { ".18" }
    ));
    sb.push_str(&format!(
        "--shadow-weak:rgba(0,0,0,{});",
        if t.dark { ".28" } else { ".10" }
    ));
    sb.push('}');
    sb
}

pub fn write_dock_theme_css(settings: &Value) {
    let dock_dir = config::get_dock_dir();
    if !dock_dir.is_dir() {
        return;
    }
    let css = format!("{}\n", dock_css(&resolve(settings)));
    if let Err(e) = fs::write(dock_dir.join(THEME_SHEET_FILE_NAME), css.as_bytes()) {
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
        if let Err(e) = fs::write(&ovt_path, content.as_bytes()) {
            log::write(&format!("Themes.ApplyToObs: {e}"));
            return String::new();
        }
    }
    if let Err(e) = obs_user_ini::set("Appearance", "Theme", &obs_id) {
        log::write(&format!("Themes.ApplyToObs ini: {e}"));
        return String::new();
    }
    if let Err(e) = fs::write(pending_theme_marker(), obs_id.as_bytes()) {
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
    let id = settings.get("theme").and_then(Value::as_str).unwrap_or("default");
    let current = obs_user_ini::read("Appearance", "Theme");
    let marker = pending_theme_marker();
    if id == "default"
        && !current
            .as_deref()
            .is_some_and(|c| c.starts_with(THEME_SHEET_OBS_THEME_ID_PREFIX))
    {
        if marker.is_file() {
            let _ = fs::remove_file(&marker);
        }
        write_dock_theme_css(settings);
        return Ok(());
    }
    if apply_to_obs(settings) != "theme" {
        return Err(io::Error::other(locales::message(
            "settings.couldNotPrepareTheSelectedObs",
            &[],
        )));
    }
    apply_pending_theme();
    let expected = if id == "default" {
        String::new()
    } else {
        format!("{THEME_SHEET_OBS_THEME_ID_PREFIX}{}", slug(id))
    };
    let actual = obs_user_ini::read("Appearance", "Theme").unwrap_or_default();
    if marker.is_file() || actual != expected {
        return Err(io::Error::other(locales::message(
            "settings.theSelectedObsThemeCouldNot",
            &[],
        )));
    }
    Ok(())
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
        let _ = fs::write(&ovt, want.as_bytes());
    }
}

pub fn build_ovt(t: &Tokens, obs_id: &str, label: &str) -> String {
    let mut sb = String::with_capacity(2048);
    let clean_lbl = label.replace('\'', "");
    let extends = if t.dark {
        "com.obsproject.Yami"
    } else {
        "com.obsproject.Yami.Light"
    };
    sb.push_str("@OBSThemeMeta {\n");
    sb.push_str(&format!("    name: 'RK {clean_lbl}';\n"));
    sb.push_str(&format!("    id: '{obs_id}';\n"));
    sb.push_str(&format!("    extends: '{extends}';\n"));
    sb.push_str(&format!("    dark: '{}';\n", if t.dark { "true" } else { "false" }));
    sb.push_str("}\n\n@OBSThemeVars {\n");

    let mut v = |k: &str, val: &str| {
        sb.push_str("    ");
        sb.push_str(k);
        sb.push_str(": ");
        sb.push_str(val);
        sb.push_str(";\n");
    };
    v("--grey1", &t.border_strong);
    v("--grey2", &mix(&t.border, &t.border_strong, 0.5));
    v("--grey3", &t.border);
    v("--grey4", &t.field);
    v("--grey5", &t.field2);
    v("--grey6", &t.panel);
    v("--grey7", &t.bg);
    v("--grey8", &shift(&t.bg, if t.dark { -0.28 } else { -0.06 }));
    v("--blue1", &shift(&t.accent2, 0.16));
    v("--blue2", &t.accent2);
    v("--blue3", &t.accent);
    v("--blue4", &shift(&t.accent, -0.16));
    v("--blue5", &shift(&t.accent, -0.3));
    v("--primary", &t.accent);
    v("--primary_light", &t.accent2);
    v("--primary_lighter", &shift(&t.accent2, 0.16));
    v("--primary_dark", &shift(&t.accent, -0.16));
    v("--primary_darker", &shift(&t.accent, -0.3));
    v("--text", &t.text);
    v("--text_light", &t.text);
    v("--text_muted", &t.muted);
    v("--text_disabled", &t.disabled);
    v("--white1", &t.text);
    v("--white5", &t.muted);
    v("--red1", &shift(&t.danger, 0.14));
    v("--red2", &t.danger);
    v("--red3", &shift(&t.danger, -0.16));
    v("--green1", &shift(&t.success, 0.12));
    v("--green2", &t.success);
    v("--yellow1", &shift(&t.warning, 0.12));
    v("--yellow2", &t.warning);
    sb.push_str("}\n");

    let on_accent = on_color(&t.accent);
    if !on_accent.eq_ignore_ascii_case("#FFFFFF") {
        sb.push('\n');
        sb.push_str("QListView::item:selected, QListWidget::item:selected, QMenu::item:selected,\n");
        sb.push_str("QListView::item:selected:hover, QListWidget::item:selected:hover, QMenu::item:selected:hover,\n");
        sb.push_str("QComboBox QAbstractItemView::item:selected, QTabBar::tab:selected,\n");
        sb.push_str("QMenuBar::item:selected,\n");
        sb.push_str("QPushButton:checked, QPushButton:checked:hover, QPushButton:checked:focus,\n");
        sb.push_str("QToolButton:checked, QToolButton:checked:hover, QToolButton:checked:focus,\n");
        sb.push_str(".btn-tool:checked, .btn-tool:checked:hover, .btn-tool:checked:focus,\n");
        sb.push_str(&format!(
            ".button-primary, .button-primary:hover, .button-primary:focus {{ color: {on_accent}; }}\n"
        ));
        let outputs: Vec<String> = [
            "streamButton",
            "recordButton",
            "pauseRecordButton",
            "replayBufferButton",
            "virtualCamButton",
            "modeSwitch",
            "broadcastButton",
        ]
        .iter()
        .map(|id| format!("#{id}.state-active"))
        .collect();
        sb.push_str(&format!("{} {{ color: {on_accent}; }}\n", outputs.join(", ")));
        sb.push_str(&format!("QWidget {{ selection-color: {on_accent}; }}\n"));
        let wash = mix(&t.bg, &t.accent, 0.3);
        sb.push_str(&format!(
            "SourceTree::item:selected, SourceTree::item:selected:hover, SourceTree::item:selected:focus {{ background-color: {wash}; border-color: {}; }}\n",
            t.accent
        ));
    }

    if let Some(wg) = t.gradient_for("bg") {
        sb.push('\n');
        sb.push_str(&format!(
            "QMainWindow, QDialog {{ background: {}; }}\n",
            qt_gradient(wg)
        ));
    }
    sb
}

pub fn save_user_theme(label: &str, custom_payload: &Value, existing_id: &str) -> Option<String> {
    let t = from_custom(custom_payload)?;
    let dir = constants::user_themes_dir();
    let _ = fs::create_dir_all(&dir);
    let clean_lbl = clean_label(label);
    let name = if !existing_id.is_empty() {
        let rest = existing_id.strip_prefix("user/")?;
        let stem = Path::new(rest).file_stem()?.to_str()?.to_string();
        if stem.is_empty() || existing_id != format!("user/{stem}") {
            return None;
        }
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
    let temp = dir.join(format!("{name}.json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let text = serde_json::to_string_pretty(&j).ok()?;
    if fs::write(&temp, text.as_bytes()).is_err() {
        let _ = fs::remove_file(&temp);
        return None;
    }
    if win32::move_file_replace(&temp, &path).is_err() {
        let _ = fs::remove_file(&temp);
        return None;
    }
    Some(format!("user/{name}"))
}

pub fn load_user_theme(id: &str) -> Option<Tokens> {
    let rest = id.strip_prefix("user/")?;
    let name = Path::new(rest).file_stem()?.to_str()?;
    if name.is_empty() {
        return None;
    }
    let p = constants::user_themes_dir().join(format!("{name}.json"));
    if !p.is_file() {
        return None;
    }
    let text = fs::read_to_string(&p).ok()?;
    let j: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text)).ok()?;
    let mut tokens = from_custom(&j)?;
    tokens.field2 = clean_hex(j.get("field2").and_then(Value::as_str), &tokens.field2);
    tokens.border_strong = clean_hex(j.get("borderStrong").and_then(Value::as_str), &tokens.border_strong);
    tokens.muted = clean_hex(j.get("muted").and_then(Value::as_str), &tokens.muted);
    tokens.disabled = clean_hex(j.get("disabled").and_then(Value::as_str), &tokens.disabled);
    tokens.accent2 = clean_hex(j.get("accent2").and_then(Value::as_str), &tokens.accent2);
    tokens.success = clean_hex(j.get("success").and_then(Value::as_str), &tokens.success);
    tokens.warning = clean_hex(j.get("warning").and_then(Value::as_str), &tokens.warning);
    Some(tokens)
}

pub fn user_theme_label(file_name: &str) -> String {
    let p = constants::user_themes_dir().join(file_name);
    if let Ok(text) = fs::read_to_string(&p)
        && let Ok(j) = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        && let Some(l) = j.get("label").and_then(Value::as_str)
        && !l.trim().is_empty()
    {
        return l.to_string();
    }
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

pub fn shown_preset_label(key: &str, value: &str) -> String {
    if key == "light" {
        locales::message("settings.themeLight", &[])
    } else {
        value.to_string()
    }
}

pub fn preset_label(id: &str) -> String {
    for &(k, v) in PRESET_ORDER {
        if k == id {
            return shown_preset_label(k, v);
        }
    }
    if let Some(rest) = id.strip_prefix("user/") {
        let stem = Path::new(rest).file_stem().and_then(|s| s.to_str()).unwrap_or("");
        return user_theme_label(&format!("{stem}.json"));
    }
    id.to_string()
}

pub fn slug(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "theme".into();
    }
    let mut out = String::new();
    for c in trimmed.to_lowercase().chars() {
        out.push(if c.is_alphanumeric() { c } else { '-' });
    }
    let mut out = out.trim_matches('-').to_string();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    if out.len() > 40 {
        out = out.chars().take(40).collect::<String>().trim_matches('-').to_string();
    }
    if out.is_empty() { "theme".into() } else { out }
}

pub fn clean_optional_hex(value: Option<&str>) -> String {
    match value {
        Some(v) if !v.trim().is_empty() => clean_hex(Some(v), ""),
        _ => String::new(),
    }
}

pub fn clean_angle(value: i32) -> i32 {
    let m = value % 360;
    if m < 0 { m + 360 } else { m }
}

pub fn clean_hex(raw: Option<&str>, fallback: &str) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let mut s = if s.starts_with('#') {
        s.to_string()
    } else {
        format!("#{s}")
    };
    if s.len() == 4 {
        let b: Vec<char> = s.chars().collect();
        s = format!("#{}{}{}{}{}{}", b[1], b[1], b[2], b[2], b[3], b[3]);
    }
    if s.len() != 7 || !s[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return fallback.to_string();
    }
    s.to_ascii_uppercase()
}

fn clean_label(value: &str) -> String {
    let mut out = String::new();
    for c in value.trim().chars() {
        if !c.is_control() {
            out.push(c);
            if out.chars().count() == 40 {
                break;
            }
        }
    }
    out.trim().to_string()
}

pub fn background_css(t: &Tokens) -> String {
    paint(t, "bg", &t.bg)
}

// the CSS a token paints with: its gradient when one is set for that token, otherwise its plain colour;
// callers that need a real colour (border-color, colour arithmetic, to_colorref) must use the field directly
pub fn paint(t: &Tokens, target: &str, solid: &str) -> String {
    let Some(spec) = t.gradient_for(target) else {
        return solid.to_string();
    };
    let stops = css_stops(&spec.stops);
    if spec.kind == "radial" {
        format!("radial-gradient(circle at {}% {}%,{stops})", spec.center_x, spec.center_y)
    } else {
        format!("linear-gradient({}deg,{stops})", clean_angle(spec.angle))
    }
}

fn fmt_trim(val: f64, decimals: usize) -> String {
    let s = format!("{val:.decimals$}");
    let trimmed = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s.as_str()
    };
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn qt_gradient(spec: &GradientSpec) -> String {
    let stops = qt_stops(&spec.stops);
    if spec.kind == "radial" {
        let cx = fmt_trim(spec.center_x as f64 / 100.0, 3);
        let cy = fmt_trim(spec.center_y as f64 / 100.0, 3);
        return format!("qradialgradient(cx:{cx},cy:{cy},radius:0.75,fx:{cx},fy:{cy},{stops})");
    }
    let rad = clean_angle(spec.angle) as f64 * std::f64::consts::PI / 180.0;
    let dx = rad.sin() / 2.0;
    let dy = -rad.cos() / 2.0;
    format!(
        "qlineargradient(x1:{},y1:{},x2:{},y2:{},{stops})",
        fmt_trim(0.5 - dx, 3),
        fmt_trim(0.5 - dy, 3),
        fmt_trim(0.5 + dx, 3),
        fmt_trim(0.5 + dy, 3),
    )
}

fn apply_gradient(source: &Map<String, Value>, tokens: &mut Tokens) {
    tokens.gradients.clear();
    if let Some(map) = source.get("gradients").and_then(Value::as_object) {
        for &target in GRADIENT_TARGETS {
            if let Some(obj) = map.get(target).and_then(Value::as_object)
                && let Some(spec) = read_gradient_spec(obj, tokens)
            {
                tokens.gradients.insert(target.to_string(), spec);
            }
        }
    }
    if !tokens.gradients.contains_key("bg")
        && let Some(legacy) = read_gradient_spec(source, tokens)
    {
        tokens.gradients.insert("bg".to_string(), legacy);
    }
}

fn read_int_clamped(val: Option<&Value>, fallback: i32, min: i32, max: i32) -> i32 {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_i64().map(|v| v as i32),
        Some(Value::String(s)) => s.trim().parse::<i32>().ok(),
        _ => None,
    };
    parsed.unwrap_or(fallback).clamp(min, max)
}

fn read_gradient_spec(source: &Map<String, Value>, tokens: &Tokens) -> Option<GradientSpec> {
    let flat = source.contains_key("gradientStops")
        || source.contains_key("gradientType")
        || source.contains_key("gradient");
    let kind_raw = if flat { source.get("gradientType") } else { source.get("type") };
    let kind = if kind_raw
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("radial"))
    {
        "radial".to_string()
    } else {
        "linear".to_string()
    };
    let angle = read_int_clamped(
        if flat { source.get("gradientAngle") } else { source.get("angle") },
        135,
        0,
        359,
    );
    let center_x = read_int_clamped(
        if flat { source.get("gradientCenterX") } else { source.get("centerX") },
        50,
        0,
        100,
    );
    let center_y = read_int_clamped(
        if flat { source.get("gradientCenterY") } else { source.get("centerY") },
        50,
        0,
        100,
    );

    let mut stops = Vec::new();
    let raw_stops = if flat {
        source.get("gradientStops")
    } else {
        source.get("stops")
    };
    if let Some(arr) = raw_stops.and_then(Value::as_array) {
        for raw in arr {
            let Some(item) = raw.as_object() else { break };
            if stops.len() >= 6 {
                break;
            }
            let color = clean_optional_hex(item.get("color").and_then(Value::as_str));
            if color.is_empty() {
                continue;
            }
            let def_pos = if stops.is_empty() { 0 } else { 100 };
            let position = read_int_clamped(item.get("position"), def_pos, 0, 100);
            stops.push(GradientStop { color, position });
        }
    }
    if stops.len() < 2 && flat {
        let legacy = clean_optional_hex(source.get("gradient").and_then(Value::as_str));
        if !legacy.is_empty() {
            stops.clear();
            stops.push(GradientStop { color: tokens.bg.clone(), position: 0 });
            stops.push(GradientStop { color: legacy, position: 100 });
        }
    }
    stops.sort_by_key(|s| s.position);
    let spec = GradientSpec {
        kind,
        angle,
        center_x,
        center_y,
        stops,
    };
    if spec.is_set() { Some(spec) } else { None }
}

fn css_stops(stops: &[GradientStop]) -> String {
    stops
        .iter()
        .map(|s| format!("{} {}%", s.color, s.position))
        .collect::<Vec<_>>()
        .join(",")
}

fn qt_stops(stops: &[GradientStop]) -> String {
    stops
        .iter()
        .map(|s| format!("stop:{} {}", fmt_trim(s.position as f64 / 100.0, 2), s.color))
        .collect::<Vec<_>>()
        .join(",")
}

fn to_rgb(hex: &str) -> (i32, i32, i32) {
    let h = clean_hex(Some(hex), "#000000");
    let r = i32::from_str_radix(&h[1..3], 16).unwrap_or(0);
    let g = i32::from_str_radix(&h[3..5], 16).unwrap_or(0);
    let b = i32::from_str_radix(&h[5..7], 16).unwrap_or(0);
    (r, g, b)
}

fn to_hex(r: i32, g: i32, b: i32) -> String {
    format!("#{:02X}{:02X}{:02X}", r.clamp(0, 255), g.clamp(0, 255), b.clamp(0, 255))
}

pub fn shift(hex: &str, amt: f64) -> String {
    let (r, g, b) = to_rgb(hex);
    let t = if amt >= 0.0 { 255.0 } else { 0.0 };
    let a = amt.abs();
    to_hex(
        (r as f64 + (t - r as f64) * a).round_ties_even() as i32,
        (g as f64 + (t - g as f64) * a).round_ties_even() as i32,
        (b as f64 + (t - b as f64) * a).round_ties_even() as i32,
    )
}

pub fn mix(a_hex: &str, b_hex: &str, w: f64) -> String {
    let (ar, ag, ab) = to_rgb(a_hex);
    let (br, bg, bb) = to_rgb(b_hex);
    to_hex(
        (ar as f64 + (br - ar) as f64 * w).round_ties_even() as i32,
        (ag as f64 + (bg - ag) as f64 * w).round_ties_even() as i32,
        (ab as f64 + (bb - ab) as f64 * w).round_ties_even() as i32,
    )
}

pub fn derive_bar(bg_hex: &str) -> String {
    let (r, g, b) = to_rgb(bg_hex);
    let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let mut l = (max + min) / 2.0;
    let d = max - min;
    let mut h = 0.0;
    let mut s = 0.0;
    if d > 0.0 {
        s = d / (1.0 - (2.0 * l - 1.0).abs());
        if (max - rf).abs() < f64::EPSILON {
            h = ((gf - bf) / d) % 6.0;
        } else if (max - gf).abs() < f64::EPSILON {
            h = (bf - rf) / d + 2.0;
        } else {
            h = (rf - gf) / d + 4.0;
        }
        if h < 0.0 {
            h += 6.0;
        }
    }
    l = (l - if l < 0.5 { 0.035 } else { 0.05 }).max(0.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r1, g1, b1) = if h < 1.0 {
        (c, x, 0.0)
    } else if h < 2.0 {
        (x, c, 0.0)
    } else if h < 3.0 {
        (0.0, c, x)
    } else if h < 4.0 {
        (0.0, x, c)
    } else if h < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    to_hex(
        ((r1 + m) * 255.0).round_ties_even() as i32,
        ((g1 + m) * 255.0).round_ties_even() as i32,
        ((b1 + m) * 255.0).round_ties_even() as i32,
    )
}

pub fn to_color_ref(hex: &str) -> i32 {
    let (r, g, b) = to_rgb(hex);
    (b << 16) | (g << 8) | r
}

pub fn rgb(hex: &str) -> String {
    let (r, g, b) = to_rgb(hex);
    format!("{r}, {g}, {b}")
}

fn lin(c: i32) -> f64 {
    let s = c as f64 / 255.0;
    if s <= 0.03928 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

pub fn on_color(hex: &str) -> String {
    let (r, g, b) = to_rgb(hex);
    let lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    if lum > 0.42 { "#101014".into() } else { "#FFFFFF".into() }
}

pub fn theme_swatch(t: &Tokens) -> Value {
    json!({
        "bg": t.bg,
        "panel": t.panel,
        "accent": t.accent,
        "text": t.text,
        "background": background_css(t),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
