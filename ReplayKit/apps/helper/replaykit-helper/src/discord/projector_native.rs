// win32 window-management primitives for the share preview window
use crate::discord::share_window;
use crate::log;
use crate::win32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GDI_REGION_TYPE, GetWindowRgn, HGDIOBJ, SetWindowRgn,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GWLP_HWNDPARENT,
    GetClientRect, GetLayeredWindowAttributes, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsIconic, IsWindowVisible,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SW_RESTORE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    WS_CAPTION, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR};

const PARKED_ALPHA: u8 = 1;
const CHROME_MASK: isize =
    (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) as isize;

struct PendingSlot {
    running: Mutex<bool>,
}

fn op_slot() -> &'static PendingSlot {
    static SLOT: OnceLock<PendingSlot> = OnceLock::new();
    SLOT.get_or_init(|| PendingSlot {
        running: Mutex::new(false),
    })
}

pub fn is_projector_window(hwnd_val: i64) -> bool {
    share_window::is_own_window(hwnd_val)
}

pub fn operation_pending() -> bool {
    *op_slot().running.lock().unwrap_or_else(|e| e.into_inner())
}

// single-slot timed worker: a timed-out win32 call keeps the slot busy until it finishes
fn run_with_timeout<F>(timeout_ms: u64, action: F) -> bool
where
    F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
{
    {
        let mut busy = op_slot().running.lock().unwrap_or_else(|e| e.into_inner());
        if *busy {
            return false;
        }
        *busy = true;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new((Mutex::new(None::<bool>), Condvar::new()));
    let c_worker = cancel.clone();
    let d_worker = done.clone();

    let spawn = std::thread::Builder::new()
        .name("projector-win32".into())
        .spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| action(c_worker)));
            let ok = match res {
                Ok(v) => v,
                Err(_) => {
                    log::write("warn: Projector window operation panicked");
                    false
                }
            };
            {
                let mut busy = op_slot().running.lock().unwrap_or_else(|e| e.into_inner());
                *busy = false;
            }
            let (lock, cv) = &*d_worker;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(ok);
            cv.notify_all();
        });

    if spawn.is_err() {
        *op_slot().running.lock().unwrap_or_else(|e| e.into_inner()) = false;
        return false;
    }

    let (lock, cv) = &*done;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = cv
        .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |r| r.is_none())
        .unwrap();
    if let Some(ok) = *guard {
        ok
    } else {
        cancel.store(true, Ordering::SeqCst);
        false
    }
}

