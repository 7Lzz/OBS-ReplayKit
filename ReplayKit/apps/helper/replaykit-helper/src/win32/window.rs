use super::to_wide;
use super::process::is_obs_family_process;
// Win32 and COM interop for window management, job objects, processes, files, Explorer, clipboard, DPAPI, thumbnails, and icons
use crate::shared::windows_env;
use crate::shared_values::{WINDOW_LAYOUT_CLIPS_TITLE, WINDOW_LAYOUT_SETTINGS_TITLE};
use crate::state::{constants, state};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR,
    DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush,
    RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON};
use windows::Win32::UI::Shell::{
    ITaskbarList, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CopyIcon, DestroyIcon, EnumWindows, GCLP_HBRBACKGROUND,
    GWL_EXSTYLE, GWL_STYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, HICON, HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST,
    IMAGE_ICON, IsWindow, IsWindowVisible, IsZoomed, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW,
    PostMessageW, SMTO_ABORTIFHUNG, SW_HIDE, SW_MAXIMIZE, SW_RESTORE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SendMessageTimeoutW, SendMessageW, SetClassLongPtrW, SetForegroundWindow,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, ShowWindowAsync,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_GETICON, WM_NCACTIVATE, WM_NCLBUTTONDOWN, WM_SETICON,
    WM_THEMECHANGED, WS_CAPTION, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR};

const DWMWCP_ROUND: i32 = 2;
const DWMWA_COLOR_DEFAULT: i32 = -1;
const DEFAULT_CAPTION_COLOR: i32 = 0x00261F1D;
const DEFAULT_BORDER_COLOR: i32 = 0x004D403C;
const DEFAULT_TEXT_COLOR: i32 = 0x00FFFFFF;

pub fn enumerate_top_level_windows() -> Vec<isize> {
    let mut list: Vec<isize> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
        v.push(hwnd.0 as isize);
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut list as *mut Vec<isize> as isize));
    }
    list
}

pub fn get_window_title(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
    if len <= 0 {
        return String::new();
    }
    OsString::from_wide(&buf[..len as usize]).to_string_lossy().into_owned()
}

pub fn is_window(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}

pub fn is_window_visible(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() }
}

pub fn window_owner_pid(hwnd: isize) -> u32 {
    if !is_window(hwnd) {
        return 0;
    }
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    if tid == 0 { 0 } else { pid }
}

pub fn obs_main_window() -> isize {
    state()
        .obs_main_window_hwnd
        .load(std::sync::atomic::Ordering::Relaxed) as isize
}

pub fn close_obs_window(hwnd: isize, pid: u32) -> bool {
    if pid == 0 || window_owner_pid(hwnd) != pid {
        return false;
    }
    unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() }
}

pub fn window_with_title_exists(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        if get_window_title(hwnd).eq_ignore_ascii_case(title) {
            return true;
        }
    }
    false
}

pub fn focus_window_by_exact_title(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        if get_window_title(hwnd).eq_ignore_ascii_case(title) {
            return focus_hwnd(hwnd);
        }
    }
    false
}

fn with_taskbar_list<F: FnOnce(&ITaskbarList)>(f: F) {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(list) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && list.HrInit().is_ok()
        {
            f(&list);
        }
        if init.is_ok() {
            CoUninitialize();
        }
    }
}

pub fn add_taskbar_tab(hwnd: isize) {
    with_taskbar_list(|list| unsafe {
        let _ = list.AddTab(HWND(hwnd as *mut _));
    });
}

pub fn remove_taskbar_tab(hwnd: isize) {
    with_taskbar_list(|list| unsafe {
        let _ = list.DeleteTab(HWND(hwnd as *mut _));
    });
}

pub fn close_windows_by_title(title_prefixes: &[&str], require_owner_pid: u32, remove_tab: bool) -> i32 {
    let mut closed = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let title_lower = title.to_ascii_lowercase();
        let matches = title_prefixes.iter().any(|p| {
            let pl = p.to_ascii_lowercase();
            title_lower == pl || title_lower.starts_with(&pl) || title_lower.ends_with(&pl)
        });
        if !matches {
            continue;
        }
        if require_owner_pid != 0 {
            let owner = window_owner_pid(hwnd);
            if owner != require_owner_pid && !is_obs_family_process(owner) {
                continue;
            }
        }
        if remove_tab {
            remove_taskbar_tab(hwnd);
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        closed += 1;
    }
    closed
}

