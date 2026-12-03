// draws the share window: the obs program frames the plugin copies into the shared texture, or the be right back card over its ground, letterboxed into the window the way the obs projector drew it, with the card fading in over the frame it replaces and out again
use std::ffi::c_void;

use windows::Win32::Foundation::{HANDLE, HWND, LUID, RECT, S_OK, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, D3D11CreateDevice,
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIFactory2, IDXGIFactory4, IDXGIKeyedMutex,
    IDXGIResource, IDXGISwapChain1,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{HRESULT, Interface};

use crate::card::{CardImage, load_swirl_mask};
use crate::log::log;
use crate::protocol::adapter_luid_value;

const SHADER_VS_MAIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/VsMain.cso"));
const SHADER_PS_MAIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/PsMain.cso"));
const SHADER_PS_GROUND: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/PsGround.cso"));

// typeless, since obs only opens the typeless 8 bit formats and makes both a plain and an srgb view of what it opens
const SHARED_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_TYPELESS;
const VIEW_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
// how dark the last frame gets under a card drawn over it
const DIMMED_BRIGHTNESS: f32 = 0.35;
// the plain card while no card image was given
const PLAIN_CARD: [f32; 3] = [0.094, 0.094, 0.106];

// what the card is drawn over: the moving ground of the theme card, nothing since it is a picture with its own ground, the last frame dimmed, or the card video
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CardMode {
    Theme,
    Full,
    OverLastFrame,
    OverVideo,
}

#[derive(Clone, Copy, Default)]
pub struct Backdrop {
    pub ground: [f32; 3],
    pub accent: [f32; 3],
}

#[derive(Clone, Copy)]
pub struct CardShow {
    pub opacity: f32,
    pub lift: f32,
    pub seconds: f64,
    pub shine_seed: f32,
}

impl Default for CardShow {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            lift: 0.0,
            seconds: 0.0,
            shine_seed: 0.0,
        }
    }
}

#[repr(C)]
struct DrawConstants {
    brightness: f32,
    keep_alpha: f32,
    opacity: f32,
    unused: f32,
}

#[repr(C)]
struct GroundConstants {
    ground: [f32; 4],
    accent: [f32; 4],
    motion: [f32; 4],
}

// the swirl mask is grey, so one channel of it is kept, a quarter of the memory of the bgra it decodes to
fn make_mask_view(device: &ID3D11Device, image: &CardImage) -> Option<ID3D11ShaderResourceView> {
    let count = (image.width as usize) * (image.height as usize);
    let mut red = Vec::with_capacity(count);
    for i in 0..count {
        red.push(image.pixels[i * 4 + 2]);
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: image.width,
        Height: image.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: red.as_ptr() as *const c_void,
        SysMemPitch: image.width,
        SysMemSlicePitch: 0,
    };
    unsafe {
        let mut tex: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&desc, Some(&data), Some(&mut tex)).ok()?;
        let tex = tex?;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .ok()?;
        srv
    }
}

fn make_image_view(
    device: &ID3D11Device,
    pixels: &[u8],
    width: u32,
    height: u32,
) -> Option<ID3D11ShaderResourceView> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: VIEW_FORMAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr() as *const c_void,
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    unsafe {
        let mut tex: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&desc, Some(&data), Some(&mut tex)).ok()?;
        let tex = tex?;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .ok()?;
        srv
    }
}

