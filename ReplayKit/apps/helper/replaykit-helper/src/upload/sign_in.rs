// Streamable sign-in window hosted on raw Win32 + webview2-com
use crate::config;
use crate::locales;
use crate::log;
use crate::shared::windows_env;
use crate::shared_values::REPLAYKIT_FOLDER_STREAMABLE_PROFILE_FOLDER;
use crate::state::{constants, state};
use crate::upload::auth;
use crate::win32;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2_2,
    ICoreWebView2Controller, ICoreWebView2CookieList,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    GetCookiesCompletedHandler, HistoryChangedEventHandler, NavigationCompletedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW, IDC_ARROW,
    IsWindowVisible, KillTimer, LoadCursorW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SW_SHOWNORMAL, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE,
    WM_DESTROY, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_MOVE, WM_MOVING, WM_SIZE, WM_TIMER,
    WNDCLASSEXW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, Interface, PCWSTR, PWSTR};

const TIMER_VISIBILITY_WATCHDOG: usize = 1;
const TIMER_SESSION_POLL: usize = 2;
const WM_APP_ME_RESULT: u32 = WM_APP + 1;
const WINDOW_W: i32 = 560;
const WINDOW_H: i32 = 760;

struct SignInGate {
    window_open: bool,
    last_error: String,
    hwnd: isize,
}

fn gate() -> &'static Mutex<SignInGate> {
    static GATE: OnceLock<Mutex<SignInGate>> = OnceLock::new();
    GATE.get_or_init(|| {
        Mutex::new(SignInGate {
            window_open: false,
            last_error: String::new(),
            hwnd: 0,
        })
    })
}

pub fn profile_directory() -> PathBuf {
    constants::user_state_dir().join(REPLAYKIT_FOLDER_STREAMABLE_PROFILE_FOLDER)
}

pub fn open_or_get_status() -> Value {
    let mut g = gate().lock().unwrap_or_else(|e| e.into_inner());
    if !g.window_open {
        g.window_open = true;
        g.last_error.clear();
        let _ = std::thread::Builder::new()
            .name("streamable-sign-in".into())
            .spawn(run_window);
    } else if g.hwnd != 0 {
        let hwnd = g.hwnd;
        win32::focus_hwnd(hwnd);
    }
    status_locked(&g)
}

pub fn get_status() -> Value {
    let g = gate().lock().unwrap_or_else(|e| e.into_inner());
    status_locked(&g)
}

pub fn clear_profile() -> bool {
    let g = gate().lock().unwrap_or_else(|e| e.into_inner());
    if g.window_open {
        return false;
    }
    let dir = profile_directory();
    if dir.exists()
        && let Err(e) = fs::remove_dir_all(&dir)
    {
        log::write(&format!("Clear Streamable profile: {e}"));
        return false;
    }
    true
}

fn status_locked(g: &SignInGate) -> Value {
    {
        let a = state().auth.lock().unwrap_or_else(|e| e.into_inner());
        if a.signed_in {
            return json!({
                "ok": true,
                "signedIn": true,
                "username": "",
                "displayName": locales::message("common.signedIn", &[]),
                "maskedUsername": constants::get_masked_identity(&a.username),
                "plan": a.plan,
                "sizeCap": a.size_cap,
                "retentionDays": a.retention_days,
            });
        }
    }
    json!({
        "ok": g.last_error.is_empty(),
        "pending": g.window_open,
        "signedIn": false,
        "message": g.last_error,
    })
}

fn set_error(msg: String) {
    log::write(&msg);
    gate().lock().unwrap_or_else(|e| e.into_inner()).last_error = msg;
}

fn set_closed() {
    let mut g = gate().lock().unwrap_or_else(|e| e.into_inner());
    g.window_open = false;
    g.hwnd = 0;
}

fn resolve_target_monitor() -> Option<windows_env::DisplayMonitor> {
    let obs_hwnd = win32::obs_main_window();
    if obs_hwnd != 0 && win32::is_window(obs_hwnd) {
        return windows_env::nearest_monitor_for_hwnd(HWND(obs_hwnd as *mut _));
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    windows_env::nearest_monitor_for_point(pt.x, pt.y)
}

pub fn resolve_settings_icon_path() -> PathBuf {
    let raw = config::read_settings_raw();
    let app_icon = raw
        .get("appIcon")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .trim();
    if app_icon == "custom" {
        let custom = raw
            .get("appIconCustomPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        if !custom.is_empty() {
            let p = PathBuf::from(custom);
            if p.is_file() {
                return p;
            }
        }
    } else if let Some(rest) = app_icon.strip_prefix("user/") {
        if let Some(fname) = std::path::Path::new(rest).file_name().and_then(|s| s.to_str()) {
            let p = constants::user_icons_dir().join(fname);
            if p.is_file() {
                return p;
            }
        }
    } else if !app_icon.is_empty() && app_icon != "default"
        && let Some(fname) = std::path::Path::new(app_icon).file_name().and_then(|s| s.to_str()) {
            let p = constants::app_icons_dir().join(fname);
            if p.is_file() {
                return p;
            }
        }
    constants::obs_icon_path()
}

fn apply_theme(hwnd: isize) {
    let icon = resolve_settings_icon_path();
    let icon_opt = if icon.is_file() { Some(icon.as_path()) } else { None };
    win32::apply_window_theme(hwnd, icon_opt, false);
}

struct MeCheckResult {
    jar: String,
    user: Option<Value>,
    rejected: bool,
}

struct WindowCtx {
    hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    last_checked_jar: Option<String>,
    checking: bool,
    poll_active: bool,
    closing: bool,
}

fn has_cookie_control(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == b'\t')
}