pub fn list_sign_in_windows(require_owner_pid: u32, hide_google: bool, overlay_google: bool) -> String {
    let mut google_hwnd = 0isize;
    let mut streamable_hwnd = 0isize;
    let mut entries = Vec::new();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        if require_owner_pid != 0 {
            let owner = window_owner_pid(hwnd);
            if owner != require_owner_pid && !is_obs_family_process(owner) {
                continue;
            }
        }
        let lower = title.to_ascii_lowercase();
        let is_google =
            lower.contains("sign in - google accounts") || lower.contains("accounts.google.com");
        let is_streamable =
            lower.contains("streamable.com") || lower == "about:blank" || lower.contains("sign in");
        if !is_google && !is_streamable {
            continue;
        }
        entries.push(serde_json::json!({
            "title": title,
            "hwnd": hwnd as i64,
            "google": is_google,
            "streamable": is_streamable,
        }));
        if is_google && google_hwnd == 0 {
            google_hwnd = hwnd;
        }
        if is_streamable && streamable_hwnd == 0 {
            streamable_hwnd = hwnd;
        }
    }
    unsafe {
        if hide_google && google_hwnd != 0 {
            let _ = ShowWindow(HWND(google_hwnd as *mut _), SW_HIDE);
        }
        if overlay_google && google_hwnd != 0 && streamable_hwnd != 0 {
            let mut target = RECT::default();
            if GetWindowRect(HWND(streamable_hwnd as *mut _), &mut target).is_ok() {
                let w = (target.right - target.left).max(320);
                let h = (target.bottom - target.top).max(320);
                let _ = SetWindowPos(
                    HWND(google_hwnd as *mut _),
                    None,
                    target.left,
                    target.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    serde_json::Value::Array(entries).to_string()
}

pub fn load_icon_pair(icon_path: &Path) -> Option<(isize, isize)> {
    if !icon_path.is_file() {
        return None;
    }
    let wide = to_wide(&icon_path.to_string_lossy());
    unsafe {
        let small = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            16,
            16,
            LR_LOADFROMFILE,
        )
        .ok()
        .map(|h| h.0 as isize)
        .unwrap_or(0);
        let big = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            32,
            32,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        )
        .ok()
        .map(|h| h.0 as isize)
        .unwrap_or(0);
        if small == 0 && big == 0 {
            None
        } else {
            Some((small, big))
        }
    }
}

fn destroy_icon(h: isize) {
    if h != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(h as *mut _));
        }
    }
}

fn send_icons(hwnd: isize, small: isize, big: isize) {
    unsafe {
        let mut res = 0usize;
        if small != 0 {
            let _ = SendMessageTimeoutW(
                HWND(hwnd as *mut _),
                WM_SETICON,
                WPARAM(0),
                LPARAM(small),
                SMTO_ABORTIFHUNG,
                1500,
                Some(&mut res),
            );
        }
        if big != 0 {
            let _ = SendMessageTimeoutW(
                HWND(hwnd as *mut _),
                WM_SETICON,
                WPARAM(1),
                LPARAM(big),
                SMTO_ABORTIFHUNG,
                1500,
                Some(&mut res),
            );
        }
    }
}

#[derive(Default)]
struct IconState {
    style_small: isize,
    style_big: isize,
    obs_captured: bool,
    obs_orig_small: isize,
    obs_orig_big: isize,
    obs_owned_small: isize,
    obs_owned_big: isize,
    rk_owned_small: isize,
    rk_owned_big: isize,
}

fn icon_state() -> &'static Mutex<IconState> {
    static ICON_STATE: OnceLock<Mutex<IconState>> = OnceLock::new();
    ICON_STATE.get_or_init(|| Mutex::new(IconState::default()))
}

