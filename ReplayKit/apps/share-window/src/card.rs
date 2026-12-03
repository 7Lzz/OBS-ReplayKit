// reads the card image the helper renders, a png with its text already drawn in, so the window itself never draws text
use windows::Win32::Foundation::{E_INVALIDARG, GENERIC_READ};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICBitmapDecoder, IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{PCWSTR, Result as WinResult};

use crate::log::log;

const SWIRL_MASK_PNG: &[u8] = include_bytes!("../../../resources/icons/share/obs-swirl-mask.png");

#[derive(Default)]
pub struct CardImage {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

fn decode_png(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder) -> WinResult<CardImage> {
    unsafe {
        let container = decoder.GetContainerFormat()?;
        if container != GUID_ContainerFormatPng {
            return Err(E_INVALIDARG.into());
        }
        let frame = decoder.GetFrame(0)?;
        let mut width = 0u32;
        let mut height = 0u32;
        frame.GetSize(&mut width, &mut height)?;
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(E_INVALIDARG.into());
        }
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        converter.CopyPixels(std::ptr::null(), width * 4, &mut pixels)?;
        Ok(CardImage {
            pixels,
            width,
            height,
        })
    }
}

// straight bgra pixels of a png no larger than 8k on a side, or None when the file is missing or is not one
pub fn load_card_image(path: &str) -> Option<CardImage> {
    let path_w = crate::wide_null(path);
    let res: WinResult<CardImage> = (|| unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(
            PCWSTR(path_w.as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        decode_png(&factory, &decoder)
    })();
    match res {
        Ok(img) => Some(img),
        Err(e) => {
            log!(
                "could not read the card image {}: 0x{:08x}",
                path,
                e.code().0 as u32
            );
            None
        }
    }
}

// the bundled obs swirl mask, decoded the same way; None when it could not be decoded
pub fn load_swirl_mask() -> Option<CardImage> {
    let res: WinResult<CardImage> = (|| unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(SWIRL_MASK_PNG)?;
        let decoder = factory.CreateDecoderFromStream(
            &stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnLoad,
        )?;
        decode_png(&factory, &decoder)
    })();
    match res {
        Ok(img) => Some(img),
        Err(e) => {
            log!(
                "could not decode the obs swirl mask: 0x{:08x}",
                e.code().0 as u32
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    #[test]
    fn decodes_bundled_swirl_mask_png() {
        let co = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let img = load_swirl_mask().expect("bundled obs-swirl-mask.png must decode via WIC");
        assert!(img.width > 0 && img.width <= 8192);
        assert!(img.height > 0 && img.height <= 8192);
        assert_eq!(img.pixels.len(), (img.width as usize) * (img.height as usize) * 4);
        if co.is_ok() {
            unsafe { CoUninitialize() };
        }
    }
}
