// primary-desktop JPEG for the overlay-preview backdrop (setup wizard + settings overlay page),
// which asks for a fresh one every second while visible; a grab is shared for 800ms so concurrent
// callers share one capture, never written to disk, and served no-store.
use crate::log;
use crate::shared::windows_env;
use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat32bppBGRA,
    IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

const DESKTOP_PREVIEW_MAX_AGE: Duration = Duration::from_millis(800);
const TARGET_WIDTH: usize = 1280;

#[derive(Default)]
struct PreviewCache {
    jpeg: Option<Vec<u8>>,
    captured_at: Option<Instant>,
}

fn cache() -> &'static Mutex<PreviewCache> {
    static CACHE: OnceLock<Mutex<PreviewCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PreviewCache::default()))
}

// true when a coarse pixel grid is all within a few levels of black -- cheap guard against
// caching a secure-desktop capture
fn is_nearly_black(bgra: &[u8], w: usize, h: usize) -> bool {
    let step_x = (w / 16).max(1);
    let step_y = (h / 16).max(1);
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let idx = (y * w + x) * 4;
            if bgra[idx + 2] > 8 || bgra[idx + 1] > 8 || bgra[idx] > 8 {
                return false;
            }
            x += step_x;
        }
        y += step_y;
    }
    true
}

fn scale_bgra_bilinear(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut dst = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let sy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f64;
        for x in 0..dw {
            let sx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f64;
            let dst_i = (y * dw + x) * 4;
            for c in 0..3 {
                let p00 = src[(y0 * sw + x0) * 4 + c] as f64;
                let p10 = src[(y0 * sw + x1) * 4 + c] as f64;
                let p01 = src[(y1 * sw + x0) * 4 + c] as f64;
                let p11 = src[(y1 * sw + x1) * 4 + c] as f64;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                dst[dst_i + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
            dst[dst_i + 3] = 255;
        }
    }
    dst
}

fn encode_jpeg_in_memory(bgra: &[u8], w: u32, h: u32) -> io::Result<Vec<u8>> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> io::Result<Vec<u8>> {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| io::Error::other(e.to_string()))?;
            let istream = CreateStreamOnHGlobal(HGLOBAL::default(), true)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let wic_stream = wic
                .CreateStream()
                .map_err(|e| io::Error::other(e.to_string()))?;
            wic_stream
                .InitializeFromIStream(&istream)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let encoder = wic
                .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                .map_err(|e| io::Error::other(e.to_string()))?;
            encoder
                .Initialize(&wic_stream, WICBitmapEncoderNoCache)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mut frame: Option<IWICBitmapFrameEncode> = None;
            let mut bag = None;
            encoder
                .CreateNewFrame(&mut frame, &mut bag)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let frame = frame.ok_or_else(|| io::Error::other("CreateNewFrame returned null"))?;
            frame
                .Initialize(bag.as_ref())
                .map_err(|e| io::Error::other(e.to_string()))?;
            frame
                .SetSize(w, h)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mut pf = GUID_WICPixelFormat32bppBGRA;
            frame
                .SetPixelFormat(&mut pf)
                .map_err(|e| io::Error::other(e.to_string()))?;
            frame
                .WritePixels(h, w * 4, bgra)
                .map_err(|e| io::Error::other(e.to_string()))?;
            frame.Commit().map_err(|e| io::Error::other(e.to_string()))?;
            encoder
                .Commit()
                .map_err(|e| io::Error::other(e.to_string()))?;

            let hglobal = GetHGlobalFromStream(&istream)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let size = GlobalSize(hglobal);
            if size == 0 {
                return Err(io::Error::other("Empty JPEG stream"));
            }
            let ptr = GlobalLock(hglobal) as *const u8;
            if ptr.is_null() {
                return Err(io::Error::other("GlobalLock failed"));
            }
            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(hglobal);
            Ok(bytes)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

fn capture_screen_bgra(x: i32, y: i32, w: i32, h: i32) -> io::Result<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(io::Error::other("GetDC failed"));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return Err(io::Error::other("CreateCompatibleDC failed"));
        }
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(io::Error::other("CreateCompatibleBitmap failed"));
        }
        let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
        let blt_ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), x, y, SRCCOPY).is_ok();
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = if blt_ok {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                h as u32,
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
        ReleaseDC(None, screen_dc);
        if !blt_ok || lines == 0 {
            return Err(io::Error::other("Desktop screen capture failed"));
        }
        Ok(buf)
    }
}

// capture and cache the primary screen as a downscaled JPEG; returns None when there is no usable
// screen or capture fails, and a near-black grab (secure desktop up) is returned without caching
pub fn get_desktop_preview_jpeg() -> Option<Vec<u8>> {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let (Some(bytes), Some(at)) = (&guard.jpeg, guard.captured_at)
        && at.elapsed() < DESKTOP_PREVIEW_MAX_AGE
    {
        return Some(bytes.clone());
    }
    let primary = windows_env::primary_monitor()?;
    let b = primary.bounds;
    if b.width <= 0 || b.height <= 0 {
        return None;
    }
    let scale = (TARGET_WIDTH as f64 / b.width as f64).min(1.0);
    let out_w = ((b.width as f64 * scale).round_ties_even() as usize).max(1);
    let out_h = ((b.height as f64 * scale).round_ties_even() as usize).max(1);
    let full = match capture_screen_bgra(b.x, b.y, b.width, b.height) {
        Ok(buf) => buf,
        Err(e) => {
            log::write(&format!("desktop-preview capture failed: {e}"));
            return None;
        }
    };
    let black = is_nearly_black(&full, b.width as usize, b.height as usize);
    let scaled = scale_bgra_bilinear(&full, b.width as usize, b.height as usize, out_w, out_h);
    let jpeg = match encode_jpeg_in_memory(&scaled, out_w as u32, out_h as u32) {
        Ok(bytes) => bytes,
        Err(e) => {
            log::write(&format!("desktop-preview capture failed: {e}"));
            return None;
        }
    };
    if !black {
        guard.jpeg = Some(jpeg.clone());
        guard.captured_at = Some(Instant::now());
    }
    Some(jpeg)
}