// owns a stable icon pair for styled windows; WM_SETICON does not copy, so the pair stays alive until the next style replaces it
fn resolve_style_icons(icon_path: Option<&Path>) -> (isize, isize) {
    let Some(p) = icon_path.filter(|p| p.is_file()) else {
        return (0, 0);
    };
    let Some((s, b)) = load_icon_pair(p) else {
        return (0, 0);
    };
    let mut st = icon_state().lock().unwrap_or_else(|e| e.into_inner());
    let (old_s, old_b) = (st.style_small, st.style_big);
    st.style_small = s;
    st.style_big = b;
    if old_s != 0 && old_s != s && old_s != b {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != s && old_b != b && old_b != old_s {
        destroy_icon(old_b);
    }
    (s, b)
}

// dark-mode DWM attrs + custom title/border/text colors + WM_SETICON, forcing a WM_THEMECHANGED -> reapply DWM attrs -> WM_NCACTIVATE toggle -> SetWindowPos(FRAMECHANGED) -> RedrawWindow sequence to defeat CEF's non-client repaint race
#[allow(clippy::too_many_arguments)]
fn apply_window_theme_core(
    hwnd: isize,
    h16: isize,
    h32: isize,
    taskbar: bool,
    caption: i32,
    border: i32,
    text: i32,
    dark: bool,
) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hw = HWND(hwnd as *mut _);
        replaykit_shared::win32_common::apply_window_chrome_colors(hw, caption, border, text, dark);
        if h16 != 0 {
            let _ = SendMessageW(hw, WM_SETICON, Some(WPARAM(0)), Some(LPARAM(h16)));
        }
        if h32 != 0 {
            let _ = SendMessageW(hw, WM_SETICON, Some(WPARAM(1)), Some(LPARAM(h32)));
        }
        if taskbar {
            add_taskbar_tab(hwnd);
        }
        let _ = SendMessageW(hw, WM_THEMECHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
        replaykit_shared::win32_common::apply_window_chrome_colors(hw, caption, border, text, dark);
        let _ = SendMessageW(hw, WM_NCACTIVATE, Some(WPARAM(0)), Some(LPARAM(0)));
        let _ = SendMessageW(hw, WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(0)));
        let _ = SetWindowPos(
            hw,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        let _ = RedrawWindow(Some(hw), None, None, RDW_INVALIDATE | RDW_UPDATENOW | RDW_FRAME);
    }
}

pub fn apply_window_theme_colors(
    hwnd: isize,
    icon_path: Option<&Path>,
    taskbar: bool,
    caption: i32,
    border: i32,
    text: i32,
    dark: bool,
) {
    if hwnd == 0 {
        return;
    }
    let (h16, h32) = resolve_style_icons(icon_path);
    apply_window_theme_core(hwnd, h16, h32, taskbar, caption, border, text, dark);
}

pub fn apply_window_theme(hwnd: isize, icon_path: Option<&Path>, taskbar: bool) {
    let (caption, border, text, dark) = crate::hooks::window_theme_colors()
        .unwrap_or((DEFAULT_CAPTION_COLOR, DEFAULT_BORDER_COLOR, DEFAULT_TEXT_COLOR, true));
    apply_window_theme_colors(hwnd, icon_path, taskbar, caption, border, text, dark);
}

// styles the visible OBS-family windows whose title contains needle and returns how many matched
pub fn style_window(needle: &str, icon_path: Option<&Path>, taskbar: bool) -> i32 {
    let needle_lower = needle.to_ascii_lowercase();
    let (caption, border, text, dark) = crate::hooks::window_theme_colors()
        .unwrap_or((DEFAULT_CAPTION_COLOR, DEFAULT_BORDER_COLOR, DEFAULT_TEXT_COLOR, true));
    let (h16, h32) = resolve_style_icons(icon_path);
    let mut matched = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() || !title.to_ascii_lowercase().contains(&needle_lower) {
            continue;
        }
        apply_window_theme_core(hwnd, h16, h32, taskbar, caption, border, text, dark);
        matched += 1;
    }
    matched
}

fn sign_in_styled_titles() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn style_sign_in_windows(icon_path: Option<&Path>) {
    let mut pending = Vec::new();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let lower = title.to_ascii_lowercase();
        if !lower.contains("streamable")
            && !lower.contains("accounts.google.com")
            && !lower.contains("google accounts")
        {
            continue;
        }
        let mut set = sign_in_styled_titles().lock().unwrap_or_else(|e| e.into_inner());
        if set.insert(lower) {
            pending.push(title);
        }
    }
    for t in pending {
        style_window(&t, icon_path, true);
    }
}