pub fn format_cookie_jar_entries(entries: &[CookieEntry]) -> String {
    let mut text = String::from("# Netscape HTTP Cookie File\r\n");
    for c in entries {
        let domain = c.domain.as_str();
        if !domain.eq_ignore_ascii_case("streamable.com")
            && !domain.to_ascii_lowercase().ends_with(".streamable.com")
        {
            continue;
        }
        let path = if c.path.is_empty() { "/" } else { c.path.as_str() };
        if c.name.trim().is_empty() {
            continue;
        }
        if has_cookie_control(domain)
            || has_cookie_control(path)
            || has_cookie_control(&c.name)
            || has_cookie_control(&c.value)
        {
            continue;
        }
        let expires = if !c.is_session && c.expires_unix > 0 {
            c.expires_unix
        } else {
            0
        };
        text.push_str(domain);
        text.push('\t');
        text.push_str(if domain.starts_with('.') { "TRUE" } else { "FALSE" });
        text.push('\t');
        text.push_str(path);
        text.push('\t');
        text.push_str(if c.is_secure { "TRUE" } else { "FALSE" });
        text.push('\t');
        text.push_str(&expires.to_string());
        text.push('\t');
        text.push_str(&c.name);
        text.push('\t');
        text.push_str(&c.value);
        text.push_str("\r\n");
    }
    text
}

pub struct CookieEntry {
    pub domain: String,
    pub path: String,
    pub name: String,
    pub value: String,
    pub is_secure: bool,
    pub is_session: bool,
    pub expires_unix: i64,
}

fn cookie_list_to_jar(list: &ICoreWebView2CookieList) -> String {
    let mut count = 0u32;
    if unsafe { list.Count(&mut count) }.is_err() || count == 0 {
        return String::new();
    }
    let mut entries = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Ok(cookie) = (unsafe { list.GetValueAtIndex(i) }) else {
            continue;
        };
        let mut pw = PWSTR::null();
        let domain = if unsafe { cookie.Domain(&mut pw) }.is_ok() {
            take_pwstr(pw)
        } else {
            String::new()
        };
        pw = PWSTR::null();
        let path = if unsafe { cookie.Path(&mut pw) }.is_ok() {
            take_pwstr(pw)
        } else {
            String::new()
        };
        pw = PWSTR::null();
        let name = if unsafe { cookie.Name(&mut pw) }.is_ok() {
            take_pwstr(pw)
        } else {
            String::new()
        };
        pw = PWSTR::null();
        let value = if unsafe { cookie.Value(&mut pw) }.is_ok() {
            take_pwstr(pw)
        } else {
            String::new()
        };
        let mut secure = BOOL(0);
        let _ = unsafe { cookie.IsSecure(&mut secure) };
        let mut session = BOOL(0);
        let _ = unsafe { cookie.IsSession(&mut session) };
        let mut exp = 0.0f64;
        let _ = unsafe { cookie.Expires(&mut exp) };
        let expires_unix = if !session.as_bool() && exp.is_finite() && exp > 0.0 {
            exp.trunc() as i64
        } else {
            0
        };
        entries.push(CookieEntry {
            domain,
            path,
            name,
            value,
            is_secure: secure.as_bool(),
            is_session: session.as_bool(),
            expires_unix,
        });
    }
    format_cookie_jar_entries(&entries)
}

