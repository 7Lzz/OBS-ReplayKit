// the fonts ReplayKit offers, one list for the subtitles of the editor and for the font of the whole interface; a font Windows does not have ships in obs-replayKit\fonts
use crate::state::constants;
use std::path::PathBuf;

// in the order the pickers show them
pub const FAMILIES: &[&str] = &[
    "Arial",
    "Bahnschrift",
    "Comic Sans MS",
    "Consolas",
    "Courier New",
    "Fredoka One",
    "Georgia",
    "Impact",
    "Segoe UI",
    "Tahoma",
    "Times New Roman",
    "Trebuchet MS",
    "Verdana",
];

pub const BUNDLED: &[(&str, &str)] = &[("Fredoka One", "FredokaOne-Regular.ttf")];

pub fn is_known(family: &str) -> bool {
    FAMILIES.contains(&family)
}

// the file ReplayKit ships for a family, or None for a font of Windows
pub fn bundled_file(family: &str) -> Option<&'static str> {
    BUNDLED.iter().find(|(k, _)| *k == family).map(|(_, v)| *v)
}

pub fn bundled_path(family: &str) -> Option<PathBuf> {
    bundled_file(family).map(|f| constants::app_fonts_dir().join(f))
}

// the plugin hands this to Qt as-is, so it takes forward slashes and carries no JSON escapes; empty for a font of Windows
pub fn native_path(family: &str) -> String {
    bundled_path(family)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

// the @font-face of every shipped font, served by the /fonts route
pub fn face_rules() -> String {
    let mut s = String::new();
    for (family, file) in BUNDLED {
        s.push_str(&format!(
            "@font-face{{font-family:\"{family}\";src:url(/fonts/{file}) format(\"truetype\");font-display:block;}}"
        ));
    }
    s
}

// the family of the interface under both names the pages read it by: --font in settings and the popups, --font_family in clips, home, the editor and the controls dock; the font of Windows stands behind it for any letter the family lacks
pub fn interface_rules(family: &str) -> Result<String, String> {
    if !is_known(family) {
        return Err(format!("Unknown interface font: {family}"));
    }
    let stack = format!("\"{family}\",system-ui,sans-serif");
    Ok(format!(
        ":root{{--font:{stack};--font_family:{stack};}}:where(button,input,select,textarea){{font-family:inherit;}}"
    ))
}
