// account profile picture crop, EXIF orientation handling and PNG persistence
use crate::config;
use crate::locales;
use crate::pipe_client;
use crate::shared::state_layout;
use crate::shared_values::STATE_LAYOUT_PROFILE_PICTURE_FILE;
use crate::win32;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Variant::{VT_I2, VT_I4, VT_UI2, VT_UI4};
use windows::core::PCWSTR;

const SIDE: usize = 256;
const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
const DOTNET_UNIX_EPOCH_TICKS: u128 = 621_355_968_000_000_000;

static HIDDEN: AtomicBool = AtomicBool::new(false);

fn gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

pub fn file_path() -> PathBuf {
    state_layout::resolve(&config::get_replaykit_root(), STATE_LAYOUT_PROFILE_PICTURE_FILE)
}

pub fn is_hidden() -> bool {
    HIDDEN.load(Ordering::Relaxed)
}

// returns .NET UTC ticks of the saved picture, or empty string when missing or hidden
pub fn version() -> String {
    if is_hidden() {
        return String::new();
    }
    let path = file_path();
    let Ok(meta) = fs::metadata(&path) else {
        return String::new();
    };
    let Ok(mtime) = meta.modified() else {
        return String::new();
    };
    let Ok(dur) = mtime.duration_since(UNIX_EPOCH) else {
        return String::new();
    };
    let ticks = DOTNET_UNIX_EPOCH_TICKS + (dur.as_nanos() / 100);
    ticks.to_string()
}

pub fn set_hidden(hidden: bool) -> Value {
    HIDDEN.store(hidden, Ordering::Relaxed);
    pipe_client::send_account_changed();
    json!({
        "ok": true,
        "hidden": hidden,
        "picture": version(),
    })
}

pub fn clear() -> Result<(), String> {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let path = file_path();
    if path.is_file() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// decodes an image from bytes into 32bpp BGRA pixels plus EXIF orientation (1, 3, 6, 8)
pub fn decode_image_bgra(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize, u16), String> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = decode_image_bgra_inner(bytes);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn decode_image_bgra_inner(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize, u16), String> {
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| e.to_string())?;
    let stream = unsafe { wic.CreateStream() }.map_err(|e| e.to_string())?;
    unsafe { stream.InitializeFromMemory(bytes) }.map_err(|e| e.to_string())?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
    }
    .map_err(|e| e.to_string())?;
    let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| e.to_string())?;

    let mut orientation: u16 = 1;
    if let Ok(reader) = unsafe { frame.GetMetadataQueryReader() } {
        for query in ["/app1/ifd/{ushort=274}", "/ifd/{ushort=274}", "System.Photo.Orientation"] {
            let wq = win32::to_wide(query);
            let mut pv = PROPVARIANT::default();
            if unsafe { reader.GetMetadataByName(PCWSTR(wq.as_ptr()), &mut pv) }.is_ok() {
                let val = unsafe {
                    let inner = &*pv.Anonymous.Anonymous;
                    if inner.vt == VT_UI2 {
                        Some(inner.Anonymous.uiVal)
                    } else if inner.vt == VT_I2 {
                        Some(inner.Anonymous.iVal as u16)
                    } else if inner.vt == VT_UI4 {
                        Some(inner.Anonymous.ulVal as u16)
                    } else if inner.vt == VT_I4 {
                        Some(inner.Anonymous.lVal as u16)
                    } else {
                        None
                    }
                };
                unsafe {
                    let _ = PropVariantClear(&mut pv);
                }
                if let Some(o) = val {
                    orientation = o;
                    break;
                }
            }
        }
    }

    let mut w = 0u32;
    let mut h = 0u32;
    unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| e.to_string())?;
    if w == 0 || h == 0 {
        return Err(locales::message("share.theImageIsEmpty", &[]));
    }

    let converter = unsafe { wic.CreateFormatConverter() }.map_err(|e| e.to_string())?;
    unsafe {
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .map_err(|e| e.to_string())?;

    let stride = w * 4;
    let mut pixels = vec![0u8; (stride as usize) * (h as usize)];
    unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut pixels) }
        .map_err(|e| e.to_string())?;
    Ok((pixels, w as usize, h as usize, orientation))
}

