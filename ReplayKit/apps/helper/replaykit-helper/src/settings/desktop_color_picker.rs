// desktop eyedropper behind the color panel: a nearly invisible borderless topmost layered window
// over every monitor that samples a pre-captured desktop snapshot and reserves Escape via RegisterHotKey
use crate::locales;
use crate::win32;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateBitmap, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDC, GetDIBits, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HCURSOR, HWND_TOPMOST, ICONINFO, IDC_CROSS, KillTimer, LWA_ALPHA,
    LoadCursorW, MSG, PostQuitMessage, RegisterClassExW, SM_CXCURSOR, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR};

const PICK_TIMEOUT_MS: u32 = 60_000;
const ESCAPE_HOTKEY_ID: i32 = 1;
const TIMEOUT_TIMER_ID: usize = 1;

fn active_gate() -> &'static Mutex<bool> {
    static GATE: OnceLock<Mutex<bool>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(false))
}

struct ScreenArea {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

struct PickerState {
    area: ScreenArea,
    snapshot: Vec<u8>,
    cursor: HCURSOR,
    held_button: u8,
    pressed: POINT,
    result: String,
    done: bool,
    hotkey_registered: bool,
}

impl PickerState {
    fn sample_hex(&self, pt: POINT) -> String {
        let x = (pt.x - self.area.left).clamp(0, self.area.width - 1) as usize;
        let y = (pt.y - self.area.top).clamp(0, self.area.height - 1) as usize;
        let idx = (y * self.area.width as usize + x) * 4;
        if idx + 2 >= self.snapshot.len() {
            return String::new();
        }
        let b = self.snapshot[idx];
        let g = self.snapshot[idx + 1];
        let r = self.snapshot[idx + 2];
        format!("#{r:02X}{g:02X}{b:02X}")
    }

    fn complete(&mut self, hwnd: HWND, value: String) {
        if self.done {
            return;
        }
        self.done = true;
        self.result = value;
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn capture_virtual_screen(area: &ScreenArea) -> Result<Vec<u8>, String> {
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err(locales::message("settings.couldNotCaptureScreenForPicker", &[]));
        }
        let mem_dc = CreateCompatibleDC(Some(screen));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen);
            return Err(locales::message("settings.couldNotCaptureScreenForPicker", &[]));
        }
        let bmp = CreateCompatibleBitmap(screen, area.width, area.height);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen);
            return Err(locales::message("settings.couldNotCaptureScreenForPicker", &[]));
        }
        let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
        let rop = windows::Win32::Graphics::Gdi::ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            area.width,
            area.height,
            Some(screen),
            area.left,
            area.top,
            rop,
        )
        .is_ok();
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: area.width,
                biHeight: -area.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (area.width as usize) * (area.height as usize) * 4];
        let lines = if blt_ok {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                area.height as u32,
                Some(buf.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen);
        if !blt_ok || lines == 0 {
            return Err(locales::message("settings.couldNotCaptureScreenForPicker", &[]));
        }
        Ok(buf)
    }
}

fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let l2 = vx * vx + vy * vy;
    if l2 <= 1e-6 {
        return (px - ax).hypot(py - ay);
    }
    let t = (((px - ax) * vx + (py - ay) * vy) / l2).clamp(0.0, 1.0);
    (px - (ax + t * vx)).hypot(py - (ay + t * vy))
}

