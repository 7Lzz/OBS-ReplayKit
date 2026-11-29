// the icon windows shows for a program, drawn into a png of the size asked for; it is drawn over black and over white so the alpha of icons without an alpha channel is worked out too
use std::path::Path;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject, FillRect,
    GetDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{ExtractIconExW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx, HICON};
use windows::core::PCWSTR;

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

pub fn icon_count(path: &Path) -> u32 {
    let w = wide(path);
    unsafe { ExtractIconExW(PCWSTR(w.as_ptr()), -1, None, None, 0) }
}

fn draw(icon: HICON, size: i32, background: u32) -> Result<Vec<u8>, String> {
    unsafe {
        let screen = GetDC(Some(HWND::default()));
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(Some(HWND::default()), screen);
        if dc.is_invalid() {
            return Err("no drawing context".into());
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return Err("no bitmap".into());
        };
        let old = SelectObject(dc, HGDIOBJ(bitmap.0));
        let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(background));
        let _ = FillRect(dc, &RECT { left: 0, top: 0, right: size, bottom: size }, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let drawn = DrawIconEx(dc, 0, 0, icon, size, size, 0, None, DI_NORMAL);
        let len = (size * size * 4) as usize;
        let pixels = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(dc);
        drawn.map_err(|e| e.to_string())?;
        Ok(pixels)
    }
}

pub fn save_associated_icon_png(path: &Path, dst: &Path, size: i32) -> Result<(), String> {
    // com must be initialized on worker threads for both SHGetFileInfoW and wic encoding
    let com_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let res = save_associated_icon_png_inner(path, dst, size);
    if com_init.is_ok() {
        unsafe { CoUninitialize() };
    }
    res
}

fn save_associated_icon_png_inner(path: &Path, dst: &Path, size: i32) -> Result<(), String> {
    // the large icon the shell associates with the file
    let w = wide(path);
    let mut info = SHFILEINFOW::default();
    let got = unsafe { SHGetFileInfoW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut info), std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON) };
    let icon = info.hIcon;
    if got == 0 || icon.is_invalid() {
        return Err("no icon".into());
    }
    let black = draw(icon, size, 0x000000);
    let white = draw(icon, size, 0xFFFFFF);
    unsafe {
        let _ = DestroyIcon(icon);
    }
    let (black, white) = (black?, white?);
    let mut out = vec![0u8; black.len()];
    for i in (0..black.len()).step_by(4) {
        // over black a pixel is its colour times alpha; over white it is that plus the white let thru
        let mut alpha = 255i32;
        for c in 0..3 {
            alpha = alpha.min(255 - (white[i + c] as i32 - black[i + c] as i32).max(0));
        }
        let alpha = alpha.clamp(0, 255);
        out[i + 3] = alpha as u8;
        for c in 0..3 {
            out[i + c] = if alpha == 0 { 0 } else { ((black[i + c] as i32 * 255 + alpha / 2) / alpha).min(255) as u8 };
        }
    }
    crate::win32::encode_bgra_wic(&out, size as u32, size as u32, dst, false).map_err(|e| e.to_string())
}
