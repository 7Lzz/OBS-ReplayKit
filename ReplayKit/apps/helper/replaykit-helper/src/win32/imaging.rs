use super::to_wide;
// Win32 and COM interop for window management, job objects, processes, files, Explorer, clipboard, DPAPI, thumbnails, and icons
use crate::state::constants;
use std::io;
use std::path::Path;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ, SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::core::PCWSTR;
pub fn save_shell_thumbnail(src: &Path, dst: &Path) -> io::Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = save_shell_thumbnail_inner(src, dst);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn save_shell_thumbnail_inner(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide(&src.to_string_lossy());
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(src_w.as_ptr()), None) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    let hbmp: HBITMAP = unsafe {
        factory.GetImage(
            windows::Win32::Foundation::SIZE { cx: 480, cy: 270 },
            SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;

    let result = (|| -> io::Result<()> {
        let mut bm = BITMAP::default();
        if unsafe {
            GetObjectW(
                HGDIOBJ(hbmp.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            )
        } == 0
        {
            return Err(io::Error::other("GetObjectW failed"));
        }
        let sw = bm.bmWidth.max(1) as usize;
        let sh = bm.bmHeight.unsigned_abs().max(1) as usize;
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sw as i32,
                biHeight: -(sh as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut src_bgra = vec![0u8; sw * sh * 4];
        let hdc = unsafe { CreateCompatibleDC(None) };
        let old = unsafe { SelectObject(hdc, HGDIOBJ(hbmp.0)) };
        let lines = unsafe {
            GetDIBits(
                hdc,
                hbmp,
                0,
                sh as u32,
                Some(src_bgra.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        unsafe {
            SelectObject(hdc, old);
            let _ = DeleteDC(hdc);
        }
        if lines == 0 {
            return Err(io::Error::other("GetDIBits failed"));
        }

        // letterbox onto 480x270 black canvas using bilinear sampling
        const CW: usize = 480;
        const CH: usize = 270;
        let mut canvas = vec![0u8; CW * CH * 4];
        for px in canvas.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let scale = (CW as f64 / sw as f64).min(CH as f64 / sh as f64);
        let dw = ((sw as f64 * scale).round() as usize).clamp(1, CW);
        let dh = ((sh as f64 * scale).round() as usize).clamp(1, CH);
        let ox = (CW - dw) / 2;
        let oy = (CH - dh) / 2;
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
                let dst_i = ((oy + y) * CW + (ox + x)) * 4;
                for c in 0..3 {
                    let p00 = src_bgra[(y0 * sw + x0) * 4 + c] as f64;
                    let p10 = src_bgra[(y0 * sw + x1) * 4 + c] as f64;
                    let p01 = src_bgra[(y1 * sw + x0) * 4 + c] as f64;
                    let p11 = src_bgra[(y1 * sw + x1) * 4 + c] as f64;
                    let top = p00 + (p10 - p00) * fx;
                    let bot = p01 + (p11 - p01) * fx;
                    canvas[dst_i + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
                }
                canvas[dst_i + 3] = 255;
            }
        }
        encode_bgra_wic(&canvas, CW as u32, CH as u32, dst, true)
    })();

    unsafe {
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
    }
    result
}

// writes top-down 32bpp BGRA rows into an encoder frame; SetPixelFormat swaps in the format the encoder takes (24 bit BGR for JPEG, which has no alpha), so the rows are converted to it and any other format is refused
pub fn write_bgra_frame(frame: &IWICBitmapFrameEncode, w: u32, h: u32, stride: u32, bgra: &[u8]) -> io::Result<()> {
    let mut pf = GUID_WICPixelFormat32bppBGRA;
    unsafe { frame.SetPixelFormat(&mut pf) }.map_err(|e| io::Error::other(e.to_string()))?;
    if pf == GUID_WICPixelFormat32bppBGRA {
        return unsafe { frame.WritePixels(h, stride, bgra) }.map_err(|e| io::Error::other(e.to_string()));
    }
    if pf != GUID_WICPixelFormat24bppBGR {
        return Err(io::Error::other("WIC encoder wants an unsupported pixel format"));
    }
    let (w, h, stride) = (w as usize, h as usize, stride as usize);
    if stride < w * 4 || bgra.len() < stride * h.saturating_sub(1) + w * 4 {
        return Err(io::Error::other("BGRA buffer is smaller than its frame"));
    }
    let mut bgr = Vec::with_capacity(w * h * 3);
    for row in 0..h {
        for px in bgra[row * stride..row * stride + w * 4].as_chunks::<4>().0 {
            bgr.extend_from_slice(&px[..3]);
        }
    }
    unsafe { frame.WritePixels(h as u32, (w * 3) as u32, &bgr) }.map_err(|e| io::Error::other(e.to_string()))
}

// encodes top-down 32bpp BGRA pixels to JPEG or PNG via WIC
pub fn encode_bgra_wic(bgra: &[u8], w: u32, h: u32, dst: &Path, jpeg: bool) -> io::Result<()> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| io::Error::other(e.to_string()))?;
        let stream = wic
            .CreateStream()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let dst_w = to_wide(&dst.to_string_lossy());
        stream
            .InitializeFromFilename(PCWSTR(dst_w.as_ptr()), 0x40000000) // GENERIC_WRITE
            .map_err(|e| io::Error::other(e.to_string()))?;
        let format = if jpeg {
            &GUID_ContainerFormatJpeg
        } else {
            &GUID_ContainerFormatPng
        };
        let encoder = wic
            .CreateEncoder(format, std::ptr::null())
            .map_err(|e| io::Error::other(e.to_string()))?;
        encoder
            .Initialize(&stream, windows::Win32::Graphics::Imaging::WICBitmapEncoderNoCache)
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
        write_bgra_frame(&frame, w, h, w * 4, bgra)?;
        frame.Commit().map_err(|e| io::Error::other(e.to_string()))?;
        encoder
            .Commit()
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(())
    }
}

// converts png/jpg/bmp/ico to multi-resolution .ico (16..64 bmp dib, 128/256 png) using wic
pub fn convert_image_to_ico(src_path: &Path, dest_path: &Path) -> io::Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = convert_image_to_ico_inner(src_path, dest_path);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn convert_image_to_ico_inner(src_path: &Path, dest_path: &Path) -> io::Result<()> {
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    let src_w = to_wide(&src_path.to_string_lossy());
    let decoder = unsafe {
        wic.CreateDecoderFromFilename(
            PCWSTR(src_w.as_ptr()),
            None,
            windows::Win32::Foundation::GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    let frame0 = unsafe { decoder.GetFrame(0) }.map_err(|e| io::Error::other(e.to_string()))?;
    let sizes: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];
    let mut frames: Vec<Vec<u8>> = Vec::with_capacity(sizes.len());

    for sz in sizes {
        let scaler = unsafe { wic.CreateBitmapScaler() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe { scaler.Initialize(&frame0, sz, sz, WICBitmapInterpolationModeFant) }
            .map_err(|e| io::Error::other(e.to_string()))?;
        let conv = unsafe { wic.CreateFormatConverter() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe {
            conv.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        let stride = sz * 4;
        let mut pixels = vec![0u8; (stride * sz) as usize];
        unsafe { conv.CopyPixels(std::ptr::null(), stride, &mut pixels) }
            .map_err(|e| io::Error::other(e.to_string()))?;

        if sz >= 128 {
            // encode png via temp file in scratch dir
            let tmp = constants::scratch_dir().join(format!("ico_{}_{}.png", uuid::Uuid::new_v4().simple(), sz));
            let _ = std::fs::create_dir_all(constants::scratch_dir());
            encode_bgra_wic(&pixels, sz, sz, &tmp, false)?;
            let bytes = std::fs::read(&tmp)?;
            let _ = std::fs::remove_file(&tmp);
            frames.push(bytes);
        } else {
            frames.push(ico_bmp_frame(&pixels, sz));
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = (6 + 16 * sizes.len()) as u32;
    for (i, &sz) in sizes.iter().enumerate() {
        let dim = if sz >= 256 { 0u8 } else { sz as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(frames[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += frames[i].len() as u32;
    }
    for f in frames {
        out.extend_from_slice(&f);
    }
    if let Some(p) = dest_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    std::fs::write(dest_path, out)
}

fn ico_bmp_frame(top_down_bgra: &[u8], sz: u32) -> Vec<u8> {
    let w = sz as usize;
    let h = sz as usize;
    let mask_stride = w.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + w * h * 4 + mask_stride * h);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(sz as i32).to_le_bytes());
    out.extend_from_slice(&((sz * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        out.extend_from_slice(&top_down_bgra[y * w * 4..(y + 1) * w * 4]);
    }
    out.resize(out.len() + mask_stride * h, 0);
    out
}

