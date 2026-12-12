// common win32 string, path, and window-chrome helpers shared across replaykit-helper, replaykit-setup, replaykit-share-window, and xtask
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DwmSetWindowAttribute,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, MOVE_FILE_FLAGS,
    MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};
use windows::core::PCWSTR;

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

pub fn is_reparse_point(path: &Path) -> bool {
    let w = to_wide_path(path);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

// moves a file without overwriting an existing destination (unlike std::fs::rename on Windows)
pub fn move_file_no_clobber(from: &Path, to: &Path) -> io::Result<()> {
    let src = to_wide_path(from);
    let dst = to_wide_path(to);
    unsafe {
        MoveFileExW(
            PCWSTR(src.as_ptr()),
            PCWSTR(dst.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|_| io::Error::last_os_error())
}

pub fn move_file_replace(from: &Path, to: &Path) -> io::Result<()> {
    let src = to_wide_path(from);
    let dst = to_wide_path(to);
    unsafe {
        MoveFileExW(
            PCWSTR(src.as_ptr()),
            PCWSTR(dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    }
    .map_err(|_| io::Error::last_os_error())
}

// atomic write via a unique sibling temp file + sync_all + MoveFileExW(MOVEFILE_REPLACE_EXISTING)
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{base}.{pid}.{n}.tmp"));

    let write_res = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    let mut last_err = None;
    for attempt in 0..8 {
        match move_file_replace(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let code = e.raw_os_error();
                last_err = Some(e);
                if matches!(code, Some(5 | 32 | 33)) && attempt < 7 {
                    std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                    continue;
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| io::Error::other("could not replace target file")))
}

pub fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.trim().trim_end_matches('.').to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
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
        assert!(is_windows_reserved_stem("con"));
        assert!(is_windows_reserved_stem("NUL"));
        assert!(is_windows_reserved_stem("com1"));
        assert!(!is_windows_reserved_stem("clip"));
    }

    #[test]
    fn move_no_clobber_refuses_existing_target() {
        let dir = std::env::temp_dir().join(format!("rk_nocl_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let _ = fs::remove_file(&a);
        let _ = fs::remove_file(&b);
        fs::write(&a, b"first").unwrap();
        fs::write(&b, b"existing").unwrap();
        assert!(move_file_no_clobber(&a, &b).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"existing");
        assert_eq!(fs::read(&a).unwrap(), b"first");
        let c = dir.join("c.txt");
        let _ = fs::remove_file(&c);
        move_file_no_clobber(&a, &c).unwrap();
        assert_eq!(fs::read(&c).unwrap(), b"first");
        let _ = fs::remove_dir_all(&dir);
    }
}
