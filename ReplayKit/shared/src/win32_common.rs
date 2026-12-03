// common win32 string, path, and window-chrome helpers shared across replaykit-helper, replaykit-setup, replaykit-share-window, and xtask
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DwmSetWindowAttribute,
};

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn to_wide_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn to_wide_path(p: &Path) -> Vec<u16> {
    to_wide_os(p.as_os_str())
}

pub fn from_wide_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// lexical full-path normalization without resolving symlinks or adding \\?\ prefixes
pub fn normalize_full_path(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

const DWMWA_USE_IMMERSIVE_DARK_MODE_PRE20H1: i32 = 19;

pub fn apply_window_chrome_colors(hwnd: HWND, caption: i32, border: i32, text: i32, dark: bool) -> bool {
    let dark_mode: i32 = if dark { 1 } else { 0 };
    unsafe {
        let hr = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_USE_IMMERSIVE_DARK_MODE_PRE20H1),
            &dark_mode as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &caption as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            &text as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        hr.is_ok()
    }
}

pub fn apply_title_bar_colors(hwnd: HWND, caption: COLORREF, text: COLORREF, dark: bool) -> bool {
    apply_window_chrome_colors(hwnd, caption.0 as i32, caption.0 as i32, text.0 as i32, dark)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_roundtrip_and_lexical_normalize() {
        let w = to_wide_null("ReplayKit");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(from_wide_nul(&w), "ReplayKit");
        let norm = normalize_full_path(Path::new(r"C:\a\b\..\c\.\d.txt"));
        assert_eq!(norm, PathBuf::from(r"C:\a\c\d.txt"));
    }
}