pub fn is_authenticated_user(user: Option<&Value>) -> bool {
    let Some(obj) = user.and_then(Value::as_object) else {
        return false;
    };
    if obj.get("id").is_some_and(|v| !v.is_null()) {
        return true;
    }
    for key in ["user_name", "username", "email"] {
        if obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn trigger_session_check(ctx_rc: &Rc<RefCell<WindowCtx>>) {
    let (webview, hwnd) = {
        let mut ctx = ctx_rc.borrow_mut();
        if ctx.checking || ctx.closing {
            return;
        }
        let Some(wv) = ctx.webview.clone() else {
            return;
        };
        ctx.checking = true;
        (wv, ctx.hwnd)
    };

    let Ok(wv2) = webview.cast::<ICoreWebView2_2>() else {
        ctx_rc.borrow_mut().checking = false;
        return;
    };
    let Ok(cm) = (unsafe { wv2.CookieManager() }) else {
        ctx_rc.borrow_mut().checking = false;
        return;
    };

    let ctx_cb = Rc::clone(ctx_rc);
    let uri_w = win32::to_wide("https://streamable.com");
    let handler = GetCookiesCompletedHandler::create(Box::new(move |hr, list_opt| {
        if hr.is_err() {
            ctx_cb.borrow_mut().checking = false;
            return Ok(());
        }
        let Some(list) = list_opt else {
            ctx_cb.borrow_mut().checking = false;
            return Ok(());
        };
        let jar = cookie_list_to_jar(&list);
        {
            let mut ctx = ctx_cb.borrow_mut();
            if ctx.closing || jar.is_empty() || ctx.last_checked_jar.as_deref() == Some(jar.as_str()) {
                ctx.checking = false;
                return Ok(());
            }
        }
        let hwnd_raw = hwnd.0 as isize;
        std::thread::spawn(move || {
            let (user, rejected) = auth::invoke_streamable_me(&jar);
            let boxed = Box::new(MeCheckResult { jar, user, rejected });
            let ptr = Box::into_raw(boxed) as isize;
            unsafe {
                if PostMessageW(Some(HWND(hwnd_raw as *mut _)), WM_APP_ME_RESULT, WPARAM(0), LPARAM(ptr)).is_err() {
                    let _ = Box::from_raw(ptr as *mut MeCheckResult);
                }
            }
        });
        Ok(())
    }));

    if unsafe { cm.GetCookies(PCWSTR(uri_w.as_ptr()), &handler) }.is_err() {
        ctx_rc.borrow_mut().checking = false;
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Rc<RefCell<WindowCtx>>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let ctx_rc = unsafe { &*ptr };

    match msg {
        WM_SIZE => {
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok()
                && let Some(ref ctrl) = ctx_rc.borrow().controller
            {
                unsafe {
                    let _ = ctrl.SetBounds(rc);
                }
            }
            return LRESULT(0);
        }
        WM_MOVE | WM_MOVING => {
            if let Some(ref ctrl) = ctx_rc.borrow().controller {
                unsafe {
                    let _ = ctrl.NotifyParentWindowPositionChanged();
                }
            }
        }
        WM_ENTERSIZEMOVE => unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_SESSION_POLL);
        },
        WM_EXITSIZEMOVE => {
            if ctx_rc.borrow().poll_active && !ctx_rc.borrow().closing {
                unsafe {
                    SetTimer(Some(hwnd), TIMER_SESSION_POLL, 1500, None);
                }
            }
        }
        WM_TIMER => {
            if wparam.0 == TIMER_VISIBILITY_WATCHDOG {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_VISIBILITY_WATCHDOG);
                }
                if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    log::write("Streamable sign-in window was not visible after Shown; forcing it.");
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                    }
                    win32::focus_hwnd(hwnd.0 as isize);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_SESSION_POLL {
                trigger_session_check(ctx_rc);
                return LRESULT(0);
            }
        }
        WM_APP_ME_RESULT => {
            let res = unsafe { Box::from_raw(lparam.0 as *mut MeCheckResult) };
            let mut should_close = false;
            {
                let mut ctx = ctx_rc.borrow_mut();
                ctx.checking = false;
                if !ctx.closing {
                    if is_authenticated_user(res.user.as_ref()) {
                        if let Some(ref user) = res.user {
                            if let Err(e) = auth::save_auth_blob(&res.jar, user) {
                                log::write(&format!("Streamable sign-in save auth: {e}"));
                            } else {
                                auth::apply_auth(Some(user), &res.jar);
                                log::write("Saved Streamable session from ReplayKit owned WebView2 profile.");
                                should_close = true;
                            }
                        }
                    } else if res.rejected || res.user.is_some() {
                        ctx.last_checked_jar = Some(res.jar);
                    }
                }
            }
            if should_close {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            ctx_rc.borrow_mut().closing = true;
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            {
                let mut ctx = ctx_rc.borrow_mut();
                ctx.closing = true;
                ctx.poll_active = false;
                if let Some(ctrl) = ctx.controller.take() {
                    unsafe {
                        let _ = ctrl.Close();
                    }
                }
                ctx.webview = None;
            }
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_VISIBILITY_WATCHDOG);
                let _ = KillTimer(Some(hwnd), TIMER_SESSION_POLL);
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_window() {
    let profile_dir = profile_directory();
    if let Err(e) = fs::create_dir_all(&profile_dir) {
        set_error(locales::message("share.streamableSignInFailedError", &[("error", e.to_string())]));
        set_closed();
        return;
    }

    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let run_res = run_window_sta(&profile_dir);
        if let Err(e) = run_res {
            set_error(locales::message("share.streamableSignInFailedError", &[("error", e)]));
        }
        if init.is_ok() {
            CoUninitialize();
        }
    }
    set_closed();
}

unsafe fn run_window_sta(profile_dir: &std::path::Path) -> Result<(), String> {
    let hinst = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class_name = win32::to_wide("OBSReplayKitStreamableSignIn");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut c_void),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let (x, y) = if let Some(mon) = resolve_target_monitor() {
        let wa = mon.work_area;
        (
            wa.left() + (wa.width - WINDOW_W) / 2,
            wa.top() + (wa.height - WINDOW_H) / 2,
        )
    } else {
        (100, 100)
    };

    let title = win32::to_wide(&locales::message("common.signInToStreamable", &[]));
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            WINDOW_W,
            WINDOW_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }
    .map_err(|e| e.to_string())?;

    let ctx_rc = Rc::new(RefCell::new(WindowCtx {
        hwnd,
        controller: None,
        webview: None,
        last_checked_jar: None,
        checking: false,
        poll_active: false,
        closing: false,
    }));
    let ctx_ptr = Box::into_raw(Box::new(Rc::clone(&ctx_rc)));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
    }
    gate().lock().unwrap_or_else(|e| e.into_inner()).hwnd = hwnd.0 as isize;
    win32::focus_hwnd(hwnd.0 as isize);
    apply_theme(hwnd.0 as isize);

    unsafe {
        SetTimer(Some(hwnd), TIMER_VISIBILITY_WATCHDOG, 800, None);
    }

    let profile_w = win32::to_wide(&profile_dir.to_string_lossy());
    let ctx_env = Rc::clone(&ctx_rc);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env_opt| {
        if let Err(e) = hr {
            set_error(locales::message(
                "share.couldNotOpenTheSecureStreamable",
                &[("error", e.to_string())],
            ));
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return Ok(());
        }
        if ctx_env.borrow().closing {
            return Ok(());
        }
        let Some(env) = env_opt else {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return Ok(());
        };
        let ctx_ctrl = Rc::clone(&ctx_env);
        let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr2, ctrl_opt| {
            if let Err(e) = hr2 {
                set_error(locales::message(
                    "share.couldNotOpenTheSecureStreamable",
                    &[("error", e.to_string())],
                ));
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return Ok(());
            }
            if ctx_ctrl.borrow().closing {
                if let Some(c) = ctrl_opt {
                    unsafe {
                        let _ = c.Close();
                    }
                }
                return Ok(());
            }
            let Some(ctrl) = ctrl_opt else {
                return Ok(());
            };
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                let _ = ctrl.SetBounds(rc);
                let _ = ctrl.SetIsVisible(true);
            }
            let Ok(wv) = (unsafe { ctrl.CoreWebView2() }) else {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return Ok(());
            };
            {
                let mut c = ctx_ctrl.borrow_mut();
                c.controller = Some(ctrl);
                c.webview = Some(wv.clone());
                c.poll_active = true;
            }
            let ctx_nav = Rc::clone(&ctx_ctrl);
            let nav_handler = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                trigger_session_check(&ctx_nav);
                Ok(())
            }));
            let mut tok = 0i64;
            let _ = unsafe { wv.add_NavigationCompleted(&nav_handler, &mut tok) };

            let ctx_hist = Rc::clone(&ctx_ctrl);
            let hist_handler = HistoryChangedEventHandler::create(Box::new(move |_, _| {
                trigger_session_check(&ctx_hist);
                Ok(())
            }));
            let mut tok2 = 0i64;
            let _ = unsafe { wv.add_HistoryChanged(&hist_handler, &mut tok2) };

            let login_w = win32::to_wide("https://streamable.com/login");
            let _ = unsafe { wv.Navigate(PCWSTR(login_w.as_ptr())) };
            unsafe {
                SetTimer(Some(hwnd), TIMER_SESSION_POLL, 1500, None);
            }
            Ok(())
        }));
        if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) } {
            set_error(locales::message(
                "share.couldNotOpenTheSecureStreamable",
                &[("error", e.to_string())],
            ));
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }));

    if let Err(e) = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(profile_w.as_ptr()),
            None,
            &env_handler,
        )
    } {
        set_error(locales::message(
            "share.couldNotOpenTheSecureStreamable",
            &[("error", e.to_string())],
        ));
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
    Ok(())
}
