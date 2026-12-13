// standalone borderless WebView2 update window (--update-window) without WinForms
use crate::log;
use crate::shared::windows_env;
use crate::shared_values::WINDOW_LAYOUT_UPDATE_TITLE;
use crate::state::constants;
use crate::update::updater;
use crate::win32;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Settings3,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    WebMessageReceivedEventHandler, WindowCloseRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, IDC_ARROW, KillTimer,
    LWA_ALPHA, LoadCursorW, MINMAXINFO, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SW_SHOW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_DESTROY, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCHITTEST, WM_SIZE, WM_SYSCOMMAND,
    WM_TIMER, WNDCLASSEXW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOPMOST, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{Interface, PCWSTR, PWSTR};

const CLIENT_CSS_W: i32 = 560;
const CLIENT_CSS_H: i32 = 336;
const WATCH_PROGRESS: &str = "watch-progress:";
const REVEAL_TIMEOUT_MS: u32 = 2500;
const REVEAL_FADE_STEP_MS: u32 = 16;
const REVEAL_FADE_STEP_ALPHA: i32 = 46; // ~0.18 * 255
const TIMER_REVEAL_DEADLINE: usize = 1;
const TIMER_REVEAL_FADE: usize = 2;
const TIMER_PROGRESS: usize = 3;

struct WindowState {
    hwnd: HWND,
    width: i32,
    height: i32,
    revealed: bool,
    alpha: u8,
    bg_rgba: (u8, u8, u8),
    endpoint: String,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    progress_attempt: String,
    progress_path: Option<std::path::PathBuf>,
    last_step: String,
}

fn write_debug(msg: &str) {
    updater::write_update_debug(&format!("update-window {msg}"));
}

fn try_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        )
    {
        return Some((r, g, b));
    }
    None
}

fn default_bg_rgb() -> (u8, u8, u8) {
    let custom = replaykit_shared::theme_engine::default_custom();
    custom
        .get("bg")
        .and_then(Value::as_str)
        .and_then(try_hex_rgb)
        .unwrap_or((0, 0, 0))
}

fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    try_hex_rgb(hex).unwrap_or_else(default_bg_rgb)
}

fn read_progress(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > 4096 {
        return None;
    }
    let mut text = String::new();
    f.read_to_string(&mut text).ok()?;
    Some(text)
}

fn is_update_page(url: &str, endpoint: &str) -> bool {
    let base = url.split(['?', '#']).next().unwrap_or("");
    base.eq_ignore_ascii_case(endpoint)
}

fn reveal(st: &Rc<RefCell<WindowState>>) {
    let hwnd = {
        let mut s = st.borrow_mut();
        if s.revealed {
            return;
        }
        s.revealed = true;
        s.hwnd
    };
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_REVEAL_DEADLINE);
    }
    win32::focus_hwnd(hwnd.0 as isize);
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_REVEAL_FADE, REVEAL_FADE_STEP_MS, None);
    }
}

pub fn run(version: &str, port: u16, bg_color: &str) -> i32 {
    let ver = version.to_string();
    let bg = bg_color.to_string();
    std::thread::Builder::new()
        .name("ReplayKit update window".into())
        .spawn(move || run_window(&ver, port, &bg))
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or(1)
}

fn run_window(version: &str, port: u16, bg_color: &str) -> i32 {
    let aumid = win32::to_wide("OBSReplayKit.UpdateWindow");
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid.as_ptr()));
    }
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let code = run_window_inner(version, port, bg_color);
    if init.is_ok() {
        unsafe { CoUninitialize(); }
    }
    code
}

