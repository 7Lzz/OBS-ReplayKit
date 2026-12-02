// shared WebView2 host plumbing for setup_window and uninstall_window: profile dir, monitor centering, environment/controller startup, bounds layout, and trusted JSON message parsing
use crate::builtin_page;
use crate::win32;
use crate::window_theme::Rgb;
use replaykit_shared::windows_env;
use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Settings3,
    ICoreWebView2WebMessageReceivedEventArgs,
};
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    WebMessageReceivedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, GetClientRect};
use windows::core::{Interface, PCWSTR, PWSTR};

// the browser profile of the setup and uninstall windows
pub fn data_dir() -> PathBuf {
    windows_env::temp_root().join("webview2-setup-udf")
}

pub fn centered_origin(w: i32, h: i32) -> (i32, i32) {
    if let Some(mon) = windows_env::primary_monitor() {
        (
            mon.bounds.left() + (mon.bounds.width - w) / 2,
            mon.bounds.top() + (mon.bounds.height - h) / 2,
        )
    } else {
        (100, 100)
    }
}

pub fn layout_controller(hwnd: HWND, ctrl: Option<&ICoreWebView2Controller>) {
    let Some(c) = ctrl else {
        return;
    };
    let mut r = RECT::default();
    unsafe {
        if GetClientRect(hwnd, &mut r).is_ok() {
            let bounds = RECT {
                left: 0,
                top: 0,
                right: (r.right - r.left).max(0),
                bottom: (r.bottom - r.top).max(0),
            };
            let _ = c.SetBounds(bounds);
        }
    }
}

pub fn post_json(web: Option<&ICoreWebView2>, json_str: &str) {
    if let Some(w) = web {
        let wjson = win32::wide(json_str);
        let _ = unsafe { w.PostWebMessageAsJson(PCWSTR(wjson.as_ptr())) };
    }
}

pub fn read_trusted_message_text(
    args: &ICoreWebView2WebMessageReceivedEventArgs,
) -> Option<String> {
    let mut src_pw = PWSTR::null();
    let src = if unsafe { args.Source(&mut src_pw) }.is_ok() && !src_pw.is_null() {
        take_pwstr(src_pw)
    } else {
        String::new()
    };
    if !builtin_page::is_trusted(&src) {
        return None;
    }
    // the page posts JSON.stringify(obj), i.e. a string -- read it as a string (WebMessageAsJson would hand back the value re-quoted and JSON parsing would fail).
    let mut msg_pw = PWSTR::null();
    let text = if unsafe { args.TryGetWebMessageAsString(&mut msg_pw) }.is_ok()
        && !msg_pw.is_null()
    {
        take_pwstr(msg_pw)
    } else if unsafe { args.WebMessageAsJson(&mut msg_pw) }.is_ok() && !msg_pw.is_null() {
        take_pwstr(msg_pw)
    } else {
        return None;
    };
    if text.is_empty() { None } else { Some(text) }
}

pub fn read_trusted_message_object(
    args: &ICoreWebView2WebMessageReceivedEventArgs,
) -> Option<Map<String, Value>> {
    let json_text = read_trusted_message_text(args)?;
    match serde_json::from_str::<Value>(&json_text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

// asynchronously creates the WebView2 environment and controller, locks down browser chrome, binds message delivery, and loads the bundled page
pub fn init_async<FReady, FMsg, FErr>(
    hwnd: HWND,
    bg: Rgb,
    html: String,
    on_ready: FReady,
    on_message: FMsg,
    on_error: FErr,
) where
    FReady: FnOnce(ICoreWebView2Controller, ICoreWebView2) + 'static,
    FMsg: Fn(&ICoreWebView2WebMessageReceivedEventArgs) + 'static,
    FErr: Fn(&str) + 'static,
{
    let on_err = Rc::new(on_error);
    let fail = |err: &dyn Fn(&str), msg: &str| {
        builtin_page::write_error_log(msg);
        err(msg);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    };

    let udf = data_dir();
    if let Err(e) = fs::create_dir_all(&udf) {
        fail(on_err.as_ref(), &e.to_string());
        return;
    }

    let wudf = win32::wide_path(&udf);
    let on_err_env = on_err.clone();
    let on_ready = std::cell::RefCell::new(Some(on_ready));
    let on_msg = Rc::new(on_message);

    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |hr, env_opt| {
            let fail_env = |msg: &str| {
                builtin_page::write_error_log(msg);
                on_err_env(msg);
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            };
            if let Err(e) = hr {
                fail_env(&e.to_string());
                return Ok(());
            }
            let Some(env) = env_opt else {
                fail_env("CoreWebView2 environment was null");
                return Ok(());
            };

            let on_err_ctrl = on_err_env.clone();
            let on_ready_ctrl = on_ready.borrow_mut().take();
            let on_msg_ctrl = on_msg.clone();
            let html_ctrl = html.clone();

            let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |hr2, ctrl_opt| {
                    if let Err(e) = hr2 {
                        let msg = e.to_string();
                        builtin_page::write_error_log(&msg);
                        on_err_ctrl(&msg);
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                        return Ok(());
                    }
                    let Some(controller) = ctrl_opt else {
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                        return Ok(());
                    };
                    if let Ok(ctrl2) = controller.cast::<ICoreWebView2Controller2>() {
                        let col = COREWEBVIEW2_COLOR {
                            A: 255,
                            R: bg.r,
                            G: bg.g,
                            B: bg.b,
                        };
                        let _ = unsafe { ctrl2.SetDefaultBackgroundColor(col) };
                    }
                    let Ok(web) = (unsafe { controller.CoreWebView2() }) else {
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                        return Ok(());
                    };
                    if let Ok(settings) = unsafe { web.Settings() } {
                        unsafe {
                            let _ = settings.SetAreDefaultContextMenusEnabled(false);
                            let _ = settings.SetIsZoomControlEnabled(false);
                            let _ = settings.SetAreDevToolsEnabled(false);
                            let _ = settings.SetIsStatusBarEnabled(false);
                        }
                        if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
                            let _ = unsafe { s3.SetAreBrowserAcceleratorKeysEnabled(false) };
                        }
                    }

                    let msg_cb = on_msg_ctrl.clone();
                    let msg_handler = WebMessageReceivedEventHandler::create(Box::new(
                        move |_, args_opt| {
                            if let Some(args) = args_opt {
                                msg_cb(&args);
                            }
                            Ok(())
                        },
                    ));
                    let mut tok = 0i64;
                    let _ = unsafe { web.add_WebMessageReceived(&msg_handler, &mut tok) };

                    builtin_page::load(&web, &html_ctrl);
                    layout_controller(hwnd, Some(&controller));
                    let _ = unsafe { controller.SetIsVisible(true) };
                    if let Some(cb) = on_ready_ctrl {
                        cb(controller, web);
                    }
                    Ok(())
                },
            ));
            if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_handler) } {
                fail_env(&e.to_string());
            }
            Ok(())
        },
    ));

    if let Err(e) = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(wudf.as_ptr()),
            None,
            &env_handler,
        )
    } {
        fail(on_err.as_ref(), &e.to_string());
    }
}
