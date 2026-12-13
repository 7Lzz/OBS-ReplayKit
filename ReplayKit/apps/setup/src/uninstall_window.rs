// the modern uninstall window: the twin of setup_window, hosting uninstall_prompt.html. the removal runs on a worker thread via cleanup::run_uninstall; progress is pushed to the page as json messages. auto-runs on load (the confirm already happened in the settings dialog), then relaunches OBS unless OBS itself was removed.
use crate::builtin_page;
use crate::cleanup;
use crate::installer_window;
use crate::page_progress::PageProgress;
use crate::setup_locale;
use crate::setup_log;
use crate::webview_host;
use crate::win32;
use crate::window_theme::WindowTheme;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2WebMessageReceivedEventArgs,
};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HBRUSH, HDC};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, IDC_ARROW, KillTimer, LoadCursorW, MINMAXINFO, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCHITTEST,
    WM_NCLBUTTONDOWN, WM_SIZE, WM_SYSCOMMAND, WM_TIMER, WNDCLASSEXW, WS_MINIMIZEBOX, WS_SYSMENU,
    WS_THICKFRAME,
};
use windows::core::PCWSTR;

pub const CLASS_NAME: &str = "ReplayKitUninstallWindow";
const WM_APP_DRAIN: u32 = WM_APP + 1;
const DWMWA_WINDOW_CORNER_PREFERENCE: i32 = 33; // 2 = win11 rounded corners

type UiTask = Box<dyn FnOnce(&Rc<RefCell<UninstallWindowState>>) + Send>;

struct UninstallWindowState {
    hwnd: HWND,
    brush_bg: HBRUSH,
    outer_w: i32,
    outer_h: i32,
    keep_user_settings: bool,
    remove_obs: bool,
    controller: Option<ICoreWebView2Controller>,
    web: Option<ICoreWebView2>,
    queue: Arc<Mutex<VecDeque<UiTask>>>,
    running: Arc<AtomicBool>,
    done: bool,
    exit_code: i32,
}

pub struct UninstallWindow;