fn run_window_inner(version: &str, port: u16, bg_color: &str) -> i32 {
    let profile_dir = constants::temp_root().join("update-window-profile");
    let _ = fs::create_dir_all(&profile_dir);
    let (r, g, b) = parse_hex_rgb(bg_color);
    let colorref = COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16));

    let class_name = win32::to_wide("OBSReplayKitUpdatePromptWindow");
    let title_wide = win32::to_wide(WINDOW_LAYOUT_UPDATE_TITLE);
    let hinst = unsafe { GetModuleHandleW(PCWSTR::null()).unwrap_or_default() };
    let brush = unsafe { CreateSolidBrush(colorref) };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: brush,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let style = WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU;
    let ex_style = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_APPWINDOW;
    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_wide.as_ptr()),
            style,
            0,
            0,
            CLIENT_CSS_W,
            CLIENT_CSS_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        Err(e) => {
            write_debug(&format!("CreateWindowExW failed: {e}"));
            return 1;
        }
        _ => return 1,
    };

    // compute dpi-scaled centered geometry on primary monitor work area
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let scale = if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 };
    let w = (CLIENT_CSS_W as f64 * scale).round() as i32;
    let h = (CLIENT_CSS_H as f64 * scale).round() as i32;
    let (x, y) = if let Some(mon) = windows_env::primary_monitor() {
        let area = mon.work_area;
        (area.left() + (area.width - w) / 2, area.top() + (area.height - h) / 2)
    } else {
        (100, 100)
    };

    let endpoint = format!("http://{}:{port}/update-prompt", constants::HOST_ADDR);
    let state_rc = Rc::new(RefCell::new(WindowState {
        hwnd,
        width: w,
        height: h,
        revealed: false,
        alpha: 0,
        bg_rgba: (r, g, b),
        endpoint: endpoint.clone(),
        controller: None,
        webview: None,
        progress_attempt: String::new(),
        progress_path: None,
        last_step: String::new(),
    }));
    let raw_state = Rc::into_raw(state_rc.clone());
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_state as isize);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w,
            h,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
        );
    }

    win32::enable_dwm_rounding(hwnd.0 as isize);
    if !win32::exclude_from_capture(hwnd.0 as isize) {
        log::write("update window: could not exclude it from capture");
    }
    let ico = constants::obs_icon_path();
    if ico.is_file() {
        win32::apply_window_theme(hwnd.0 as isize, Some(&ico), false);
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(Some(hwnd), TIMER_REVEAL_DEADLINE, REVEAL_TIMEOUT_MS, None);
    }

    // create WebView2 environment and controller asynchronously on this STA message loop
    let profile_w = win32::to_wide(&profile_dir.to_string_lossy());
    let ver_owned = version.to_string();
    let st_env = state_rc.clone();
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |hr, env_opt| {
            if hr.is_err() {
                write_debug(&format!("webview2 env failed: {hr:?}"));
                unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                return Ok(());
            }
            let Some(env) = env_opt else {
                unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                return Ok(());
            };
            let st_ctrl = st_env.clone();
            let ver_nav = ver_owned.clone();
            let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |hr2, ctrl_opt| {
                    if hr2.is_err() {
                        write_debug(&format!("webview2 controller failed: {hr2:?}"));
                        unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                        return Ok(());
                    }
                    let Some(ctrl) = ctrl_opt else {
                        unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                        return Ok(());
                    };
                    if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
                        let (br, bg_c, bb) = st_ctrl.borrow().bg_rgba;
                        let col = COREWEBVIEW2_COLOR { A: 255, R: br, G: bg_c, B: bb };
                        let _ = unsafe { ctrl2.SetDefaultBackgroundColor(col) };
                    }
                    let mut rc = RECT::default();
                    unsafe {
                        let _ = GetClientRect(hwnd, &mut rc);
                        let _ = ctrl.SetBounds(rc);
                        let _ = ctrl.SetIsVisible(true);
                    }
                    let Ok(core) = (unsafe { ctrl.CoreWebView2() }) else {
                        unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                        return Ok(());
                    };
                    if let Ok(settings) = unsafe { core.Settings() } {
                        unsafe {
                            let _ = settings.SetAreDefaultContextMenusEnabled(false);
                            let _ = settings.SetIsZoomControlEnabled(false);
                            let _ = settings.SetIsStatusBarEnabled(false);
                        }
                        if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
                            let _ = unsafe { s3.SetAreBrowserAcceleratorKeysEnabled(false) };
                        }
                    }

                    let mut tok1 = 0i64;
                    let close_handler = WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                        unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                        Ok(())
                    }));
                    let _ = unsafe { core.add_WindowCloseRequested(&close_handler, &mut tok1) };

                    let mut tok2 = 0i64;
                    let st_msg = st_ctrl.clone();
                    let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args_opt| {
                        let Some(args) = args_opt else { return Ok(()); };
                        let mut src_pw = PWSTR::null();
                        let src = if unsafe { args.Source(&mut src_pw) }.is_ok() {
                            take_pwstr(src_pw)
                        } else {
                            String::new()
                        };
                        let ep = st_msg.borrow().endpoint.clone();
                        if !is_update_page(&src, &ep) {
                            return Ok(());
                        }
                        let mut msg_pw = PWSTR::null();
                        if unsafe { args.TryGetWebMessageAsString(&mut msg_pw) }.is_err() {
                            return Ok(());
                        }
                        let message = take_pwstr(msg_pw);
                        if message == "drag" {
                            win32::start_window_drag(hwnd.0 as isize);
                        } else if message == "close" {
                            unsafe { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                        } else if message == "ready" {
                            reveal(&st_msg);
                        } else if let Some(attempt_id) = message.strip_prefix(WATCH_PROGRESS) {
                            if attempt_id.is_empty() {
                                unsafe { let _ = KillTimer(Some(hwnd), TIMER_PROGRESS); }
                            } else if windows_env::valid_attempt(attempt_id)
                                && updater::read_install_attempt().as_deref() == Some(attempt_id)
                                && let Ok(pp) = windows_env::update_progress_path(attempt_id)
                            {
                                {
                                    let mut s = st_msg.borrow_mut();
                                    s.progress_attempt = attempt_id.to_string();
                                    s.progress_path = Some(pp);
                                    s.last_step.clear();
                                }
                                unsafe { let _ = SetTimer(Some(hwnd), TIMER_PROGRESS, 400, None); }
                            }
                        }
                        Ok(())
                    }));
                    let _ = unsafe { core.add_WebMessageReceived(&msg_handler, &mut tok2) };

                    let mut url = st_ctrl.borrow().endpoint.clone();
                    if !ver_nav.trim().is_empty() {
                        url.push_str("?version=");
                        url.push_str(&urlencoding::encode(&ver_nav));
                    }
                    let url_w = win32::to_wide(&url);
                    let _ = unsafe { core.Navigate(PCWSTR(url_w.as_ptr())) };

                    let mut s = st_ctrl.borrow_mut();
                    s.controller = Some(ctrl);
                    s.webview = Some(core);
                    Ok(())
                },
            ));
            let _ = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) };
            Ok(())
        },
    ));
    let hr = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(profile_w.as_ptr()),
            None,
            &env_handler,
        )
    };
    if hr.is_err() {
        write_debug(&format!("CreateCoreWebView2EnvironmentWithOptions failed: {hr:?}"));
        unsafe { let _ = DestroyWindow(hwnd); }
        return 1;
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    0
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<WindowState>;
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_GETMINMAXINFO if !ptr.is_null() => {
            let st = unsafe { &*ptr }.borrow();
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let pt = POINT { x: st.width, y: st.height };
            mmi.ptMaxSize = pt;
            mmi.ptMaxTrackSize = pt;
            mmi.ptMinTrackSize = pt;
            return LRESULT(0);
        }
        WM_SYSCOMMAND => {
            let sc = wparam.0 & 0xFFF0;
            if sc == 0xF030 || sc == 0xF000 {
                return LRESULT(0);
            }
        }
        WM_SIZE if !ptr.is_null() => {
            let st = unsafe { &*ptr }.borrow();
            if let Some(ref ctrl) = st.controller {
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = ctrl.SetBounds(rc);
                }
            }
        }
        WM_TIMER if !ptr.is_null() => {
            let rc_tmp = unsafe { Rc::from_raw(ptr) };
            let st_rc = rc_tmp.clone();
            let _ = Rc::into_raw(rc_tmp);
            match wparam.0 {
                TIMER_REVEAL_DEADLINE => reveal(&st_rc),
                TIMER_REVEAL_FADE => {
                    let next = {
                        let mut s = st_rc.borrow_mut();
                        let n = (s.alpha as i32 + REVEAL_FADE_STEP_ALPHA).min(255) as u8;
                        s.alpha = n;
                        n
                    };
                    unsafe {
                        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), next, LWA_ALPHA);
                        if next == 255 {
                            let _ = KillTimer(Some(hwnd), TIMER_REVEAL_FADE);
                        }
                    }
                }
                TIMER_PROGRESS => {
                    let (wv, ep, path_opt, attempt, last) = {
                        let s = st_rc.borrow();
                        (
                            s.webview.clone(),
                            s.endpoint.clone(),
                            s.progress_path.clone(),
                            s.progress_attempt.clone(),
                            s.last_step.clone(),
                        )
                    };
                    if let (Some(core), Some(path)) = (wv, path_opt) {
                        let mut src_pw = PWSTR::null();
                        let src = if unsafe { core.Source(&mut src_pw) }.is_ok() {
                            take_pwstr(src_pw)
                        } else {
                            String::new()
                        };
                        if is_update_page(&src, &ep)
                            && let Some(next) = read_progress(&path)
                            && next != last
                            && let Ok(step) = serde_json::from_str::<Value>(&next)
                            && step.get("type").and_then(Value::as_str) == Some("step")
                        {
                            let payload = json!({
                                "type": "install-progress",
                                "attemptId": attempt,
                                "step": {
                                    "type": step.get("type"),
                                    "title": step.get("title"),
                                    "detail": step.get("detail"),
                                    "percent": step.get("percent"),
                                }
                            })
                            .to_string();
                            let w = win32::to_wide(&payload);
                            if unsafe { core.PostWebMessageAsJson(PCWSTR(w.as_ptr())) }.is_ok() {
                                st_rc.borrow_mut().last_step = next;
                            }
                        }
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_REVEAL_DEADLINE);
                let _ = KillTimer(Some(hwnd), TIMER_REVEAL_FADE);
                let _ = KillTimer(Some(hwnd), TIMER_PROGRESS);
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            if !ptr.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let st = Rc::from_raw(ptr);
                    if let Some(ctrl) = st.borrow_mut().controller.take() {
                        let _ = ctrl.Close();
                    }
                }
            }
            unsafe { PostQuitMessage(0); }
            return LRESULT(0);
        }
        _ => {}
    }
    let res = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    if msg == WM_NCHITTEST && (10..=17).contains(&res.0) {
        return LRESULT(1);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_rgb_uses_default_custom_bg_fallback() {
        assert_eq!(parse_hex_rgb("#112233"), (0x11, 0x22, 0x33));
        assert_eq!(parse_hex_rgb("invalid"), default_bg_rgb());
        assert_eq!(default_bg_rgb(), (0x16, 0x16, 0x17));
    }
}