pub fn reset_sign_in_window_style_cache() {
    sign_in_styled_titles().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub fn set_obs_window_icon(obs_main_hwnd: isize, icon_path: &str) {
    if !is_window(obs_main_hwnd) {
        return;
    }
    let mut st = icon_state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.obs_captured {
        unsafe {
            st.obs_orig_small =
                SendMessageW(HWND(obs_main_hwnd as *mut _), WM_GETICON, Some(WPARAM(0)), Some(LPARAM(0))).0;
            st.obs_orig_big =
                SendMessageW(HWND(obs_main_hwnd as *mut _), WM_GETICON, Some(WPARAM(1)), Some(LPARAM(0))).0;
        }
        st.obs_captured = true;
    }
    let loaded = if icon_path.is_empty() {
        None
    } else {
        load_icon_pair(Path::new(icon_path))
    };
    let (small, big, custom) = match loaded {
        Some((s, b)) => {
            let use_s = if s != 0 { s } else { b };
            let use_b = if b != 0 { b } else { s };
            send_icons(obs_main_hwnd, use_s, use_b);
            (s, b, true)
        }
        None => {
            send_icons(obs_main_hwnd, st.obs_orig_small, st.obs_orig_big);
            (0, 0, false)
        }
    };
    let (old_s, old_b) = (st.obs_owned_small, st.obs_owned_big);
    st.obs_owned_small = if custom { small } else { 0 };
    st.obs_owned_big = if custom { big } else { 0 };
    if old_s != 0 && old_s != small && old_s != big {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != small && old_b != big && old_b != old_s {
        destroy_icon(old_b);
    }
}

pub fn find_replaykit_settings_window() -> isize {
    let needle = WINDOW_LAYOUT_SETTINGS_TITLE.to_ascii_lowercase();
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        if get_window_title(hwnd).to_ascii_lowercase().contains(&needle) {
            return hwnd;
        }
    }
    0
}

pub fn set_replaykit_window_icons(icon_path: &str) {
    let mut st = icon_state().lock().unwrap_or_else(|e| e.into_inner());
    let loaded = if !icon_path.is_empty() {
        load_icon_pair(Path::new(icon_path))
    } else {
        None
    }
    .or_else(|| load_icon_pair(&constants::obs_icon_path()));
    let Some((small, big)) = loaded else {
        return;
    };
    let use_s = if small != 0 { small } else { big };
    let use_b = if big != 0 { big } else { small };
    let mut hit = 0;
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() || !title.to_ascii_lowercase().contains("replaykit") {
            continue;
        }
        if title.eq_ignore_ascii_case(WINDOW_LAYOUT_CLIPS_TITLE)
            || title.eq_ignore_ascii_case(WINDOW_LAYOUT_SETTINGS_TITLE)
        {
            continue;
        }
        send_icons(hwnd, use_s, use_b);
        hit += 1;
    }
    let (old_s, old_b) = (st.rk_owned_small, st.rk_owned_big);
    st.rk_owned_small = if hit > 0 { small } else { 0 };
    st.rk_owned_big = if hit > 0 { big } else { 0 };
    if old_s != 0 && old_s != small && old_s != big {
        destroy_icon(old_s);
    }
    if old_b != 0 && old_b != small && old_b != big && old_b != old_s {
        destroy_icon(old_b);
    }
    if hit == 0 {
        destroy_icon(small);
        if big != small {
            destroy_icon(big);
        }
    }
}

