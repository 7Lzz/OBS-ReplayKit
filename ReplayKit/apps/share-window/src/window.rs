// the window discord streams: borderless, never activated, created off screen and see-through until the helper parks it, the way the helper parks the obs projector it replaces
use std::ffi::c_void;

use replaykit_shared::values::SHARE_WINDOW_WINDOW_CLASS;
use windows::Win32::Foundation::{COLORREF, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWLP_USERDATA,
    GetWindowLongPtrW, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW, LoadIconW, MA_NOACTIVATE,
    RegisterClassExW, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW,
    ShowWindow, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ENTERMENULOOP, WM_ENTERSIZEMOVE,
    WM_ERASEBKGND, WM_EXITMENULOOP, WM_EXITSIZEMOVE, WM_MOUSEACTIVATE, WM_NCCREATE, WM_PAINT,
    WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::log::log;

// far off every desktop, so nothing of it shows before the helper parks it
const START_X: i32 = -32000;
const START_Y: i32 = -32000;
const START_WIDTH: i32 = 1280;
const START_HEIGHT: i32 = 720;
// the timer that keeps the window drawing while windows holds it in a move, a resize or its menu, at the pace of the presents of the app
const MODAL_TIMER_ID: usize = 1;
const MODAL_TIMER_MS: u32 = 16;

struct WindowState {
    hwnd: HWND,
    close_requested: bool,
    resized: bool,
    modal_ctx: *mut c_void,
    modal_fn: Option<unsafe fn(*mut c_void)>,
}

pub struct ShareWindow {
    state: Box<WindowState>,
}

impl ShareWindow {
    pub fn new() -> Self {
        Self {
            state: Box::new(WindowState {
                hwnd: HWND::default(),
                close_requested: false,
                resized: false,
                modal_ctx: std::ptr::null_mut(),
                modal_fn: None,
            }),
        }
    }

    pub fn create(&mut self, title: &str) -> bool {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        let class_w = crate::wide_null(SHARE_WINDOW_WINDOW_CLASS);
        let title_w = crate::wide_null(title);
        // MAKEINTRESOURCEW(1): Win32 integer resource ID, not a pointer to memory
        #[allow(clippy::manual_dangling_ptr)]
        const ICON_RESOURCE_ID: PCWSTR = PCWSTR(1usize as *const u16);
        let icon = unsafe { LoadIconW(Some(instance), ICON_RESOURCE_ID).unwrap_or_default() };
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance,
            hIcon: icon,
            hIconSm: icon,
            hCursor: cursor,
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&wc) } == 0 {
            log!("could not register the window class: {}", unsafe {
                GetLastError().0
            });
            return false;
        }
        let state_ptr = (&mut *self.state as *mut WindowState) as *const c_void;
        // topmost app window and never a tool window, the styles discord lists a parked window with; never click-through, which takes it out of the discord picker
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_APPWINDOW,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                START_X,
                START_Y,
                START_WIDTH,
                START_HEIGHT,
                None,
                None,
                Some(instance),
                Some(state_ptr),
            )
        };
        match hwnd {
            Ok(h) if !h.0.is_null() => {
                self.state.hwnd = h;
                true
            }
            _ => {
                log!("could not create the share window: {}", unsafe {
                    GetLastError().0
                });
                false
            }
        }
    }

    // layered at alpha zero, which has to come after the swap chain is made for the window
    pub fn make_see_through(&self) -> bool {
        let hwnd = self.state.hwnd;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 as isize));
            if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
                log!("could not make the share window see-through: {}", GetLastError().0);
                return false;
            }
        }
        true
    }

    pub fn show(&self) {
        let hwnd = self.state.hwnd;
        // the first show of a process takes the show state its starter asked for (the helper starts it hidden), so the second one is the one that counts
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub fn set_modal_tick(&mut self, ctx: *mut c_void, callback: Option<unsafe fn(*mut c_void)>) {
        self.state.modal_ctx = ctx;
        self.state.modal_fn = callback;
    }

    pub fn set_title_bar_colors(&self, caption: COLORREF, text: COLORREF, dark: bool) -> bool {
        let hwnd = self.state.hwnd;
        let dark_mode: i32 = if dark { 1 } else { 0 };
        unsafe {
            // dark mode is the one windows 10 has; the colours are windows 11 only and are refused on older windows, which keeps the dark or light bar
            let hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_mode as *const i32 as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &caption as *const COLORREF as *const c_void,
                std::mem::size_of::<COLORREF>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &caption as *const COLORREF as *const c_void,
                std::mem::size_of::<COLORREF>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                &text as *const COLORREF as *const c_void,
                std::mem::size_of::<COLORREF>() as u32,
            );
            hr.is_ok()
        }
    }

    pub fn handle(&self) -> HWND {
        self.state.hwnd
    }

    pub fn close_requested(&self) -> bool {
        self.state.close_requested
    }

    pub fn take_resized(&mut self) -> bool {
        let value = self.state.resized;
        self.state.resized = false;
        value
    }
}

impl Drop for ShareWindow {
    fn drop(&mut self) {
        self.state.modal_fn = None;
        self.state.modal_ctx = std::ptr::null_mut();
        if !self.state.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.state.hwnd);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            let state = cs.lpCreateParams as *mut WindowState;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            if !state.is_null() {
                (*state).hwnd = hwnd;
            }
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if state.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        match message {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_SIZE => {
                (*state).resized = true;
                LRESULT(0)
            }
            WM_DPICHANGED => LRESULT(0),
            WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
                let _ = SetTimer(Some(hwnd), MODAL_TIMER_ID, MODAL_TIMER_MS, None);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_EXITSIZEMOVE | WM_EXITMENULOOP => {
                let _ = KillTimer(Some(hwnd), MODAL_TIMER_ID);
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_TIMER => {
                if wparam.0 == MODAL_TIMER_ID {
                    if let Some(cb) = (*state).modal_fn {
                        let ctx = (*state).modal_ctx;
                        cb(ctx);
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
            WM_CLOSE => {
                log!("the share window was asked to close");
                (*state).close_requested = true;
                LRESULT(0)
            }
            WM_DESTROY => {
                (*state).hwnd = HWND::default();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}
