// the modern setup window: a raw win32 window (no WinForms/WPF) hosting a CoreWebView2 controller that renders setup_installer.html. the install itself still runs on a worker thread via apply::run_install_flow; progress is pushed to the page as json messages.
use crate::apply::{self, SetupMode};
use crate::builtin_page;
use crate::cleanup;
use crate::config;
use crate::installer_window;
use crate::page_progress::PageProgress;
use crate::prefs;
use crate::setup_locale;
use crate::setup_log;
use crate::vb_cable;
use crate::version_info;
use crate::webview_host;
use crate::win32;
use crate::window_theme::WindowTheme;
use replaykit_shared::values::REPLAYKIT_FOLDER_NAME;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2WebMessageReceivedEventArgs,
};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HBRUSH, HDC};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, SW_SHOW, SetTimer, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_SIZE,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_SYSMENU,
};
use windows::core::PCWSTR;

pub const CLASS_NAME: &str = "ReplayKitSetupWindow";
const WM_APP_DRAIN: u32 = WM_APP + 1;

// 20 = immersive dark mode (19 on pre-20H1), 34 = border colour, 35 = caption colour, 36 = caption text colour. COLORREF is 0x00bbggrr.
const DWMWA_DARK: i32 = 20;
const DWMWA_DARK_PRE20H1: i32 = 19;
const DWMWA_BORDER_COLOR: i32 = 34;
const DWMWA_CAPTION_COLOR: i32 = 35;
const DWMWA_TEXT_COLOR: i32 = 36;

type UiTask = Box<dyn FnOnce(&Rc<RefCell<SetupWindowState>>) + Send>;

struct SetupWindowState {
    hwnd: HWND,
    brush_bg: HBRUSH,
    controller: Option<ICoreWebView2Controller>,
    web: Option<ICoreWebView2>,
    queue: Arc<Mutex<VecDeque<UiTask>>>,
    running: Arc<AtomicBool>,
    done: bool,
    exit_code: i32,
}

pub struct SetupWindow;

impl SetupWindow {
    pub fn run_modal() -> i32 {
        let com_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let rc = run_modal_inner();
        if com_init.is_ok() {
            unsafe {
                CoUninitialize();
            }
        }
        rc
    }
}

fn enqueue(hwnd: HWND, queue: &Arc<Mutex<VecDeque<UiTask>>>, task: UiTask) {
    if let Ok(mut q) = queue.lock() {
        q.push_back(task);
    }
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_DRAIN, WPARAM(0), LPARAM(0));
    }
}

fn post_to_page(hwnd: HWND, queue: &Arc<Mutex<VecDeque<UiTask>>>, payload: Value) {
    let json_str = serde_json::to_string(&payload).unwrap_or_default();
    enqueue(
        hwnd,
        queue,
        Box::new(move |st| {
            let web = st.borrow().web.clone();
            webview_host::post_json(web.as_ref(), &json_str);
        }),
    );
}

fn run_modal_inner() -> i32 {
    let scale = builtin_page::dpi_scale();
    let s = |px: i32| (px as f64 * scale).round() as i32;
    let theme = WindowTheme::load();
    let html = theme.apply_to(&setup_locale::inject(&load_html()));
    let brush_bg = unsafe { CreateSolidBrush(COLORREF(theme.window.colorref())) };

    let hinst = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let wclass = win32::wide(CLASS_NAME);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: brush_bg,
        lpszClassName: PCWSTR(wclass.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    }

    let w = s(560);
    let h = s(370);
    let (x, y) = webview_host::centered_origin(w, h);
    // a plain titled window -- WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX, no thickframe/maximize so it stays a fixed installer dialog. dwm themes + rounds the frame on its own.
    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let wtitle = win32::wide(&setup_locale::message("setup.windowTitle", &[]));
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(wclass.as_ptr()),
            PCWSTR(wtitle.as_ptr()),
            style,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => h,
        _ => {
            unsafe {
                let _ = DeleteObject(brush_bg.into());
            }
            installer_window::show_fatal_error(
                &setup_locale::message("setup.couldNotCreateTheSetupWindow", &[]),
                None,
            );
            return 1;
        }
    };

    let state = Rc::new(RefCell::new(SetupWindowState {
        hwnd,
        brush_bg,
        controller: None,
        web: None,
        queue: Arc::new(Mutex::new(VecDeque::new())),
        running: Arc::new(AtomicBool::new(false)),
        done: false,
        exit_code: 0,
    }));

    let state_ptr = Rc::into_raw(state.clone());
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    apply_title_bar_theme(hwnd, &theme);
    builtin_page::set_icon_from_exe(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    let st_ready = state.clone();
    let st_msg = state.clone();
    webview_host::init_async(
        hwnd,
        theme.window,
        html,
        move |controller, web| {
            let mut st = st_ready.borrow_mut();
            st.controller = Some(controller);
            st.web = Some(web);
        },
        move |args| on_web_message(&st_msg, args),
        |err_msg| {
            installer_window::show_fatal_error(
                &setup_locale::message("setup.theSetupWindowCouldNotStart", &[("error", err_msg)]),
                None,
            );
        },
    );

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let exit_code = state.borrow().exit_code;
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = Rc::from_raw(state_ptr);
        if !brush_bg.is_invalid() {
            let _ = DeleteObject(brush_bg.into());
        }
    }
    exit_code
}