pub fn focus_hwnd(hwnd: isize) -> bool {
    if !is_window(hwnd) {
        return false;
    }
    unsafe {
        let hw = HWND(hwnd as *mut _);
        if IsZoomed(hw).as_bool() {
            let _ = ShowWindowAsync(hw, SW_RESTORE);
        } else {
            let _ = ShowWindow(hw, SW_RESTORE);
        }
        let cur_thread = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_thread = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached = fg_thread != 0
            && fg_thread != cur_thread
            && AttachThreadInput(cur_thread, fg_thread, true).as_bool();
        let topmost = (GetWindowLongPtrW(hw, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        let _ = BringWindowToTop(hw);
        let _ = SetWindowPos(hw, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        if !topmost {
            let _ = SetWindowPos(hw, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
        let _ = SetForegroundWindow(hw);
        if attached {
            let _ = AttachThreadInput(cur_thread, fg_thread, false);
        }
        GetForegroundWindow() == hw
    }
}

pub fn raise_own_dialog(title_contains: &str, timeout_ms: u64) {
    let my_pid = unsafe { GetCurrentProcessId() };
    let needle = title_contains.to_ascii_lowercase();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut attempts = 0;
    while Instant::now() < deadline && attempts < 6 {
        let mut dlg = 0isize;
        for hwnd in enumerate_top_level_windows() {
            if !is_window_visible(hwnd) {
                continue;
            }
            if window_owner_pid(hwnd) != my_pid {
                continue;
            }
            if get_window_title(hwnd).to_ascii_lowercase().contains(&needle) {
                dlg = hwnd;
                break;
            }
        }
        if dlg != 0 {
            attempts += 1;
            if focus_hwnd(dlg) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(70));
    }
}

pub fn find_obs_window(needle: &str) -> isize {
    let lower = needle.to_ascii_lowercase();
    let prefix = format!("{lower} ");
    for hwnd in enumerate_top_level_windows() {
        if !is_window_visible(hwnd) {
            continue;
        }
        let owner = window_owner_pid(hwnd);
        if !is_obs_family_process(owner) {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        let tl = title.to_ascii_lowercase();
        if tl == lower || tl.starts_with(&prefix) || tl.contains(&lower) {
            return hwnd;
        }
    }
    0
}

pub fn focus_window(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    hwnd != 0 && focus_hwnd(hwnd)
}

#[derive(Clone)]
struct FullscreenState {
    rect: RECT,
    style: isize,
    ex_style: isize,
    was_maximized: bool,
}

fn fullscreen_windows() -> &'static Mutex<HashMap<i64, FullscreenState>> {
    static MAP: OnceLock<Mutex<HashMap<i64, FullscreenState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn enter_obs_window_fullscreen(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let hw = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hw, &mut rect) }.is_err() {
        return false;
    }
    let Some(monitor) = windows_env::nearest_monitor_for_hwnd(hw) else {
        return false;
    };
    {
        let mut map = fullscreen_windows().lock().unwrap_or_else(|e| e.into_inner());
        map.entry(hwnd as i64).or_insert_with(|| FullscreenState {
            rect,
            style: unsafe { GetWindowLongPtrW(hw, GWL_STYLE) },
            ex_style: unsafe { GetWindowLongPtrW(hw, GWL_EXSTYLE) },
            was_maximized: unsafe { IsZoomed(hw).as_bool() },
        });
    }
    let mut style = unsafe { GetWindowLongPtrW(hw, GWL_STYLE) };
    let strip = (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0) as isize;
    style &= !strip;
    unsafe {
        SetWindowLongPtrW(hw, GWL_STYLE, style);
        SetWindowPos(
            hw,
            None,
            monitor.bounds.left(),
            monitor.bounds.top(),
            monitor.bounds.width,
            monitor.bounds.height,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

pub fn exit_obs_window_fullscreen(needle: &str) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let st = {
        let mut map = fullscreen_windows().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(hwnd as i64))
    };
    let Some(st) = st else {
        return false;
    };
    let hw = HWND(hwnd as *mut _);
    unsafe {
        SetWindowLongPtrW(hw, GWL_STYLE, st.style);
        SetWindowLongPtrW(hw, GWL_EXSTYLE, st.ex_style);
        if st.was_maximized {
            let _ = ShowWindow(hw, SW_MAXIMIZE);
            return true;
        }
        SetWindowPos(
            hw,
            None,
            st.rect.left,
            st.rect.top,
            st.rect.right - st.rect.left,
            st.rect.bottom - st.rect.top,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

pub fn exclude_from_capture(hwnd: isize) -> bool {
    hwnd != 0
        && unsafe { SetWindowDisplayAffinity(HWND(hwnd as *mut _), WDA_EXCLUDEFROMCAPTURE).is_ok() }
}

pub fn enable_dwm_rounding(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hw = HWND(hwnd as *mut _);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hw,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const _ as *const _,
            4,
        );
        let border = DWMWA_COLOR_DEFAULT;
        let _ = DwmSetWindowAttribute(hw, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
    }
}

pub fn start_window_drag(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ReleaseCapture();
        let _ = SendMessageW(
            HWND(hwnd as *mut _),
            WM_NCLBUTTONDOWN,
            Some(WPARAM(HTCAPTION as usize)),
            Some(LPARAM(0)),
        );
    }
}

fn get_window_dpi_scale(hwnd: isize) -> f64 {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(HWND(hwnd as *mut _)) };
    if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 }
}

pub fn obs_main_resizable() -> bool {
    let hwnd = obs_main_window();
    if !is_window(hwnd) {
        return false;
    }
    let hw = HWND(hwnd as *mut _);
    let mut rect = RECT::default();
    if unsafe { IsZoomed(hw).as_bool() } || unsafe { GetWindowRect(hw, &mut rect) }.is_err() {
        return false;
    }
    let Some(monitor) = windows_env::nearest_monitor_for_hwnd(hw) else {
        return false;
    };
    !(rect.left <= monitor.bounds.left()
        && rect.top <= monitor.bounds.top()
        && rect.right >= monitor.bounds.right() && rect.bottom >= monitor.bounds.bottom())
}

fn resize_tracking() -> &'static Mutex<HashSet<i64>> {
    static SET: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn prime_resize_background(hwnd: isize) {
    static PRIMED: AtomicBool = AtomicBool::new(false);
    if PRIMED.swap(true, Ordering::SeqCst) {
        return;
    }
    let bg = crate::hooks::window_bg_colorref().unwrap_or(DEFAULT_CAPTION_COLOR);
    unsafe {
        let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(bg as u32));
        SetClassLongPtrW(HWND(hwnd as *mut _), GCLP_HBRBACKGROUND, brush.0 as isize);
    }
}

// spawns a background thread that polls GetAsyncKeyState(VK_LBUTTON) every 15ms (~66fps) and live-SetWindowPoses while the button stays down, clamped to [min, max] (logical pixels, scaled by window DPI); the corner tracks the cursor at the grab offset so the window never jumps. deliberately not message-based (WM_NCLBUTTONDOWN) due to cross-process timing races.
pub fn begin_resize_window(needle: &str, min_w: i32, min_h: i32, max_w: i32, max_h: i32) -> bool {
    let hwnd = find_obs_window(needle);
    if hwnd == 0 {
        return false;
    }
    let key = hwnd as i64;
    {
        let mut set = resize_tracking().lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(key) {
            return true;
        }
    }
    prime_resize_background(hwnd);
    let scale = get_window_dpi_scale(hwnd);
    let min_w = (min_w as f64 * scale).round() as i32;
    let min_h = (min_h as f64 * scale).round() as i32;
    let max_w = (max_w as f64 * scale).round() as i32;
    let max_h = (max_h as f64 * scale).round() as i32;
    let mut grab = POINT::default();
    let mut grab_rect = RECT::default();
    unsafe {
        let _ = GetCursorPos(&mut grab);
        let _ = GetWindowRect(HWND(hwnd as *mut _), &mut grab_rect);
    }
    let grab_dx = grab_rect.right - grab.x;
    let grab_dy = grab_rect.bottom - grab.y;
    std::thread::spawn(move || {
        let hw = HWND(hwnd as *mut _);
        while (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } & (0x8000u16 as i16)) != 0 {
            if !is_window(hwnd) {
                break;
            }
            let mut cursor = POINT::default();
            let mut rect = RECT::default();
            unsafe {
                let _ = GetCursorPos(&mut cursor);
                let _ = GetWindowRect(hw, &mut rect);
            }
            let w = (cursor.x + grab_dx - rect.left).clamp(min_w, max_w);
            let h = (cursor.y + grab_dy - rect.top).clamp(min_h, max_h);
            unsafe {
                let _ = SetWindowPos(hw, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        resize_tracking().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    });
    true
}


pub fn copy_icon_handle(h: isize) -> isize {
    if h == 0 {
        return 0;
    }
    unsafe { CopyIcon(HICON(h as *mut _)).map(|i| i.0 as isize).unwrap_or(0) }
}

// the version a program carries in its version resource, as major.minor.build.revision from its fixed file info