impl UninstallWindow {
    pub fn run_modal(keep_user_settings: bool, remove_obs: bool) -> i32 {
        let com_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let rc = run_modal_inner(keep_user_settings, remove_obs);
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

fn run_modal_inner(keep_user_settings: bool, remove_obs: bool) -> i32 {
    let scale = builtin_page::dpi_scale();
    let s = |px: i32| (px as f64 * scale).round() as i32;
    let theme = WindowTheme::load();
    let html = theme.apply_to(&setup_locale::inject(&load_html(remove_obs)));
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
    // borderless like the update window: keep WS_THICKFRAME (dwm needs it to round the corners) + WS_SYSMENU + WS_MINIMIZEBOX, drop WS_CAPTION, and eat the whole non-client area in WM_NCCALCSIZE so no title bar draws.
    let style = WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX;
    let wtitle = win32::wide(&setup_locale::message("setup.uninstallTitle", &[]));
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
                &setup_locale::message("setup.couldNotCreateTheUninstallWindow", &[]),
                None,
            );
            return 1;
        }
    };

    let state = Rc::new(RefCell::new(UninstallWindowState {
        hwnd,
        brush_bg,
        outer_w: w,
        outer_h: h,
        keep_user_settings,
        remove_obs,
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

    apply_borderless_chrome(hwnd);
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
                &setup_locale::message(
                    "setup.theUninstallWindowCouldNotStart",
                    &[("error", err_msg)],
                ),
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
    state: &Rc<RefCell<UninstallWindowState>>,
    args: &ICoreWebView2WebMessageReceivedEventArgs,
) {
    let Some(json_text) = webview_host::read_trusted_message_text(args) else {
        return;
    };

    // no title bar to grab -- the page posts the bare string "drag" on mousedown over the shell (same as update_prompt.html)
    if json_text == "drag" {
        let hwnd = state.borrow().hwnd;
        unsafe {
            let _ = ReleaseCapture();
            let _ = SendMessageW(hwnd, WM_NCLBUTTONDOWN, Some(WPARAM(2)), Some(LPARAM(0)));
        }
        return;
    }

    let Ok(val) = serde_json::from_str::<Value>(&json_text) else {
        return;
    };
    let Some(obj) = val.as_object() else {
        return;
    };
    match obj.get("cmd").and_then(Value::as_str) {
        Some("start") => start_uninstall(state),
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

fn start_uninstall(state: &Rc<RefCell<UninstallWindowState>>) {
    let (hwnd, queue, running, keep_user_settings, remove_obs) = {
        let s = state.borrow();
        if s.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        (
            s.hwnd,
            s.queue.clone(),
            s.running.clone(),
            s.keep_user_settings,
            s.remove_obs,
        )
    };

    let hwnd_raw = hwnd.0 as isize;
    let q_post = queue.clone();
    let mut progress = PageProgress::new(move |payload| {
        post_to_page(HWND(hwnd_raw as *mut c_void), &q_post, payload);
    });

    let running_thread = running.clone();
    let queue_thread = queue.clone();
    if let Err(e) = thread::Builder::new()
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
                    running_thread.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue_thread,
                        Box::new(move |st| {
                            st.borrow_mut().exit_code = 0;
                            on_flow_succeeded(st);
                        }),
                    );
                }
                Err(ex) => {
                    let msg = ex.shown.clone();
                    builtin_page::write_error_log(&msg);
                    setup_log::line(&format!("=== uninstall flow FAILED: {msg} ==="));
                    running_thread.store(false, Ordering::SeqCst);
                    enqueue(
                        hwnd,
                        &queue_thread,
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
        })
    {
        let msg = e.to_string();
        builtin_page::write_error_log(&msg);
        setup_log::line(&format!("=== uninstall flow spawn FAILED: {msg} ==="));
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

fn on_flow_succeeded(state: &Rc<RefCell<UninstallWindowState>>) {
    let (hwnd, queue, remove_obs) = {
        let mut s = state.borrow_mut();
        s.done = true;
        (s.hwnd, s.queue.clone(), s.remove_obs)
    };
    post_to_page(
        hwnd,
        &queue,
        json!({ "type": "done", "removeObs": remove_obs }),
    );
    // auto-close only when obs is coming back; if obs was removed, leave the "removed" state on screen with a Close button.
    if !remove_obs {
        unsafe {
            let _ = SetTimer(Some(hwnd), 1, 2600, None);
        }
    }
}

fn on_flow_failed(state: &Rc<RefCell<UninstallWindowState>>, message: &str) {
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

fn drain_queue(state: &Rc<RefCell<UninstallWindowState>>) {
    let queue = state.borrow().queue.clone();
    loop {
        let next = queue.lock().ok().and_then(|mut q| q.pop_front());
        let Some(task) = next else {
            break;
        };
        task(state);
    }
}

fn layout_controller(state: &Rc<RefCell<UninstallWindowState>>) {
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
    let ptr =
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<UninstallWindowState>;
    if !ptr.is_null() {
        let state = unsafe {
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr)
        };
        match msg {
            WM_APP_DRAIN => {
                drain_queue(&state);
                return LRESULT(0);
            }
            WM_NCCALCSIZE => {
                // eat the whole non-client area so no title bar / frame is drawn
                if wparam.0 != 0 {
                    return LRESULT(0);
                }
            }
            WM_GETMINMAXINFO => {
                // pin the size so WS_THICKFRAME cannot maximize / aero-snap it
                let (ow, oh) = {
                    let s = state.borrow();
                    (s.outer_w, s.outer_h)
                };
                if ow > 0 {
                    let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                    let p = POINT { x: ow, y: oh };
                    mmi.ptMaxSize = p;
                    mmi.ptMaxTrackSize = p;
                    mmi.ptMinTrackSize = p;
                    return LRESULT(0);
                }
            }
            WM_SYSCOMMAND => {
                // swallow maximize / size
                let sc = wparam.0 & 0xFFF0;
                if sc == 0xF030 || sc == 0xF000 {
                    return LRESULT(0);
                }
            }
            WM_SIZE => {
                layout_controller(&state);
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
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
                    return LRESULT(0); // no closing mid-uninstall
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
    let res = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    // WM_NCHITTEST: turn every resize-border hit (HTLEFT..HTBOTTOMRIGHT = 10..17) into client so WS_THICKFRAME cannot be used to edge-drag-resize the window.
    if msg == WM_NCHITTEST && (10..=17).contains(&res.0) {
        return LRESULT(1);
    }
    res
}

fn load_html(remove_obs: bool) -> String {
    let html = builtin_page::read(builtin_page::UNINSTALL_PROMPT_HTML);
    let state = serde_json::to_string(&json!({ "removeObs": remove_obs })).unwrap_or_else(|_| "{}".into());
    html.replace("{{UNINSTALL_STATE}}", &state)
}

// match UpdatePromptWindow.RoundedBorderlessForm: only round the corners via dwm. the immersive-dark-mode + border-colour calls that used to be here made dwm re-establish a standard frame (the title bar came back) with nothing re-running WM_NCCALCSIZE after -- so drop them and force one non-client recalc instead.
fn apply_borderless_chrome(hwnd: HWND) {
    let round: i32 = 2; // DWMWCP_ROUND
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(DWMWA_WINDOW_CORNER_PREFERENCE),
            &round as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        // this raw window is created at final size, so ask for the frame recalc explicitly
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOSIZE
                | SWP_NOMOVE
                | SWP_NOZORDER
                | SWP_NOACTIVATE
                | SWP_FRAMECHANGED
                | SWP_NOOWNERZORDER,
        );
    }
}