fn on_web_message(
    state: &Rc<RefCell<SetupWindowState>>,
    args: &ICoreWebView2WebMessageReceivedEventArgs,
) {
    let Some(obj) = webview_host::read_trusted_message_object(args) else {
        return;
    };
    match obj.get("cmd").and_then(Value::as_str) {
        Some("start") => {
            // discord is only sent when the opt-in checkbox was on screen. absent -> leave the setting as loaded (the live file for an update, the default after a clean re-install wiped it).
            let discord = obj.get("discord").and_then(Value::as_bool);
            let mode = match obj.get("mode").and_then(Value::as_str) {
                Some("reinstall") => SetupMode::Reinstall,
                Some("update") => SetupMode::Update,
                _ => SetupMode::Install,
            };
            start_install(state, discord, mode);
        }
        Some("uninstall") => {
            let keep_settings = obj
                .get("keepSettings")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let remove_obs = obj
                .get("removeObs")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            start_uninstall(state, keep_settings, remove_obs);
        }
        Some("close") => {
            let (hwnd, running, done) = {
                let s = state.borrow();
                (s.hwnd, s.running.load(Ordering::SeqCst), s.done)
            };
            if !running || done {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        _ => {}
    }
}

fn start_install(state: &Rc<RefCell<SetupWindowState>>, discord: Option<bool>, mode: SetupMode) {
    let (hwnd, queue, running) = {
        let s = state.borrow();
        if s.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        (s.hwnd, s.queue.clone(), s.running.clone())
    };

    let hwnd_raw = hwnd.0 as isize;
    let q_post = queue.clone();
    let mut progress = PageProgress::new(move |payload| {
        post_to_page(HWND(hwnd_raw as *mut c_void), &q_post, payload);
    });

    let _ = thread::Builder::new()
        .name("installer-flow".into())
        .spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let mode_tag = match mode {
                SetupMode::Reinstall => ", clean re-install",
                SetupMode::Update => ", update",
                SetupMode::Install => "",
            };
            setup_log::line(&format!(
                "=== install flow start (v{}{mode_tag}) ===",
                version_info::version()
            ));
            let res = apply::run_install_flow(discord, &mut progress, mode);
            let hwnd = HWND(hwnd_raw as *mut c_void);
            match res {
                Ok(issues) => {
                    let count = issues.len();
                    let code = if count == 0 { 0 } else { 1 };
                    setup_log::line(&format!("=== install flow complete: {count} issue(s) ==="));
                    running.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue,
                        Box::new(move |st| {
                            st.borrow_mut().exit_code = code;
                            on_flow_succeeded(st, count);
                        }),
                    );
                }
                Err(ex) => {
                    let msg = ex.shown.clone();
                    builtin_page::write_error_log(&msg);
                    setup_log::line(&format!("=== install flow FAILED: {msg} ==="));
                    running.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue,
                        Box::new(move |st| {
                            st.borrow_mut().exit_code = 1;
                            on_flow_failed(st, &msg);
                        }),
                    );
                }
            }
            if com.is_ok() {
                unsafe {
                    CoUninitialize();
                }
            }
        });
}

fn start_uninstall(
    state: &Rc<RefCell<SetupWindowState>>,
    keep_user_settings: bool,
    remove_obs: bool,
) {
    let (hwnd, queue, running) = {
        let s = state.borrow();
        if s.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        (s.hwnd, s.queue.clone(), s.running.clone())
    };

    let hwnd_raw = hwnd.0 as isize;
    let q_post = queue.clone();
    let mut progress = PageProgress::new(move |payload| {
        post_to_page(HWND(hwnd_raw as *mut c_void), &q_post, payload);
    });

    let _ = thread::Builder::new()
        .name("uninstall-flow".into())
        .spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            setup_log::line(&format!(
                "=== uninstall flow start (keepSettings={keep_user_settings}, removeObs={remove_obs}) ==="
            ));
            let res = cleanup::run_uninstall(&mut progress, keep_user_settings, remove_obs);
            let hwnd = HWND(hwnd_raw as *mut c_void);
            match res {
                Ok(()) => {
                    setup_log::line("=== uninstall flow complete ===");
                    running.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue,
                        Box::new(move |st| {
                            st.borrow_mut().exit_code = 0;
                            on_uninstall_succeeded(st, remove_obs);
                        }),
                    );
                }
                Err(ex) => {
                    let msg = ex.shown.clone();
                    builtin_page::write_error_log(&msg);
                    setup_log::line(&format!("=== uninstall flow FAILED: {msg} ==="));
                    running.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue,
                        Box::new(move |st| {
                            st.borrow_mut().exit_code = 1;
                            on_flow_failed(st, &msg);
                        }),
                    );
                }
            }
            if com.is_ok() {
                unsafe {
                    CoUninitialize();
                }
            }
        });
}