pub fn get_window_title(hwnd_val: i64) -> String {
    if hwnd_val == 0 {
        return String::new();
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hw, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn ensure_normal_app_window(hwnd_val: i64) -> bool {
    if !is_projector_window(hwnd_val) {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe {
        let _ = SetWindowLongPtrW(hw, GWLP_HWNDPARENT, 0);
        let style = GetWindowLongPtrW(hw, GWL_EXSTYLE);
        let next = (style | WS_EX_APPWINDOW.0 as isize) & !(WS_EX_TOOLWINDOW.0 as isize);
        if next != style {
            let _ = SetWindowLongPtrW(hw, GWL_EXSTYLE, next);
        }
        SetWindowPos(
            hw,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .is_ok()
    }
}

pub fn set_projector_chrome(hwnd_val: i64, borderless: bool) -> bool {
    if !is_projector_window(hwnd_val) {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe {
        let style = GetWindowLongPtrW(hw, GWL_STYLE);
        let next = if borderless {
            style & !CHROME_MASK
        } else {
            style | CHROME_MASK
        };
        if next == style {
            return true;
        }
        let prev = SetWindowLongPtrW(hw, GWL_STYLE, next);
        if prev == 0 {
            return false;
        }
        SetWindowPos(
            hw,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .is_ok()
    }
}

pub fn set_projector_taskbar_hidden(hwnd_val: i64, hidden: bool) -> bool {
    run_with_timeout(1500, move |cancel| {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        set_projector_taskbar_hidden_core(hwnd_val, hidden, &cancel)
    })
}

fn set_projector_taskbar_hidden_core(hwnd_val: i64, hidden: bool, cancel: &AtomicBool) -> bool {
    if !is_projector_window(hwnd_val) || !ensure_normal_app_window(hwnd_val) {
        return false;
    }
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let ok = (|| -> bool {
            let Ok(list) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            else {
                return false;
            };
            if list.HrInit().is_err() || cancel.load(Ordering::SeqCst) {
                return false;
            }
            if hidden {
                if list.DeleteTab(hw).is_err() {
                    return false;
                }
            } else {
                if list.AddTab(hw).is_err() {
                    return false;
                }
                let _ = list.SetActiveAlt(hw);
            }
            !cancel.load(Ordering::SeqCst)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        ok
    }
}

pub fn clear_projector_visible_region(hwnd_val: i64) -> bool {
    if !is_projector_window(hwnd_val) {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe { SetWindowRgn(hw, None, true) != 0 }
}

pub fn set_projector_ghosted(hwnd_val: i64, ghosted: bool, alpha: u8) -> bool {
    if !is_projector_window(hwnd_val) {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    unsafe {
        let style = GetWindowLongPtrW(hw, GWL_EXSTYLE);
        let ghost_mask = WS_EX_LAYERED.0 as isize;
        let strip = (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) as isize;
        // never set WS_EX_TRANSPARENT: discord leaves click-through windows out of its screen picker
        let next = if ghosted {
            (style | ghost_mask | WS_EX_APPWINDOW.0 as isize) & !strip
        } else {
            ((style & !ghost_mask) | WS_EX_APPWINDOW.0 as isize) & !strip
        };
        if next != style {
            let _ = SetWindowLongPtrW(hw, GWL_EXSTYLE, next);
        }
        if ghosted {
            if SetLayeredWindowAttributes(hw, COLORREF(0), alpha, LWA_ALPHA).is_err() {
                return false;
            }
        } else {
            let _ = SetLayeredWindowAttributes(hw, COLORREF(0), 255, LWA_ALPHA);
        }
        SetWindowPos(
            hw,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .is_ok()
    }
}

pub fn restore_resize_title_and_chrome(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    borderless: bool,
) -> bool {
    let title_owned = title.to_string();
    run_with_timeout(1500, move |cancel| {
        restore_resize_title_and_chrome_core(hwnd_val, &title_owned, x, y, width, height, borderless, &cancel)
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_resize_title_and_chrome_core(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    borderless: bool,
    cancel: &AtomicBool,
) -> bool {
    if cancel.load(Ordering::SeqCst) || !is_projector_window(hwnd_val) || width < 1 || height < 1 {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    if !set_projector_ghosted(hwnd_val, false, 255) || cancel.load(Ordering::SeqCst) {
        return false;
    }
    unsafe {
        let _ = ShowWindow(hw, SW_RESTORE);
    }
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    if !title.trim().is_empty() {
        let w = win32::to_wide(title);
        unsafe {
            let _ = SetWindowTextW(hw, PCWSTR(w.as_ptr()));
        }
    }
    if cancel.load(Ordering::SeqCst) || !set_projector_chrome(hwnd_val, borderless) {
        return false;
    }
    if cancel.load(Ordering::SeqCst) || !clear_projector_visible_region(hwnd_val) {
        return false;
    }
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    unsafe {
        if SetWindowPos(
            hw,
            Some(HWND_NOTOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_err()
        {
            return false;
        }
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        if SetWindowPos(
            hw,
            Some(HWND_TOP),
            x,
            y,
            width,
            height,
            SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_err()
        {
            return false;
        }
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        let _ = BringWindowToTop(hw);
        let _ = SetForegroundWindow(hw);
        IsWindowVisible(hw).as_bool()
            && !IsIconic(hw).as_bool()
            && is_window_at_rect_and_title(hwnd_val, title, x, y, width, height)
    }
}

pub fn restore_resize_title_chrome_ghosted(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    borderless: bool,
) -> bool {
    let title_owned = title.to_string();
    run_with_timeout(1500, move |cancel| {
        restore_resize_title_chrome_ghosted_core(
            hwnd_val,
            &title_owned,
            x,
            y,
            width,
            height,
            borderless,
            &cancel,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_resize_title_chrome_ghosted_core(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    borderless: bool,
    cancel: &AtomicBool,
) -> bool {
    if cancel.load(Ordering::SeqCst) || !is_projector_window(hwnd_val) || width < 1 || height < 1 {
        return false;
    }
    if is_projector_parked(hwnd_val, title, x, y, width, height, borderless) {
        return true;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    if !set_projector_ghosted(hwnd_val, true, 0) || cancel.load(Ordering::SeqCst) {
        return false;
    }
    if !title.trim().is_empty() {
        let w = win32::to_wide(title);
        unsafe {
            let _ = SetWindowTextW(hw, PCWSTR(w.as_ptr()));
        }
    }
    if cancel.load(Ordering::SeqCst) || !set_projector_chrome(hwnd_val, borderless) {
        return false;
    }
    if cancel.load(Ordering::SeqCst) || !clear_projector_visible_region(hwnd_val) {
        return false;
    }
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    unsafe {
        let _ = ShowWindow(hw, SW_SHOWNOACTIVATE);
    }
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    unsafe {
        if SetWindowPos(
            hw,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        )
        .is_err()
        {
            return false;
        }
    }
    if cancel.load(Ordering::SeqCst)
        || !is_window_at_rect_and_title(hwnd_val, title, x, y, width, height)
    {
        return false;
    }
    if !set_projector_ghosted(hwnd_val, true, PARKED_ALPHA) {
        return false;
    }
    !cancel.load(Ordering::SeqCst)
        && is_projector_parked(hwnd_val, title, x, y, width, height, borderless)
}

pub fn is_projector_parked(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    borderless: bool,
) -> bool {
    let hw = HWND(hwnd_val as isize as *mut _);
    if !is_window_at_rect_and_title(hwnd_val, title, x, y, width, height) {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hw).as_bool() || IsIconic(hw).as_bool() {
            return false;
        }
        let mut client = RECT::default();
        if GetClientRect(hw, &mut client).is_err() || client.right < 1 || client.bottom < 1 {
            return false;
        }
        let style = GetWindowLongPtrW(hw, GWL_STYLE);
        if borderless && ((style & CHROME_MASK) != 0 || client.right != width || client.bottom != height) {
            return false;
        }
        let extended = GetWindowLongPtrW(hw, GWL_EXSTYLE);
        let required = (WS_EX_LAYERED.0 | WS_EX_APPWINDOW.0 | WS_EX_TOPMOST.0) as isize;
        let forbidden = (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) as isize;
        let has_owner = GetWindow(hw, GW_OWNER).map(|h| !h.0.is_null()).unwrap_or(false);
        if (extended & required) != required || (extended & forbidden) != 0 || has_owner {
            return false;
        }
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hw, None, Some(&mut alpha), Some(&mut flags)).is_err()
            || alpha != PARKED_ALPHA
            || (flags.0 & LWA_ALPHA.0) == 0
        {
            return false;
        }
        let region = CreateRectRgn(0, 0, 0, 0);
        if region.0.is_null() {
            return false;
        }
        let rgn_kind = GetWindowRgn(hw, region);
        let _ = DeleteObject(HGDIOBJ(region.0));
        rgn_kind == GDI_REGION_TYPE(0)
    }
}

pub fn is_projector_below_normal_window(hwnd_val: i64) -> bool {
    struct Walk {
        target: HWND,
        normal_above: bool,
        below: bool,
    }
    unsafe extern "system" fn cb(other: HWND, lparam: LPARAM) -> BOOL {
        let w = unsafe { &mut *(lparam.0 as *mut Walk) };
        if other == w.target {
            w.below = w.normal_above;
            return BOOL(0);
        }
        unsafe {
            if !w.normal_above
                && IsWindowVisible(other).as_bool()
                && (GetWindowLongPtrW(other, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) == 0
            {
                w.normal_above = true;
            }
        }
        BOOL(1)
    }
    let mut walk = Walk {
        target: HWND(hwnd_val as isize as *mut _),
        normal_above: false,
        below: false,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut walk as *mut Walk as isize));
    }
    walk.below
}

pub fn raise_projector_to_topmost(hwnd_val: i64) -> bool {
    run_with_timeout(1500, move |cancel| {
        if cancel.load(Ordering::SeqCst) || !is_projector_window(hwnd_val) {
            return false;
        }
        let hw = HWND(hwnd_val as isize as *mut _);
        let ok = unsafe {
            SetWindowPos(
                hw,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
            .is_ok()
        };
        ok && !cancel.load(Ordering::SeqCst) && !is_projector_below_normal_window(hwnd_val)
    })
}

pub fn is_window_at_rect_and_title(
    hwnd_val: i64,
    title: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> bool {
    if !is_projector_window(hwnd_val) || width < 1 || height < 1 {
        return false;
    }
    let hw = HWND(hwnd_val as isize as *mut _);
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hw, &mut rect) }.is_err() {
        return false;
    }
    if rect.left != x
        || rect.top != y
        || (rect.right - rect.left) != width
        || (rect.bottom - rect.top) != height
    {
        return false;
    }
    if !title.trim().is_empty() && get_window_title(hwnd_val) != title {
        return false;
    }
    true
}
