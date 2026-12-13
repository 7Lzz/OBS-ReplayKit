// the look of the setup and uninstall windows: the theme stylesheet the helper keeps in the dock folder goes into the page, and the window frame takes its colours from the same tokens, so they match the rest of replaykit; with no stylesheet (a first install) or the default theme the page keeps its own :root and the frame these defaults
use crate::config;
use crate::setup_log;
use regex::Regex;
use replaykit_shared::values::THEME_SHEET_FILE_NAME;
use std::ffi::c_void;
use std::fs;
use std::sync::OnceLock;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};

// 20 = immersive dark mode (19 on pre-20H1), 34 = border colour, 35 = caption colour, 36 = caption text colour. COLORREF is 0x00bbggrr.
const DWMWA_DARK: i32 = 20;
const DWMWA_DARK_PRE20H1: i32 = 19;
const DWMWA_BORDER_COLOR: i32 = 34;
const DWMWA_CAPTION_COLOR: i32 = 35;
const DWMWA_TEXT_COLOR: i32 = 36;

// the page sits in an elevated installer, and the helper never writes markup, at-rules or urls into the sheet, so one that has any is not used
fn unsafe_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<|@|url\s*\(").unwrap())
}

const MAX_SHEET_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    // win32 COLORREF, 0x00bbggrr
    pub const fn colorref(self) -> u32 {
        ((self.b as u32) << 16) | ((self.g as u32) << 8) | (self.r as u32)
    }
}

#[derive(Clone, Debug)]
pub struct WindowTheme {
    pub css: String,
    pub window: Rgb,
    pub panel: Rgb,
    pub border: Rgb,
    pub text: Rgb,
    pub dark: bool,
}

impl Default for WindowTheme {
    fn default() -> Self {
        Self {
            css: String::new(),
            window: Rgb::new(0x1D, 0x1F, 0x26),
            panel: Rgb::new(0x27, 0x2A, 0x33),
            border: Rgb::new(0x3C, 0x40, 0x4D),
            text: Rgb::new(0xFF, 0xFF, 0xFF),
            dark: true,
        }
    }
}

impl WindowTheme {
    pub fn load() -> Self {
        let mut theme = Self::default();
        let path = config::dock_target().join(THEME_SHEET_FILE_NAME);
        let meta = match fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => return theme,
        };
        if meta.len() > MAX_SHEET_BYTES {
            setup_log::line(&format!(
                "theme sheet ignored: larger than {MAX_SHEET_BYTES} bytes"
            ));
            return theme;
        }
        let css = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                setup_log::line(&format!("theme sheet unreadable, using the default look: {e}"));
                return theme;
            }
        };
        // the default theme writes a comment only
        if !css.contains(":root{") {
            return theme;
        }
        if unsafe_re().is_match(&css) {
            setup_log::line("theme sheet ignored: it holds markup, an at-rule or a url");
            return theme;
        }

        theme.window = token(&css, "--window-solid", theme.window);
        theme.panel = token(&css, "--panel-solid", theme.panel);
        theme.border = token(&css, "--line", theme.border);
        theme.text = token(&css, "--text", theme.text);
        let light_re = Regex::new(r"(?i)color-scheme:\s*light").unwrap();
        theme.dark = !light_re.is_match(&css);
        theme.css = css;
        theme
    }

    // splice the sheet in right before </head>, where the helper puts it in the pages it serves, so it wins over the page :root
    pub fn apply_to(&self, html: &str) -> String {
        if self.css.is_empty() {
            return html.to_string();
        }
        let lower = html.to_ascii_lowercase();
        let Some(head) = lower.find("</head>") else {
            return html.to_string();
        };
        let mut out = String::with_capacity(html.len() + self.css.len() + 32);
        out.push_str(&html[..head]);
        out.push_str("<style id=\"rk-theme\">");
        out.push_str(&self.css);
        out.push_str("</style>");
        out.push_str(&html[head..]);
        out
    }
}

fn token(css: &str, name: &str, fallback: Rgb) -> Rgb {
    let pat = format!(r"(?:^|[^\w-]){}\s*:\s*#([0-9A-Fa-f]{{6}})\s*[;}}]", regex::escape(name));
    let Ok(re) = Regex::new(&pat) else {
        return fallback;
    };
    let Some(caps) = re.captures(css) else {
        return fallback;
    };
    let Ok(rgb) = u32::from_str_radix(&caps[1], 16) else {
        return fallback;
    };
    Rgb::new(((rgb >> 16) & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, (rgb & 0xFF) as u8)
}

// applies the theme caption, border, and text colours to a titled Win32 window via DWM
pub fn apply_title_bar_theme(hwnd: HWND, theme: &WindowTheme) {
    let dark: i32 = if theme.dark { 1 } else { 0 };
    let caption: u32 = theme.panel.colorref();
    let border: u32 = theme.border.colorref();
    let text: u32 = theme.text.colorref();
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_DARK),
            &dark as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_DARK_PRE20H1),
            &dark as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_CAPTION_COLOR),
            &caption as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_BORDER_COLOR),
            &border as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_TEXT_COLOR),
            &text as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}