// a picture of that size centred in the area: the whole of it with bars, or covering the area so its edges fall outside
fn place(width: u32, height: u32, area: D3D11_VIEWPORT, cover: bool) -> D3D11_VIEWPORT {
    let across = area.Width / width as f32;
    let down = area.Height / height as f32;
    let scale = if cover {
        across.max(down)
    } else {
        across.min(down)
    };
    let w = width as f32 * scale;
    let h = height as f32 * scale;
    D3D11_VIEWPORT {
        TopLeftX: area.TopLeftX + (area.Width - w) / 2.0,
        TopLeftY: area.TopLeftY + (area.Height - h) / 2.0,
        Width: w,
        Height: h,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

fn find_adapter(factory: &IDXGIFactory1, luid: u64) -> Option<IDXGIAdapter1> {
    unsafe {
        if luid != 0 {
            if let Ok(factory4) = factory.cast::<IDXGIFactory4>() {
                let wanted = LUID {
                    LowPart: (luid & 0xffff_ffff) as u32,
                    HighPart: (luid >> 32) as i32,
                };
                if let Ok(adapter) = factory4.EnumAdapterByLuid::<IDXGIAdapter1>(wanted) {
                    return Some(adapter);
                }
            }
            log!(
                "the adapter obs renders on (luid {:016x}) was not found, using the default one",
                luid
            );
        }
        factory.EnumAdapters1(0).ok()
    }
}

pub struct Renderer {
    window: HWND,
    adapter_luid: u64,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    swap_chain: Option<IDXGISwapChain1>,
    target: Option<ID3D11RenderTargetView>,
    target_width: u32,
    target_height: u32,

    vertex_shader: Option<ID3D11VertexShader>,
    pixel_shader: Option<ID3D11PixelShader>,
    ground_shader: Option<ID3D11PixelShader>,
    ground_constants: Option<ID3D11Buffer>,
    sampler: Option<ID3D11SamplerState>,
    constants: Option<ID3D11Buffer>,
    blend_on: Option<ID3D11BlendState>,
    clip_on: Option<ID3D11RasterizerState>,

    shared: Option<ID3D11Texture2D>,
    shared_mutex: Option<IDXGIKeyedMutex>,
    shared_handle: u32,
    shared_width: u32,
    shared_height: u32,

    frame: Option<ID3D11Texture2D>,
    frame_view: Option<ID3D11ShaderResourceView>,
    has_frame: bool,

    swirl_view: Option<ID3D11ShaderResourceView>,
    ground_texture: Option<ID3D11Texture2D>,
    ground_target: Option<ID3D11RenderTargetView>,
    ground_view: Option<ID3D11ShaderResourceView>,
    ground_width: u32,
    ground_height: u32,
    card_view: Option<ID3D11ShaderResourceView>,
    card_width: u32,
    card_height: u32,
    card_mode: CardMode,

    video: Option<ID3D11Texture2D>,
    video_view: Option<ID3D11ShaderResourceView>,
    video_width: u32,
    video_height: u32,
    video_fill: bool,

    backdrop: Backdrop,
    has_backdrop: bool,
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            window: HWND::default(),
            adapter_luid: 0,
            device: None,
            context: None,
            swap_chain: None,
            target: None,
            target_width: 0,
            target_height: 0,
            vertex_shader: None,
            pixel_shader: None,
            ground_shader: None,
            ground_constants: None,
            sampler: None,
            constants: None,
            blend_on: None,
            clip_on: None,
            shared: None,
            shared_mutex: None,
            shared_handle: 0,
            shared_width: 0,
            shared_height: 0,
            frame: None,
            frame_view: None,
            has_frame: false,
            swirl_view: None,
            ground_texture: None,
            ground_target: None,
            ground_view: None,
            ground_width: 0,
            ground_height: 0,
            card_view: None,
            card_width: 0,
            card_height: 0,
            card_mode: CardMode::Full,
            video: None,
            video_view: None,
            video_width: 0,
            video_height: 0,
            video_fill: false,
            backdrop: Backdrop::default(),
            has_backdrop: false,
        }
    }

    pub fn init(&mut self, window_handle: HWND, luid: u64) -> bool {
        self.release();
        self.window = window_handle;
        let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
            Ok(f) => f,
            Err(e) => {
                log!(
                    "could not create the dxgi factory: 0x{:08x}",
                    e.code().0 as u32
                );
                return false;
            }
        };
        let Some(adapter) = find_adapter(&factory, luid) else {
            log!("no graphics adapter was found");
            return false;
        };
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(d) => d,
            Err(_) => return false,
        };
        self.adapter_luid = adapter_luid_value(desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);
        let adapter_base: IDXGIAdapter = match adapter.cast() {
            Ok(a) => a,
            Err(_) => return false,
        };
        let levels = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        let res = unsafe {
            D3D11CreateDevice(
                Some(&adapter_base),
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if let Err(e) = res {
            log!(
                "could not create the d3d11 device: 0x{:08x}",
                e.code().0 as u32
            );
            return false;
        }
        self.device = device;
        self.context = context;
        let desc_end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let adapter_name = String::from_utf16_lossy(&desc.Description[..desc_end]);
        log!(
            "rendering on {} (luid {:016x})",
            adapter_name,
            self.adapter_luid
        );

        let factory2: IDXGIFactory2 = match unsafe { adapter.GetParent() } {
            Ok(f) => f,
            Err(_) => {
                log!("the dxgi factory has no flip model support");
                return false;
            }
        };
        let chain_desc = DXGI_SWAP_CHAIN_DESC1 {
            Format: VIEW_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let swap_chain = match unsafe {
            factory2.CreateSwapChainForHwnd(
                self.device.as_ref().unwrap(),
                self.window,
                &chain_desc,
                None,
                None,
            )
        } {
            Ok(sc) => sc,
            Err(e) => {
                log!(
                    "could not create the swap chain: 0x{:08x}",
                    e.code().0 as u32
                );
                return false;
            }
        };
        unsafe {
            let _ = factory2.MakeWindowAssociation(
                self.window,
                DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES,
            );
        }
        self.swap_chain = Some(swap_chain);
        self.create_pipeline() && self.create_targets()
    }

    pub fn release(&mut self) {
        if let Some(ctx) = &self.context {
            unsafe {
                ctx.ClearState();
                ctx.Flush();
            }
        }
        self.card_view = None;
        self.swirl_view = None;
        self.ground_view = None;
        self.ground_target = None;
        self.ground_texture = None;
        self.ground_width = 0;
        self.ground_height = 0;
        self.video_view = None;
        self.video = None;
        self.video_width = 0;
        self.video_height = 0;
        self.frame_view = None;
        self.frame = None;
        self.shared_mutex = None;
        self.shared = None;
        self.shared_handle = 0;
        self.shared_width = 0;
        self.shared_height = 0;
        self.has_frame = false;
        self.blend_on = None;
        self.clip_on = None;
        self.constants = None;
        self.ground_constants = None;
        self.ground_shader = None;
        self.sampler = None;
        self.pixel_shader = None;
        self.vertex_shader = None;
        self.target = None;
        self.swap_chain = None;
        self.context = None;
        self.device = None;
    }

    fn create_pipeline(&mut self) -> bool {
        let device = self.device.as_ref().unwrap();
        unsafe {
            let mut vs = None;
            let mut ps = None;
            let mut gs = None;
            if device
                .CreateVertexShader(SHADER_VS_MAIN, None, Some(&mut vs))
                .is_err()
                || device
                    .CreatePixelShader(SHADER_PS_MAIN, None, Some(&mut ps))
                    .is_err()
                || device
                    .CreatePixelShader(SHADER_PS_GROUND, None, Some(&mut gs))
                    .is_err()
            {
                log!("could not create the shaders");
                return false;
            }
            self.vertex_shader = vs;
            self.pixel_shader = ps;
            self.ground_shader = gs;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            let buffer_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<DrawConstants>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let ground_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<GroundConstants>() as u32,
                ..buffer_desc
            };
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_ZERO,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            // a filled video is cut to the card area so it never spills over the bars around the card
            let raster_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ScissorEnable: true.into(),
                ..Default::default()
            };
            let mut sampler = None;
            let mut constants = None;
            let mut ground_constants = None;
            let mut blend_on = None;
            let mut clip_on = None;
            if device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .is_err()
                || device
                    .CreateBuffer(&buffer_desc, None, Some(&mut constants))
                    .is_err()
                || device
                    .CreateBuffer(&ground_desc, None, Some(&mut ground_constants))
                    .is_err()
                || device
                    .CreateBlendState(&blend_desc, Some(&mut blend_on))
                    .is_err()
                || device
                    .CreateRasterizerState(&raster_desc, Some(&mut clip_on))
                    .is_err()
            {
                log!("could not create the draw states");
                return false;
            }
            self.sampler = sampler;
            self.constants = constants;
            self.ground_constants = ground_constants;
            self.blend_on = blend_on;
            self.clip_on = clip_on;
        }
        // the swirl only decorates the theme ground, so without it that ground is drawn plain rather than the window refusing to show anything
        self.swirl_view = load_swirl_mask().and_then(|swirl| make_mask_view(device, &swirl));
        if self.swirl_view.is_none() {
            log!("could not load the bundled obs swirl mask, so the theme ground stays still");
        }
        true
    }

    fn create_targets(&mut self) -> bool {
        self.target = None;
        let Some(swap_chain) = &self.swap_chain else {
            return false;
        };
        let Some(device) = &self.device else {
            return false;
        };
        unsafe {
            let back_buffer: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
                Ok(b) => b,
                Err(e) => {
                    log!(
                        "could not get the swap chain buffer: 0x{:08x}",
                        e.code().0 as u32
                    );
                    return false;
                }
            };
            let mut rtv = None;
            if let Err(e) = device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv)) {
                log!(
                    "could not get the swap chain buffer: 0x{:08x}",
                    e.code().0 as u32
                );
                return false;
            }
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            back_buffer.GetDesc(&mut desc);
            self.target = rtv;
            self.target_width = desc.Width;
            self.target_height = desc.Height;
        }
        true
    }

    pub fn adapter_luid(&self) -> u64 {
        self.adapter_luid
    }

    pub fn resize(&mut self) -> bool {
        let Some(swap_chain) = &self.swap_chain else {
            return false;
        };
        let Some(ctx) = &self.context else {
            return false;
        };
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(self.window, &mut client);
        }
        let width = (client.right - client.left).max(1) as u32;
        let height = (client.bottom - client.top).max(1) as u32;
        if width == self.target_width && height == self.target_height {
            return true;
        }
        unsafe {
            ctx.OMSetRenderTargets(None, None);
        }
        self.target = None;
        if let Err(e) = unsafe {
            swap_chain.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, Default::default())
        } {
            log!(
                "could not resize the swap chain to {}x{}: 0x{:08x}",
                width,
                height,
                e.code().0 as u32
            );
            return false;
        }
        self.create_targets()
    }

    pub fn create_shared_texture(&mut self, width: u32, height: u32) -> bool {
        self.shared_mutex = None;
        self.shared = None;
        self.frame_view = None;
        self.frame = None;
        self.shared_handle = 0;
        self.shared_width = 0;
        self.shared_height = 0;
        self.has_frame = false;
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            log!("refused a shared texture of {}x{}", width, height);
            return false;
        }
        let Some(device) = &self.device else {
            return false;
        };
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: SHARED_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
            ..Default::default()
        };
        let mut shared_tex = None;
        if let Err(e) = unsafe { device.CreateTexture2D(&desc, None, Some(&mut shared_tex)) } {
            log!(
                "could not create the shared texture {}x{}: 0x{:08x}",
                width,
                height,
                e.code().0 as u32
            );
            return false;
        }
        let shared_tex = shared_tex.unwrap();
        let resource: IDXGIResource = match shared_tex.cast() {
            Ok(r) => r,
            Err(_) => {
                log!("could not share the texture");
                return false;
            }
        };
        let handle: HANDLE = match unsafe { resource.GetSharedHandle() } {
            Ok(h) => h,
            Err(_) => {
                log!("could not share the texture");
                return false;
            }
        };
        let mutex: IDXGIKeyedMutex = match shared_tex.cast() {
            Ok(m) => m,
            Err(_) => {
                log!("could not share the texture");
                return false;
            }
        };

        desc.MiscFlags = 0;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let view_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: VIEW_FORMAT,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut frame_tex = None;
        let mut frame_srv = None;
        unsafe {
            if device.CreateTexture2D(&desc, None, Some(&mut frame_tex)).is_err() {
                log!("could not create the frame copy");
                return false;
            }
            let ft = frame_tex.as_ref().unwrap();
            if device
                .CreateShaderResourceView(ft, Some(&view_desc), Some(&mut frame_srv))
                .is_err()
            {
                log!("could not create the frame copy");
                return false;
            }
        }
        self.shared = Some(shared_tex);
        self.shared_mutex = Some(mutex);
        self.frame = frame_tex;
        self.frame_view = frame_srv;
        // legacy shared handles are 32 bit values that any process on the same adapter opens
        self.shared_handle = handle.0 as usize as u32;
        self.shared_width = width;
        self.shared_height = height;
        log!(
            "shared texture {}x{} ready (handle {:08x})",
            width,
            height,
            self.shared_handle
        );
        true
    }

    pub fn shared_handle(&self) -> u32 {
        self.shared_handle
    }

    pub fn shared_width(&self) -> u32 {
        self.shared_width
    }

    pub fn shared_height(&self) -> u32 {
        self.shared_height
    }

    pub fn shared_format(&self) -> u32 {
        SHARED_FORMAT.0 as u32
    }

    // copies the shared texture into the last frame; false when the plugin held it or nothing was shared yet
    pub fn take_frame(&mut self) -> bool {
        if self.shared_handle == 0 {
            return false;
        }
        let Some(mutex) = &self.shared_mutex else {
            return false;
        };
        // call through the vtable directly so WAIT_TIMEOUT (0x102) and WAIT_ABANDONED (0x80) are never mistaken for S_OK
        let mut hr = unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), 0, 4) };
        if hr == HRESULT(WAIT_TIMEOUT.0 as i32) {
            return false;
        }
        if hr == S_OK {
            unsafe {
                self.context
                    .as_ref()
                    .unwrap()
                    .CopyResource(self.frame.as_ref().unwrap(), self.shared.as_ref().unwrap());
                hr = (Interface::vtable(mutex).ReleaseSync)(Interface::as_raw(mutex), 0);
            }
        }
        if hr != S_OK {
            log!(
                "the shared texture mutex failed (0x{:08x}); replacing the texture",
                hr.0 as u32
            );
            self.shared_mutex = None;
            self.shared = None;
            self.shared_handle = 0;
            return false;
        }
        self.has_frame = true;
        true
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    pub fn set_card(&mut self, pixels: &[u8], width: u32, height: u32, mode: CardMode) -> bool {
        self.card_view = None;
        let Some(device) = &self.device else {
            return false;
        };
        if width == 0 || height == 0 || pixels.len() != (width as usize) * (height as usize) * 4 {
            return false;
        }
        let Some(srv) = make_image_view(device, pixels, width, height) else {
            log!("could not create the card texture {}x{}", width, height);
            return false;
        };
        self.card_view = Some(srv);
        self.card_width = width;
        self.card_height = height;
        self.card_mode = mode;
        true
    }

    pub fn clear_card(&mut self) {
        self.card_view = None;
        self.card_width = 0;
        self.card_height = 0;
        self.card_mode = CardMode::Full;
    }

    pub fn set_video_frame(&mut self, pixels: &[u8], width: u32, height: u32) -> bool {
        let Some(device) = &self.device else {
            return false;
        };
        let Some(ctx) = &self.context else {
            return false;
        };
        if width == 0 || height == 0 || pixels.len() != (width as usize) * (height as usize) * 4 {
            return false;
        }
        if self.video.is_none() || width != self.video_width || height != self.video_height {
            self.video_view = None;
            self.video = None;
            self.video_width = 0;
            self.video_height = 0;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: VIEW_FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut tex = None;
            let mut srv = None;
            unsafe {
                if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err()
                    || device
                        .CreateShaderResourceView(tex.as_ref().unwrap(), None, Some(&mut srv))
                        .is_err()
                {
                    log!("could not create the video texture {}x{}", width, height);
                    return false;
                }
            }
            self.video = tex;
            self.video_view = srv;
            self.video_width = width;
            self.video_height = height;
        }
        let video = self.video.as_ref().unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if unsafe { ctx.Map(video, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)) }.is_err() {
            return false;
        }
        let row = (width as usize) * 4;
        unsafe {
            let dst_base = mapped.pData as *mut u8;
            for y in 0..height as usize {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(row * y),
                    dst_base.add((mapped.RowPitch as usize) * y),
                    row,
                );
            }
            ctx.Unmap(video, 0);
        }
        true
    }

    pub fn set_video_fill(&mut self, fill: bool) {
        self.video_fill = fill;
    }

    pub fn clear_video(&mut self) {
        self.video_view = None;
        self.video = None;
        self.video_width = 0;
        self.video_height = 0;
    }

    pub fn set_backdrop(&mut self, value: Backdrop) {
        self.backdrop = value;
        self.has_backdrop = true;
    }

    pub fn clear_backdrop(&mut self) {
        self.has_backdrop = false;
    }

    pub fn has_backdrop(&self) -> bool {
        self.has_backdrop
    }

    pub fn has_swirl(&self) -> bool {
        self.swirl_view.is_some()
    }

    pub fn device_lost(hr: HRESULT) -> bool {
        hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
    }

    fn begin_frame(&self) {
        let ctx = self.context.as_ref().unwrap();
        let target = self.target.as_ref().unwrap();
        let black = [0.0f32, 0.0, 0.0, 1.0];
        unsafe {
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            ctx.ClearRenderTargetView(target, &black);
        }
    }

    fn whole(&self) -> D3D11_VIEWPORT {
        D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.target_width as f32,
            Height: self.target_height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }
    }

    fn draw(
        &self,
        view: &ID3D11ShaderResourceView,
        viewport: D3D11_VIEWPORT,
        brightness: f32,
        keep_alpha: bool,
        opacity: f32,
        clip: Option<RECT>,
    ) {
        let ctx = self.context.as_ref().unwrap();
        unsafe {
            ctx.RSSetViewports(Some(&[viewport]));
            if let Some(r) = clip {
                ctx.RSSetState(self.clip_on.as_ref());
                ctx.RSSetScissorRects(Some(&[r]));
            } else {
                ctx.RSSetState(None);
            }
            let blend = keep_alpha || opacity < 1.0;
            let values = DrawConstants {
                brightness,
                keep_alpha: if keep_alpha { 1.0 } else { 0.0 },
                opacity,
                unused: 0.0,
            };
            let cbuf = self.constants.as_ref().unwrap();
            ctx.UpdateSubresource(
                cbuf,
                0,
                None,
                &values as *const DrawConstants as *const c_void,
                0,
                0,
            );
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(self.vertex_shader.as_ref(), None);
            ctx.PSSetShader(self.pixel_shader.as_ref(), None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(cbuf.clone())]));
            ctx.PSSetSamplers(0, Some(std::slice::from_ref(&self.sampler)));
            ctx.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            let factor = [0.0f32; 4];
            ctx.OMSetBlendState(
                if blend { self.blend_on.as_ref() } else { None },
                Some(&factor),
                0xffff_ffff,
            );
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
    }

    // the texture the moving ground is drawn into at half the size of the card, made again only when that size changes
    fn ensure_ground_target(&mut self, width: u32, height: u32) -> bool {
        if self.ground_target.is_some()
            && self.ground_width == width
            && self.ground_height == height
        {
            return true;
        }
        self.ground_view = None;
        self.ground_target = None;
        self.ground_texture = None;
        self.ground_width = 0;
        self.ground_height = 0;
        let device = self.device.as_ref().unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: VIEW_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut tex = None;
        let mut rtv = None;
        let mut srv = None;
        unsafe {
            if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err()
                || device
                    .CreateRenderTargetView(tex.as_ref().unwrap(), None, Some(&mut rtv))
                    .is_err()
                || device
                    .CreateShaderResourceView(tex.as_ref().unwrap(), None, Some(&mut srv))
                    .is_err()
            {
                log!(
                    "could not create the {}x{} texture of the moving ground",
                    width,
                    height
                );
                return false;
            }
        }
        self.ground_texture = tex;
        self.ground_target = rtv;
        self.ground_view = srv;
        self.ground_width = width;
        self.ground_height = height;
        true
    }

    fn draw_ground(
        &mut self,
        viewport: D3D11_VIEWPORT,
        rgb: [f32; 3],
        show: &CardShow,
        moving: Option<Backdrop>,
    ) {
        let mut values = GroundConstants {
            ground: [rgb[0], rgb[1], rgb[2], show.opacity],
            accent: [0.0; 4],
            motion: [0.0; 4],
        };
        let mut area = viewport;
        let half = moving.is_some()
            && self.swirl_view.is_some()
            && viewport.Width > 0.0
            && viewport.Height > 0.0
            && self.ensure_ground_target(
                (viewport.Width / 2.0).ceil() as u32,
                (viewport.Height / 2.0).ceil() as u32,
            );
        if half {
            let mv = moving.unwrap();
            values.accent[0] = mv.accent[0];
            values.accent[1] = mv.accent[1];
            values.accent[2] = mv.accent[2];
            values.ground[3] = 1.0;
            values.motion[0] = viewport.Width / viewport.Height;
            values.motion[1] = show.seconds as f32;
            values.motion[2] = 1.0;
            values.motion[3] = show.shine_seed;
            area = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.ground_width as f32,
                Height: self.ground_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            unsafe {
                self.context
                    .as_ref()
                    .unwrap()
                    .OMSetRenderTargets(Some(std::slice::from_ref(&self.ground_target)), None);
            }
        }
        let ctx = self.context.as_ref().unwrap();
        let gbuf = self.ground_constants.as_ref().unwrap();
        unsafe {
            ctx.UpdateSubresource(
                gbuf,
                0,
                None,
                &values as *const GroundConstants as *const c_void,
                0,
                0,
            );
            ctx.RSSetViewports(Some(&[area]));
            ctx.RSSetState(None);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(self.vertex_shader.as_ref(), None);
            ctx.PSSetShader(self.ground_shader.as_ref(), None);
            ctx.PSSetConstantBuffers(1, Some(&[Some(gbuf.clone())]));
            ctx.PSSetSamplers(0, Some(std::slice::from_ref(&self.sampler)));
            ctx.PSSetShaderResources(1, Some(std::slice::from_ref(&self.swirl_view)));
            let factor = [0.0f32; 4];
            ctx.OMSetBlendState(
                if !half && show.opacity < 1.0 {
                    self.blend_on.as_ref()
                } else {
                    None
                },
                Some(&factor),
                0xffff_ffff,
            );
            ctx.Draw(3, 0);
        }
        if !half {
            return;
        }
        unsafe {
            ctx.OMSetRenderTargets(Some(std::slice::from_ref(&self.target)), None);
        }
        let gview = self.ground_view.as_ref().unwrap().clone();
        self.draw(&gview, viewport, 1.0, false, show.opacity, None);
    }

    fn draw_card(&mut self, show: &CardShow) {
        let opacity = show.opacity;
        let whole = self.whole();
        let Some(card_view) = self.card_view.clone() else {
            self.draw_ground(whole, PLAIN_CARD, show, None);
            return;
        };
        let card = place(self.card_width, self.card_height, whole, false);
        let mut lifted = card;
        lifted.TopLeftY += show.lift * card.Height / 1080.0;
        match self.card_mode {
            CardMode::Theme => {
                let rgb = if self.has_backdrop {
                    self.backdrop.ground
                } else {
                    PLAIN_CARD
                };
                let moving = if self.has_backdrop {
                    Some(self.backdrop)
                } else {
                    None
                };
                self.draw_ground(card, rgb, show, moving);
                self.draw(&card_view, lifted, 1.0, true, opacity, None);
            }
            CardMode::OverLastFrame => {
                if self.has_frame {
                    let fview = self.frame_view.as_ref().unwrap().clone();
                    let vp = place(self.shared_width, self.shared_height, whole, false);
                    self.draw(&fview, vp, DIMMED_BRIGHTNESS, false, opacity, None);
                } else {
                    self.draw_ground(whole, PLAIN_CARD, show, None);
                }
                self.draw(&card_view, lifted, 1.0, true, opacity, None);
            }
            CardMode::OverVideo => {
                if let Some(vview) = self.video_view.clone() {
                    let area = RECT {
                        left: card.TopLeftX.floor() as i32,
                        top: card.TopLeftY.floor() as i32,
                        right: (card.TopLeftX + card.Width).ceil() as i32,
                        bottom: (card.TopLeftY + card.Height).ceil() as i32,
                    };
                    let vp = place(self.video_width, self.video_height, card, self.video_fill);
                    self.draw(&vview, vp, 1.0, false, opacity, Some(area));
                } else {
                    self.draw_ground(whole, PLAIN_CARD, show, None);
                }
                self.draw(&card_view, lifted, 1.0, true, opacity, None);
            }
            CardMode::Full => {
                self.draw(&card_view, card, 1.0, false, opacity, None);
            }
        }
    }

    fn present(&self) -> HRESULT {
        // one refresh at most per present, so presenting never runs ahead of what the screen and a capture of it take
        unsafe { self.swap_chain.as_ref().unwrap().Present(1, DXGI_PRESENT(0)) }
    }

    pub fn present_frame(&mut self, card: &CardShow) -> HRESULT {
        self.begin_frame();
        if self.has_frame {
            let fview = self.frame_view.as_ref().unwrap().clone();
            let vp = place(self.shared_width, self.shared_height, self.whole(), false);
            self.draw(&fview, vp, 1.0, false, 1.0, None);
        }
        if card.opacity > 0.0 {
            self.draw_card(card);
        }
        self.present()
    }

    pub fn present_card(&mut self, card: &CardShow) -> HRESULT {
        self.begin_frame();
        if card.opacity < 1.0 && self.has_frame {
            let fview = self.frame_view.as_ref().unwrap().clone();
            let vp = place(self.shared_width, self.shared_height, self.whole(), false);
            self.draw(&fview, vp, 1.0, false, 1.0, None);
        }
        self.draw_card(card);
        self.present()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::ShareWindow;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    #[test]
    fn d3d11_pipeline_shaders_swirl_shared_texture_and_present_work() {
        let co = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let mut win = ShareWindow::new();
        assert!(win.create("ReplayKitShareUnitTest"));
        let mut renderer = Renderer::new();
        assert!(renderer.init(win.handle(), 0));
        assert!(renderer.has_swirl(), "swirl mask texture should load into D3D11");
        assert!(renderer.create_shared_texture(320, 180));
        assert_ne!(renderer.shared_handle(), 0);
        assert_eq!(renderer.shared_width(), 320);
        assert_eq!(renderer.shared_height(), 180);

        // render moving theme card with half-res ground shader
        let pixels = vec![0x80u8; 64 * 64 * 4];
        assert!(renderer.set_card(&pixels, 64, 64, CardMode::Theme));
        renderer.set_backdrop(Backdrop {
            ground: [0.07, 0.08, 0.10],
            accent: [0.35, 0.40, 0.95],
        });
        let show = CardShow {
            opacity: 0.75,
            lift: 6.0,
            seconds: 1.5,
            shine_seed: 0.25,
        };
        let hr = renderer.present_card(&show);
        assert!(!Renderer::device_lost(hr), "present_card failed with 0x{:08x}", hr.0 as u32);
        assert!(hr.is_ok(), "present_card returned error 0x{:08x}", hr.0 as u32);

        // acquire keyed mutex (key 0 is initially available) and present live frame
        assert!(renderer.take_frame());
        assert!(renderer.has_frame());
        let hr2 = renderer.present_frame(&CardShow {
            opacity: 0.25,
            ..show
        });
        assert!(hr2.is_ok(), "present_frame returned error 0x{:08x}", hr2.0 as u32);

        renderer.release();
        if co.is_ok() {
            unsafe { CoUninitialize() };
        }
    }
}
