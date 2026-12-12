// the update window, a borderless webview2 window on raw win32 that dwm rounds and shadows, kept invisible until the page says it has painted and then faded in, always on top and out of captures
use crate::settings::themes;
use crate::shared::windows_env;
use crate::shared_values::WINDOW_LAYOUT_UPDATE_TITLE;
use crate::state::constants;
use crate::update::updater;
use crate::win32;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Settings3,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler, WindowCloseRequestedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, ICON_BIG,
    ICON_SMALL, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW, MINMAXINFO, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_SHOWNOACTIVATE, SendMessageW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_CLOSE, WM_DESTROY,
    WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCHITTEST, WM_SETICON, WM_SIZE, WM_SYSCOMMAND, WM_TIMER, WNDCLASSEXW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOPMOST,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{Interface, PCWSTR, PWSTR};

// css pixels, scaled by the dpi of the window; update_prompt.html fills whatever size this gives it
const CLIENT_CSS_W: i32 = 560;
const CLIENT_CSS_H: i32 = 336;
const WATCH_PROGRESS: &str = "watch-progress:";
// the window stays transparent until the page has real content painted, and this is the backstop when the page never posts ready
const REVEAL_TIMEOUT_MS: u32 = 2500;
const REVEAL_FADE_STEP_MS: u32 = 16;
const REVEAL_FADE_STEP: f64 = 0.18;
const TIMER_REVEAL_DEADLINE: usize = 1;
const TIMER_FADE: usize = 2;
const TIMER_PROGRESS: usize = 3;

struct Ctx {
    hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    revealed: bool,
    opacity: f64,
    sized: Option<(i32, i32)>,
    endpoint: String,
    progress_attempt: Option<String>,
    progress_path: Option<PathBuf>,
    last_step: Option<String>,
}

// always on and independent of the logging switch, so a window that never showed can be diagnosed without turning logging on first
fn debug(message: &str) {
    updater::write_update_debug(&format!("update-window {message}"));
}

fn parse_color(hex: &str, fallback: (u8, u8, u8)) -> (u8, u8, u8) {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 6
        && let Ok(v) = u32::from_str_radix(h, 16)
    {
        return ((v >> 16) as u8, (v >> 8) as u8, v as u8);
    }
    if !hex.trim().is_empty() {
        debug(&format!("color parse '{hex}': not a #rrggbb colour"));
    }
    fallback
}

fn ctx_of(hwnd: HWND) -> Option<Rc<RefCell<Ctx>>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Rc<RefCell<Ctx>>;
    if ptr.is_null() { None } else { Some(unsafe { (*ptr).clone() }) }
}

fn close(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

fn set_alpha(hwnd: HWND, opacity: f64) {
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), (opacity.clamp(0.0, 1.0) * 255.0).round() as u8, LWA_ALPHA);
    }
}

// fades the already rendered page in instead of popping it in at once, the same short linear ramp the native notify button uses
fn reveal(hwnd: HWND) {
    let Some(ctx) = ctx_of(hwnd) else { return };
    let mut c = ctx.borrow_mut();
    if c.revealed {
        return;
    }
    c.revealed = true;
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_REVEAL_DEADLINE);
        SetTimer(Some(hwnd), TIMER_FADE, REVEAL_FADE_STEP_MS, None);
    }
    win32::focus_hwnd(hwnd.0 as isize);
}

