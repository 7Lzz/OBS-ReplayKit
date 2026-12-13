// what the setup and uninstall windows share around the page they host: loading it with no way off it, the art it shows, the window icon, the dpi scale and the error log
use crate::asset_bundle;
use crate::win32;
use replaykit_shared::values::{REPLAYKIT_FOLDER_HELPER_EXE, REPLAYKIT_FOLDER_NAME};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PERMISSION_STATE_DENY, ICoreWebView2,
};
use webview2_com::{
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, PermissionRequestedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::ExtractIconW;
use windows::Win32::UI::WindowsAndMessaging::{ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON};
use windows::core::{PCWSTR, PWSTR};

pub const SETUP_INSTALLER_HTML: &str = include_str!("../setup_installer.html");
pub const UNINSTALL_PROMPT_HTML: &str = include_str!("../uninstall_prompt.html");

pub fn is_trusted(source: &str) -> bool {
    source == "about:blank"
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn load(web: &ICoreWebView2, html: &str) {
    // NavigateToString can report its encoded HTML here even though the document source is about:blank.
    let initial_uri = format!("data:text/html;charset=utf-8;base64,{}", base64_encode(html.as_bytes()));
    let initial = Cell::new(true);
    let mut nav_uri = Some(initial_uri);
    let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_, args_opt| {
        if let Some(args) = args_opt {
            let mut uri_pw = PWSTR::null();
            let uri = if unsafe { args.Uri(&mut uri_pw) }.is_ok() && !uri_pw.is_null() {
                take_pwstr(uri_pw)
            } else {
                String::new()
            };
            let allowed = initial.get()
                && (is_trusted(&uri) || nav_uri.as_deref() == Some(uri.as_str()));
            let _ = unsafe { args.SetCancel(!allowed) };
            if allowed {
                initial.set(false);
                nav_uri = None;
            }
        }
        Ok(())
    }));
    let mut tok1 = 0i64;
    let _ = unsafe { web.add_NavigationStarting(&nav_handler, &mut tok1) };

    let frame_handler = NavigationStartingEventHandler::create(Box::new(move |_, args_opt| {
        if let Some(args) = args_opt {
            let _ = unsafe { args.SetCancel(true) };
        }
        Ok(())
    }));
    let mut tok2 = 0i64;
    let _ = unsafe { web.add_FrameNavigationStarting(&frame_handler, &mut tok2) };

    let new_win_handler = NewWindowRequestedEventHandler::create(Box::new(move |_, args_opt| {
        if let Some(args) = args_opt {
            let _ = unsafe { args.SetHandled(true) };
        }
        Ok(())
    }));
    let mut tok3 = 0i64;
    let _ = unsafe { web.add_NewWindowRequested(&new_win_handler, &mut tok3) };

    let perm_handler = PermissionRequestedEventHandler::create(Box::new(move |_, args_opt| {
        if let Some(args) = args_opt {
            let _ = unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY) };
        }
        Ok(())
    }));
    let mut tok4 = 0i64;
    let _ = unsafe { web.add_PermissionRequested(&perm_handler, &mut tok4) };

    let whtml = win32::wide(html);
    let _ = unsafe { web.NavigateToString(PCWSTR(whtml.as_ptr())) };
}

// the page as the exe embeds it, with the hero art and brand icon inlined from the asset bundle, since there is no helper here to fetch them from
pub fn read(template: &str) -> String {
    let folder = format!("obs-studio/{REPLAYKIT_FOLDER_NAME}/");
    let helper_dir = Path::new(REPLAYKIT_FOLDER_HELPER_EXE)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let mut hero = bundled_data_uri(&format!("{folder}obs-custom-dock/update-art.webp"), "image/webp");
    if hero.is_empty() {
        hero = bundled_data_uri(&format!("{folder}obs-custom-dock/update-art.png"), "image/png");
    }
    let mut icon = bundled_data_uri(&format!("{folder}icons/replaykit.ico"), "image/x-icon");
    if icon.is_empty() {
        icon = bundled_data_uri(&format!("{folder}{helper_dir}/obs-replaykit.ico"), "image/x-icon");
    }
    template
        .replace("{{HERO_ART}}", &hero)
        .replace("{{BRAND_ICON}}", &icon)
}

fn data_uri_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn bundled_data_uri_from(
    index: &mut asset_bundle::ZipIndex<'_>,
    entry_path: &str,
    mime: &str,
) -> String {
    let Some(buf) = index.read_entry(entry_path) else {
        return String::new();
    };
    format!("data:{mime};base64,{}", base64_encode(&buf))
}

pub fn bundled_data_uri(entry_path: &str, mime: &str) -> String {
    let key = format!("{}|{}", entry_path.replace('\\', "/").to_ascii_lowercase(), mime);
    if let Some(cached) = data_uri_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return cached;
    }
    let Some(buf) = asset_bundle::read_bundled_entry(entry_path) else {
        return String::new();
    };
    let uri = format!("data:{mime};base64,{}", base64_encode(&buf));
    data_uri_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, uri.clone());
    uri
}

pub fn dpi_scale() -> f64 {
    let dpi = unsafe { GetDpiForSystem() };
    if (72..=480).contains(&dpi) {
        dpi as f64 / 96.0
    } else {
        1.0
    }
}

pub fn set_icon_from_exe(hwnd: HWND) {
    let exe = win32::current_exe_path();
    if exe.as_os_str().is_empty() {
        return;
    }
    let wexe = win32::wide_path(&exe);
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let hicon = ExtractIconW(Some(hinst.into()), PCWSTR(wexe.as_ptr()), 0);
        if !hicon.is_invalid() && (hicon.0 as usize) != 1 {
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(hicon.0 as isize)));
            let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(hicon.0 as isize)));
        }
    }
}

pub fn write_error_log(details: &str) {
    if let Some(dir) = win32::current_exe_path().parent() {
        let path = dir.join("OBSReplayKit-error.log");
        let _ = fs::write(path, details.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn trusts_only_about_blank() {
        assert!(is_trusted("about:blank"));
        assert!(!is_trusted("https://example.com"));
        assert!(!is_trusted(""));
    }
}