fn rotate_bgra(src: &[u8], w: usize, h: usize, orientation: u16) -> (Vec<u8>, usize, usize) {
    match orientation {
        3 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 4;
                    let di = ((h - 1 - y) * w + (w - 1 - x)) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (dst, w, h)
        }
        6 => {
            let (nw, nh) = (h, w);
            let mut dst = vec![0u8; src.len()];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 4;
                    let dx = h - 1 - y;
                    let dy = x;
                    let di = (dy * nw + dx) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (dst, nw, nh)
        }
        8 => {
            let (nw, nh) = (h, w);
            let mut dst = vec![0u8; src.len()];
            for y in 0..h {
                for x in 0..w {
                    let si = (y * w + x) * 4;
                    let dx = y;
                    let dy = w - 1 - x;
                    let di = (dy * nw + dx) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (dst, nw, nh)
        }
        _ => (src.to_vec(), w, h),
    }
}

fn crop_and_resize_square_bgra(src: &[u8], sw: usize, sh: usize, target: usize) -> Vec<u8> {
    let square = sw.min(sh);
    let ox = (sw - square) / 2;
    let oy = (sh - square) / 2;
    let mut dst = vec![0u8; target * target * 4];
    for y in 0..target {
        let sy = ((y as f64 + 0.5) * square as f64 / target as f64 - 0.5)
            .clamp(0.0, (square - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(square - 1);
        let fy = sy - y0 as f64;
        for x in 0..target {
            let sx = ((x as f64 + 0.5) * square as f64 / target as f64 - 0.5)
                .clamp(0.0, (square - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(square - 1);
            let fx = sx - x0 as f64;
            let di = (y * target + x) * 4;
            for c in 0..4 {
                let p00 = src[((oy + y0) * sw + (ox + x0)) * 4 + c] as f64;
                let p10 = src[((oy + y0) * sw + (ox + x1)) * 4 + c] as f64;
                let p01 = src[((oy + y1) * sw + (ox + x0)) * 4 + c] as f64;
                let p11 = src[((oy + y1) * sw + (ox + x1)) * 4 + c] as f64;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                dst[di + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

#[derive(Debug)]
pub enum SaveError {
    InvalidData(String),
    Other(String),
}

pub fn save(source: &Path) -> Result<(), SaveError> {
    let meta = fs::metadata(source).map_err(|_| {
        SaveError::InvalidData(locales::message("share.pickAnImageFileSmallerThan", &[]))
    })?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SOURCE_BYTES {
        return Err(SaveError::InvalidData(locales::message(
            "share.pickAnImageFileSmallerThan",
            &[],
        )));
    }
    let raw = fs::read(source).map_err(|e| SaveError::Other(e.to_string()))?;
    let (pixels, w, h, orientation) =
        decode_image_bgra(&raw).map_err(SaveError::Other)?;
    let (rot, rw, rh) = rotate_bgra(&pixels, w, h, orientation);
    let square = rw.min(rh);
    if square < 1 {
        return Err(SaveError::InvalidData(locales::message("share.theImageIsEmpty", &[])));
    }
    let target = SIDE.min(square);
    let out_bgra = crop_and_resize_square_bgra(&rot, rw, rh, target);

    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let dest = file_path();
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let temp = PathBuf::from(format!(
        "{}.{}.tmp",
        dest.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let save_res = (|| -> Result<(), String> {
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let enc = win32::encode_bgra_wic(&out_bgra, target as u32, target as u32, &temp, false)
                .map_err(|e| e.to_string());
            if init.is_ok() {
                CoUninitialize();
            }
            enc?;
        }
        win32::move_file_replace(&temp, &dest).map_err(|e| e.to_string())
    })();
    let _ = fs::remove_file(&temp);
    save_res.map_err(SaveError::Other)
}