// builds a clean eyedropper HCURSOR (white halo + black outline, tip hotspot) via CreateIconIndirect
fn create_eyedropper_cursor() -> Option<(HCURSOR, bool)> {
    let sys_sz = unsafe { GetSystemMetrics(SM_CXCURSOR) };
    let size = sys_sz.max(32) as usize;
    let unit = size as f32 / 32.0;
    let margin = 2.0 * unit;
    let glyph_min = 2.003f32;
    let tip_x = ((2.458 - glyph_min) * unit + margin).round() as u32;
    let tip_y = ((20.54 - glyph_min) * unit + margin).round() as u32;

    let mut pixels = vec![0u8; size * size * 4];
    for py in 0..size {
        for px in 0..size {
            let gx = (px as f32 + 0.5 - margin) / unit + glyph_min;
            let gy = (py as f32 + 0.5 - margin) / unit + glyph_min;
            // tube segment from tip (3.5, 19.5) to collar (14.0, 9.0)
            let d_tube = dist_seg(gx, gy, 3.6, 19.4, 13.6, 9.4);
            // collar perpendicular bar (11.5, 5.5) to (17.5, 11.5)
            let d_collar = dist_seg(gx, gy, 11.8, 5.8, 17.6, 11.6);
            // bulb segment from (15.0, 7.0) to (18.8, 3.2)
            let d_bulb = dist_seg(gx, gy, 15.2, 6.8, 18.8, 3.2);

            let inside_tube = d_tube <= 2.3;
            let hollow_tube = d_tube <= 1.25 && dist_seg(gx, gy, 4.4, 18.6, 12.6, 10.4) <= 1.25;
            let inside_collar = d_collar <= 1.65;
            let hollow_collar = d_collar <= 0.65 && dist_seg(gx, gy, 12.6, 6.6, 16.8, 10.8) <= 0.65;
            let inside_bulb = d_bulb <= 2.55;
            let hollow_bulb = d_bulb <= 1.45 && dist_seg(gx, gy, 15.8, 6.2, 18.4, 3.6) <= 1.45;

            let in_silhouette = inside_tube || inside_collar || inside_bulb;
            let in_black = in_silhouette && !(hollow_tube || hollow_collar || hollow_bulb);
            let in_halo = !in_silhouette && (d_tube <= 3.4 || d_collar <= 2.75 || d_bulb <= 3.65);

            let idx = (py * size + px) * 4;
            if in_black {
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = 255;
            } else if in_halo {
                pixels[idx] = 255;
                pixels[idx + 1] = 255;
                pixels[idx + 2] = 255;
                pixels[idx + 3] = 255;
            }
        }
    }

    unsafe {
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return None;
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        let mask_bmp = CreateBitmap(size as i32, size as i32, 1, 1, None);
        let info = ICONINFO {
            fIcon: BOOL(0),
            xHotspot: tip_x,
            yHotspot: tip_y,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let created = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        created.map(|h| (HCURSOR(h.0), true))
    }
}

unsafe extern "system" fn picker_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PickerState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };
    match msg {
        WM_HOTKEY if wparam.0 as i32 == ESCAPE_HOTKEY_ID => {
            st.complete(hwnd, String::new());
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMEOUT_TIMER_ID => {
            st.complete(hwnd, String::new());
            LRESULT(0)
        }
        WM_SETCURSOR => {
            unsafe {
                let _ = SetCursor(Some(st.cursor));
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            if st.held_button == 0 {
                st.held_button = 1;
                let mut pt = POINT::default();
                let _ = unsafe { GetCursorPos(&mut pt) };
                st.pressed = pt;
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            if st.held_button == 0 {
                st.held_button = 2;
                let mut pt = POINT::default();
                let _ = unsafe { GetCursorPos(&mut pt) };
                st.pressed = pt;
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.held_button == 1 {
                let color = st.sample_hex(st.pressed);
                st.complete(hwnd, color);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if st.held_button == 2 {
                st.complete(hwnd, String::new());
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                if st.hotkey_registered {
                    let _ = UnregisterHotKey(Some(hwnd), ESCAPE_HOTKEY_ID);
                    st.hotkey_registered = false;
                }
                let _ = KillTimer(Some(hwnd), TIMEOUT_TIMER_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_picker_thread() -> Result<String, String> {
    let area = unsafe {
        ScreenArea {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    };
    if area.width <= 0 || area.height <= 0 {
        return Err(locales::message("settings.couldNotCaptureScreenForPicker", &[]));
    }
    let snapshot = capture_virtual_screen(&area)?;
    let (cursor, owned_cursor) = create_eyedropper_cursor().unwrap_or_else(|| {
        let fallback = unsafe { LoadCursorW(None, IDC_CROSS) }.unwrap_or_default();
        (fallback, false)
    });

    let class_name = win32::to_wide(&format!(
        "ReplayKitColorPicker_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let title = win32::to_wide(&locales::message("helper.replaykitColorPicker", &[]));
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let black_brush = unsafe { CreateSolidBrush(COLORREF(0)) };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(picker_wnd_proc),
        hInstance: hinstance.into(),
        hCursor: cursor,
        hbrBackground: black_brush,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    let mut state = Box::new(PickerState {
        area,
        snapshot,
        cursor,
        held_button: 0,
        pressed: POINT::default(),
        result: String::new(),
        done: false,
        hotkey_registered: false,
    });

    let res = unsafe {
        if RegisterClassExW(&wc) == 0 {
            Err("RegisterClassExW failed".into())
        } else {
            let hwnd_res = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                state.area.left,
                state.area.top,
                state.area.width,
                state.area.height,
                None,
                None,
                Some(hinstance.into()),
                None,
            );
            match hwnd_res {
                Err(e) => Err(e.to_string()),
                Ok(hwnd) => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *state as *mut PickerState as isize);
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 3, LWA_ALPHA);
                    if RegisterHotKey(Some(hwnd), ESCAPE_HOTKEY_ID, MOD_NOREPEAT, VK_ESCAPE.0 as u32).is_err() {
                        let _ = DestroyWindow(hwnd);
                        Err(locales::message("settings.couldNotReserveEscKey", &[]))
                    } else {
                        state.hotkey_registered = true;
                        let _ = SetTimer(Some(hwnd), TIMEOUT_TIMER_ID, PICK_TIMEOUT_MS, None);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                        let mut msg = MSG::default();
                        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        Ok(state.result.clone())
                    }
                }
            }
        }
    };

    unsafe {
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance.into()));
        let _ = DeleteObject(HGDIOBJ(black_brush.0));
        if owned_cursor {
            let _ = DestroyCursor(cursor);
        }
    }
    res
}

pub fn pick() -> Result<String, String> {
    {
        let mut active = active_gate().lock().unwrap_or_else(|e| e.into_inner());
        if *active {
            return Err(locales::message("helper.aColorPickerIsAlreadyActive", &[]));
        }
        *active = true;
    }
    let handle = std::thread::Builder::new()
        .name("desktop-color-picker".into())
        .spawn(run_picker_thread);
    let outcome = match handle {
        Ok(h) => h.join().unwrap_or_else(|_| Err("Color picker thread panicked".into())),
        Err(e) => Err(e.to_string()),
    };
    *active_gate().lock().unwrap_or_else(|e| e.into_inner()) = false;
    outcome
}