fn on_uninstall_succeeded(state: &Rc<RefCell<SetupWindowState>>, remove_obs: bool) {
    let (hwnd, queue) = {
        let mut s = state.borrow_mut();
        s.done = true;
        (s.hwnd, s.queue.clone())
    };
    post_to_page(
        hwnd,
        &queue,
        json!({ "type": "done", "mode": "uninstall", "removeObs": remove_obs }),
    );
    if !remove_obs {
        unsafe {
            let _ = SetTimer(Some(hwnd), 1, 2600, None);
        }
    }
}

fn on_flow_succeeded(state: &Rc<RefCell<SetupWindowState>>, issue_count: usize) {
    if issue_count > 0 {
        let msg = setup_locale::message(
            "setup.setupIsIncompleteCountStepS",
            &[("count", &issue_count.to_string())],
        );
        on_flow_failed(state, &msg);
        return;
    }
    let (hwnd, queue) = {
        let mut s = state.borrow_mut();
        s.done = true;
        (s.hwnd, s.queue.clone())
    };
    post_to_page(hwnd, &queue, json!({ "type": "done", "issues": issue_count }));
    unsafe {
        let _ = SetTimer(Some(hwnd), 1, 2400, None);
    }
}

fn on_flow_failed(state: &Rc<RefCell<SetupWindowState>>, message: &str) {
    let (hwnd, queue) = {
        let mut s = state.borrow_mut();
        s.done = true;
        (s.hwnd, s.queue.clone())
    };
    let effective = if message.is_empty() {
        setup_locale::message("setup.unknownError", &[])
    } else {
        message.to_string()
    };
    let shown = setup_locale::message(
        "setup.messageLogPath",
        &[
            ("message", &effective),
            ("path", &setup_log::path().display().to_string()),
        ],
    );
    post_to_page(hwnd, &queue, json!({ "type": "failed", "message": shown }));
}

fn drain_queue(state: &Rc<RefCell<SetupWindowState>>) {
    let queue = state.borrow().queue.clone();
    loop {
        let next = queue.lock().ok().and_then(|mut q| q.pop_front());
        let Some(task) = next else {
            break;
        };
        task(state);
    }
}

fn layout_controller(state: &Rc<RefCell<SetupWindowState>>) {
    let (hwnd, ctrl) = {
        let s = state.borrow();
        (s.hwnd, s.controller.clone())
    };
    webview_host::layout_controller(hwnd, ctrl.as_ref());
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<SetupWindowState>;
    if !ptr.is_null() {
        // borrow Rc without taking ownership
        let state = unsafe {
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr)
        };
        match msg {
            WM_APP_DRAIN => {
                drain_queue(&state);
                return LRESULT(0);
            }
            WM_SIZE => {
                layout_controller(&state);
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
                // paint our bg so there is no white flash before the webview shows
                let brush = state.borrow().brush_bg;
                let mut r = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut r);
                    FillRect(HDC(wparam.0 as *mut c_void), &r, brush);
                }
                return LRESULT(1);
            }
            WM_TIMER => {
                // close after the "done" pause
                unsafe {
                    let _ = KillTimer(Some(hwnd), wparam.0);
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                let (running, done) = {
                    let s = state.borrow();
                    (s.running.load(Ordering::SeqCst), s.done)
                };
                if running && !done {
                    return LRESULT(0); // no closing mid-install
                }
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                let (ctrl, exit_code) = {
                    let mut s = state.borrow_mut();
                    (s.controller.take(), s.exit_code)
                };
                if let Some(c) = ctrl {
                    let _ = unsafe { c.Close() };
                }
                unsafe {
                    PostQuitMessage(exit_code);
                }
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn load_html() -> String {
    let html = builtin_page::read(builtin_page::SETUP_INSTALLER_HTML);
    let check = builtin_page::bundled_data_uri(
        &format!("obs-studio/{REPLAYKIT_FOLDER_NAME}/icons/action/check.svg"),
        "image/svg+xml",
    );
    html.replace("{{SETUP_CHECK}}", &check)
        .replace("{{SETUP_STATE}}", &detect_setup_state())
}

// {installed, cable, screenshare} -- lets the page show Update / Re-Install instead of Install and pre-check the Discord opt-in when the audio cable is already on the machine (or the current settings file has it on).
fn detect_setup_state() -> String {
    let installed = config::replaykit_config().is_dir();
    let cable = vb_cable::is_vbcable_installed();
    let screenshare = fs::read_to_string(prefs::runtime_settings_file())
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.get("discord_screenshare_enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    serde_json::to_string(&json!({
        "installed": installed,
        "cable": cable,
        "screenshare": screenshare,
    }))
    .unwrap_or_else(|_| "{}".into())
}

// the treatment the helper gives its own windows (Clips, Settings): a caption in the panel colour of the theme, a touch lighter than the window body, with its line colour as the border -- otherwise win11 draws a plain system title bar on top of the themed webview content.
fn apply_title_bar_theme(hwnd: HWND, theme: &WindowTheme) {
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