fn read_progress(path: &PathBuf) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 4096 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn post_progress(hwnd: HWND) {
    let Some(ctx) = ctx_of(hwnd) else { return };
    let mut c = ctx.borrow_mut();
    let (Some(path), Some(wv)) = (c.progress_path.clone(), c.webview.clone()) else { return };
    let mut source = PWSTR::null();
    let current = if unsafe { wv.Source(&mut source) }.is_ok() { take_pwstr(source) } else { String::new() };
    if current.split(['?', '#']).next() != Some(c.endpoint.as_str()) {
        return;
    }
    let Some(next) = read_progress(&path) else { return };
    if c.last_step.as_deref() == Some(next.as_str()) {
        return;
    }
    let Ok(step) = serde_json::from_str::<Value>(&next) else { return };
    if step.get("type").and_then(Value::as_str) != Some("step") {
        return;
    }
    let message = json!({
        "type": "install-progress",
        "attemptId": c.progress_attempt,
        "step": { "type": step.get("type"), "title": step.get("title"), "detail": step.get("detail"), "percent": step.get("percent") },
    })
    .to_string();
    let wide = win32::to_wide(&message);
    if let Err(e) = unsafe { wv.PostWebMessageAsJson(PCWSTR(wide.as_ptr())) } {
        debug(&format!("progress message: {e}"));
        return;
    }
    c.last_step = Some(next);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // no title bar is drawn, while WS_THICKFRAME lets dwm round, border and shadow the window
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        // the size is pinned once laid out: no maximize growth, no half-screen edge snap
        WM_GETMINMAXINFO => {
            if let Some(ctx) = ctx_of(hwnd)
                && let Some((w, h)) = ctx.borrow().sized
            {
                let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                mmi.ptMaxSize.x = w;
                mmi.ptMaxSize.y = h;
                mmi.ptMaxTrackSize = mmi.ptMaxSize;
                mmi.ptMinTrackSize = mmi.ptMaxSize;
                return LRESULT(0);
            }
        }
        // maximize and resize from the system menu and the snap shortcuts are swallowed
        WM_SYSCOMMAND => {
            let sc = wparam.0 & 0xFFF0;
            if sc == 0xF030 || sc == 0xF000 {
                return LRESULT(0);
            }
        }
        // every resize-border hit goes back to client, so edge drags cannot resize
        WM_NCHITTEST => {
            let hit = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            if (10..=17).contains(&hit.0) {
                return LRESULT(1);
            }
            return hit;
        }
        WM_SIZE => {
            if let Some(ctx) = ctx_of(hwnd)
                && let Some(ctrl) = ctx.borrow().controller.clone()
            {
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = ctrl.SetBounds(rc);
                }
            }
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_REVEAL_DEADLINE => reveal(hwnd),
                TIMER_FADE => {
                    if let Some(ctx) = ctx_of(hwnd) {
                        let mut c = ctx.borrow_mut();
                        c.opacity += REVEAL_FADE_STEP;
                        if c.opacity >= 1.0 {
                            c.opacity = 1.0;
                            unsafe {
                                let _ = KillTimer(Some(hwnd), TIMER_FADE);
                            }
                        }
                        set_alpha(hwnd, c.opacity);
                    }
                }
                TIMER_PROGRESS => post_progress(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            if let Some(ctx) = ctx_of(hwnd)
                && let Some(ctrl) = ctx.borrow_mut().controller.take()
            {
                unsafe {
                    let _ = ctrl.Close();
                }
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn on_message(hwnd: HWND, message: &str) {
    match message {
        "drag" => win32::start_window_drag(hwnd.0 as isize),
        "close" => close(hwnd),
        "ready" => reveal(hwnd),
        m if m.starts_with(WATCH_PROGRESS) => {
            let attempt = &m[WATCH_PROGRESS.len()..];
            let Some(ctx) = ctx_of(hwnd) else { return };
            if attempt.is_empty() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_PROGRESS);
                }
            } else if windows_env::valid_attempt(attempt) && updater::read_install_attempt().as_deref() == Some(attempt) {
                let mut c = ctx.borrow_mut();
                c.progress_attempt = Some(attempt.to_string());
                c.progress_path = windows_env::update_progress_path(attempt).ok();
                c.last_step = None;
                unsafe {
                    SetTimer(Some(hwnd), TIMER_PROGRESS, 400, None);
                }
            }
        }
        _ => {}
    }
}

pub fn run(version: &str, bg_color: &str) -> i32 {
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(win32::to_wide("OBSReplayKit.UpdateWindow").as_ptr()));
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let code = match run_window(version, bg_color) {
            Ok(()) => 0,
            Err(e) => {
                debug(&format!("update window failed: {e}"));
                1
            }
        };
        if init.is_ok() {
            CoUninitialize();
        }
        code
    }
}

unsafe fn run_window(version: &str, bg_color: &str) -> Result<(), String> {
    let profile_dir = constants::temp_root().join("update-window-profile");
    std::fs::create_dir_all(&profile_dir).map_err(|e| e.to_string())?;
    let default_bg = parse_color(&themes::resolve(&Value::Null).bg, (24, 24, 27));
    let (r, g, b) = parse_color(bg_color, default_bg);

    let hinst = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class_name = win32::to_wide("OBSReplayKitUpdateWindow");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        // the colour before the page paints; dwm draws the border and the page paints the rest
        hbrBackground: unsafe { CreateSolidBrush(COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)) },
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }
    let _ = HBRUSH::default();
    // the title stays exact, since the window checks and the close-window route match on it; always on top whatever the setting says, since an update in progress must never hide behind a game or obs
    let title = win32::to_wide(WINDOW_LAYOUT_UPDATE_TITLE);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_APPWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU,
            0,
            0,
            CLIENT_CSS_W,
            CLIENT_CSS_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    // invisible until it is faded in
    set_alpha(hwnd, 0.0);
    win32::enable_dwm_rounding(hwnd.0 as isize);
    // the update prompt stays out of screenshare pickers and desktop captures
    if !win32::exclude_from_capture(hwnd.0 as isize) {
        crate::log::write("update window: could not exclude it from capture");
    }
    let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f64 / 96.0;
    let (w, h) = ((CLIENT_CSS_W as f64 * scale).round() as i32, (CLIENT_CSS_H as f64 * scale).round() as i32);
    let (x, y) = match windows_env::primary_monitor() {
        Some(m) => (m.work_area.left() + (m.work_area.width - w) / 2, m.work_area.top() + (m.work_area.height - h) / 2),
        None => (100, 100),
    };
    let endpoint = format!("{}/update-prompt", replaykit_shared::helper_endpoint::origin(replaykit_shared::helper_endpoint::current_port()));
    let ctx = Rc::new(RefCell::new(Ctx {
        hwnd,
        controller: None,
        webview: None,
        revealed: false,
        opacity: 0.0,
        sized: None,
        endpoint: endpoint.clone(),
        progress_attempt: None,
        progress_path: None,
        last_step: None,
    }));
    let ctx_ptr = Box::into_raw(Box::new(Rc::clone(&ctx)));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    ctx.borrow_mut().sized = Some((w, h));
    // the bundled icon only, since this process has no settings loaded; the taskbar button falls back to the icon of the exe anyway
    let icon = constants::obs_icon_path();
    if icon.is_file()
        && let Some((big, small)) = win32::load_icon_pair(&icon)
    {
        unsafe {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big)));
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small)));
        }
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), TIMER_REVEAL_DEADLINE, REVEAL_TIMEOUT_MS, None);
    }

    let url = if version.trim().is_empty() { endpoint.clone() } else { format!("{endpoint}?version={}", urlencoding::encode(version)) };
    let ctx_env = Rc::clone(&ctx);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env_opt| {
        let Some(env) = env_opt.filter(|_| hr.is_ok()) else {
            // never got as far as a page, so it closes invisible rather than flash an empty window
            debug(&format!("webview init failed: {hr:?}"));
            close(hwnd);
            return Ok(());
        };
        let ctx_ctrl = Rc::clone(&ctx_env);
        let url = url.clone();
        let endpoint = endpoint.clone();
        let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr2, ctrl_opt| {
            let Some(ctrl) = ctrl_opt.filter(|_| hr2.is_ok()) else {
                debug(&format!("webview init failed: {hr2:?}"));
                close(hwnd);
                return Ok(());
            };
            unsafe {
                if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
                    let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: r, G: g, B: b });
                }
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let _ = ctrl.SetBounds(rc);
                let _ = ctrl.SetIsVisible(true);
            }
            let Ok(wv) = (unsafe { ctrl.CoreWebView2() }) else {
                close(hwnd);
                return Ok(());
            };
            unsafe {
                if let Ok(settings) = wv.Settings() {
                    let _ = settings.SetAreDefaultContextMenusEnabled(false);
                    let _ = settings.SetIsZoomControlEnabled(false);
                    let _ = settings.SetIsStatusBarEnabled(false);
                    if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
                        let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
                    }
                }
            }
            {
                let mut c = ctx_ctrl.borrow_mut();
                c.controller = Some(ctrl);
                c.webview = Some(wv.clone());
            }
            // window.close() from the page lands here
            let close_handler = WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                close(hwnd);
                Ok(())
            }));
            let mut token = 0i64;
            let _ = unsafe { wv.add_WindowCloseRequested(&close_handler, &mut token) };
            // the page posts drag on mousedown over the shell, since webview2 has no -webkit-app-region, and ready once it has real content painted
            let endpoint_msg = endpoint.clone();
            let message_handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut source = PWSTR::null();
                let from = if unsafe { args.Source(&mut source) }.is_ok() { take_pwstr(source) } else { String::new() };
                if from.split(['?', '#']).next() != Some(endpoint_msg.as_str()) {
                    return Ok(());
                }
                let mut text = PWSTR::null();
                if unsafe { args.TryGetWebMessageAsString(&mut text) }.is_ok() {
                    on_message(hwnd, &take_pwstr(text));
                }
                Ok(())
            }));
            let mut token2 = 0i64;
            let _ = unsafe { wv.add_WebMessageReceived(&message_handler, &mut token2) };
            let wide = win32::to_wide(&url);
            let _ = unsafe { wv.Navigate(PCWSTR(wide.as_ptr())) };
            Ok(())
        }));
        if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) } {
            debug(&format!("webview init failed: {e}"));
            close(hwnd);
        }
        Ok(())
    }));
    let profile_w = win32::to_wide(&profile_dir.to_string_lossy());
    if let Err(e) = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), PCWSTR(profile_w.as_ptr()), None, &env_handler) } {
        debug(&format!("webview init failed: {e}"));
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = Box::from_raw(ctx_ptr);
    }
    let _ = ctx.borrow().hwnd;
    Ok(())
}
