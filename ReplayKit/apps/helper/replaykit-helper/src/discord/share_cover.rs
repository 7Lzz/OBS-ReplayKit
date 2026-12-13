// share window away card rendering, media/video/sound import and sync
use crate::config;
use crate::discord::share_window;
use crate::locales;
use crate::log;
use crate::pipe_client;
use crate::shared::state_layout;
use crate::shared_values::{
    DEFAULT_SHARE_COVER_BACKGROUND, DEFAULT_SHARE_COVER_BOX_COLOR, DEFAULT_SHARE_COVER_FIT,
    DEFAULT_SHARE_COVER_SOUND, DEFAULT_SHARE_COVER_SOUND_VOLUME, DEFAULT_SHARE_COVER_TEXT_COLOR,
    DEFAULT_SHARE_COVER_VIDEO_SOUND, STATE_LAYOUT_SHARE_COVER_CARD_FILE,
    STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE, STATE_LAYOUT_SHARE_COVER_IMAGE_FILE,
    STATE_LAYOUT_SHARE_COVER_SOUND_FILE, STATE_LAYOUT_SHARE_COVER_VIDEO_FILE,
    STATE_LAYOUT_SHARE_COVER_VIDEO_SELECTION_FILE, STATE_LAYOUT_SHARE_COVER_VIDEO_SOUND_FILE,
};
use crate::state::{constants, state};
use crate::win32;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatGif, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::core::PCWSTR;

const MAX_IMAGE_WIDTH: u32 = 3840;
const MAX_IMAGE_HEIGHT: u32 = 2160;
const MAX_SOUND_SECONDS: i32 = 600;
pub const MAX_VIDEO_SECONDS: i32 = 30;
const VIDEO_SECONDS_SLACK: f64 = 0.5;
const MAX_VIDEO_WIDTH: i32 = 1920;
const MAX_VIDEO_HEIGHT: i32 = 1080;
const MAX_VIDEO_FPS: f64 = 30.0;
const NO_VIDEO: &str = "none";

#[derive(Default)]
struct CoverGateState {
    applied_signature: String,
    failed_default_sound: String,
}

fn gate() -> &'static Mutex<CoverGateState> {
    static GATE: OnceLock<Mutex<CoverGateState>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(CoverGateState::default()))
}

pub fn look_json() -> Value {
    json!({
        "logo": 220,
        "text": 120,
        "themeText": 148,
        "textWeight": 700,
        "logoOpacity": 0.85,
        "plateX": 56,
        "plateY": 28,
        "plateRadius": 24,
        "lightText": "#f2f2f2",
    })
}

pub fn default_share_cover_layout() -> Value {
    json!({
        "icon": { "x": 5.5, "y": 92.0, "scale": 40, "rotation": 0 },
        "text": { "x": 50.0, "y": 50.0, "scale": 100, "rotation": 0 },
    })
}

pub fn image_path() -> PathBuf {
    state_layout::path_for(&config::get_replaykit_root(), STATE_LAYOUT_SHARE_COVER_IMAGE_FILE)
}

fn video_path() -> PathBuf {
    state_layout::path_for(&config::get_replaykit_root(), STATE_LAYOUT_SHARE_COVER_VIDEO_FILE)
}

fn video_sound_path() -> PathBuf {
    state_layout::path_for(
        &config::get_replaykit_root(),
        STATE_LAYOUT_SHARE_COVER_VIDEO_SOUND_FILE,
    )
}

fn video_selection_path() -> PathBuf {
    state_layout::path_for(
        &config::get_replaykit_root(),
        STATE_LAYOUT_SHARE_COVER_VIDEO_SELECTION_FILE,
    )
}

pub fn sound_path() -> PathBuf {
    state_layout::path_for(&config::get_replaykit_root(), STATE_LAYOUT_SHARE_COVER_SOUND_FILE)
}

pub fn card_path() -> PathBuf {
    state_layout::path_for(&config::get_replaykit_root(), STATE_LAYOUT_SHARE_COVER_CARD_FILE)
}

fn default_sound_source() -> PathBuf {
    config::get_replaykit_root()
        .join("sounds")
        .join("share-card-default.opus")
}

fn default_sound_path() -> PathBuf {
    state_layout::path_for(
        &config::get_replaykit_root(),
        STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE,
    )
}

fn version_path(path: &Path, revision: &str) -> PathBuf {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if ext.is_empty() {
        dir.join(format!("{stem}.{revision}"))
    } else {
        dir.join(format!("{stem}.{revision}.{ext}"))
    }
}

fn selected_video() -> Result<(Option<PathBuf>, Option<PathBuf>), String> {
    let sel = video_selection_path();
    let Ok(meta) = fs::metadata(&sel) else {
        return Ok((Some(video_path()), Some(video_sound_path())));
    };
    if meta.len() > 32 {
        return Err(locales::message("screenshare.theCardVideoChoiceIsDamaged", &[]));
    }
    let value = fs::read_to_string(&sel).map_err(|e| e.to_string())?;
    let trimmed = value.trim();
    if trimmed == NO_VIDEO {
        return Ok((None, None));
    }
    let Ok(rev) = uuid::Uuid::parse_str(trimmed) else {
        return Err(locales::message("screenshare.theCardVideoChoiceIsDamaged", &[]));
    };
    let token = rev.simple().to_string();
    Ok((
        Some(version_path(&video_path(), &token)),
        Some(version_path(&video_sound_path(), &token)),
    ))
}

fn select_video(revision: &str) -> Result<(), String> {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let previous = selected_video()?;
    let sel_path = video_selection_path();
    if let Some(parent) = sel_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    config::write_utf8(&sel_path, revision).map_err(|e| e.to_string())?;
    if let Some(p) = previous.0 {
        remove(&p);
    }
    if let Some(p) = previous.1 {
        remove(&p);
    }
    Ok(())
}

pub fn current_video_path() -> Option<PathBuf> {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let (vid, _) = selected_video().ok()?;
    vid.filter(|p| p.is_file())
}

pub fn remove_video() -> Result<(), String> {
    let sel = video_selection_path();
    if let Some(parent) = sel.parent() {
        let _ = fs::create_dir_all(parent);
    }
    select_video(NO_VIDEO)
}

pub fn status() -> Value {
    let st = if share_window::known_window_alive() {
        Some(share_window::send("STATE", 500))
    } else {
        None
    };
    let (has_video, video_has_sound) = {
        let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
        match selected_video() {
            Ok((vid, snd)) => {
                let hv = vid.as_ref().is_some_and(|p| p.is_file());
                let hs = hv && snd.as_ref().is_some_and(|p| p.is_file());
                (hv, hs)
            }
            Err(_) => (false, false),
        }
    };
    let tex = st.as_ref().and_then(|s| s.get("texture")).and_then(Value::as_array);
    let width = tex.and_then(|a| a.first()).and_then(Value::as_i64).unwrap_or(0);
    let height = tex.and_then(|a| a.get(1)).and_then(Value::as_i64).unwrap_or(0);
    json!({
        "ok": true,
        "hasImage": image_path().is_file(),
        "hasVideo": has_video,
        "videoHasSound": video_has_sound,
        "maxVideoSeconds": MAX_VIDEO_SECONDS,
        "hasSound": sound_path().is_file(),
        "hasDefaultSound": default_sound_source().is_file(),
        "hasCard": card_path().is_file(),
        "width": width,
        "height": height,
        "look": look_json(),
    })
}

// splits #rrggbb or #rrggbbaa into (#rrggbb, opacity 0..1)
pub fn split_opacity(value: &str) -> (String, f64) {
    if value.len() == 9
        && let Ok(alpha) = u8::from_str_radix(&value[7..9], 16)
    {
        return (value[0..7].to_string(), alpha as f64 / 255.0);
    }
    (value.to_string(), 1.0)
}

fn stamp(path: Option<&Path>) -> String {
    let Some(p) = path else {
        return String::new();
    };
    let Ok(meta) = fs::metadata(p) else {
        return String::new();
    };
    let nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}:{nanos}", meta.len())
}

fn active_menu_colors_for(settings: &Value, win_colors: Option<(i32, i32, i32, bool)>) -> (String, String, String) {
    // returns (bg, text, accent) hex colors matching active theme
    let accent = crate::settings::themes::resolve(settings).accent;
    if let Some((caption, _border, text_cr, _dark)) = win_colors {
        let to_hex = |cr: i32| {
            format!(
                "#{:02x}{:02x}{:02x}",
                cr & 0xFF,
                (cr >> 8) & 0xFF,
                (cr >> 16) & 0xFF
            )
        };
        return (to_hex(caption), to_hex(text_cr), accent);
    }
    ("#1d1f26".to_string(), "#ffffff".to_string(), accent)
}

fn active_menu_colors() -> (String, String, String) {
    let settings = crate::settings::schema::read_settings();
    active_menu_colors_for(&settings, crate::hooks::window_theme_colors())
}

// builds the SHARECARD json payload sent to the native plugin
#[allow(clippy::too_many_arguments)]
pub fn build_render_request(
    settings: &Value,
    width: i32,
    height: i32,
    background: &str,
    bg_color: &str,
    text_ink: &str,
    out_path: &str,
    img_path: &str,
) -> Value {
    let text = match settings.get("share_cover_text") {
        None | Some(Value::Null) => locales::message("screenshare.coverDefaultText", &[]),
        Some(v) => v.as_str().unwrap_or("").trim().to_string(),
    };
    let tc_raw = settings
        .get("share_cover_text_color")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_COVER_TEXT_COLOR);
    let bc_raw = settings
        .get("share_cover_box_color")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_COVER_BOX_COLOR);
    let (tc_hex, tc_op) = split_opacity(tc_raw);
    let (bc_hex, bc_op) = split_opacity(bc_raw);
    let fit = settings
        .get("share_cover_fit")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_COVER_FIT);
    let layout = settings
        .get("share_cover_layout")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(default_share_cover_layout);

    json!({
        "out": out_path,
        "width": width,
        "height": height,
        "background": background,
        "ground": bg_color,
        "ink": text_ink,
        "image": if background == "image" { img_path } else { "" },
        "fit": fit,
        "text": text,
        "textColor": tc_hex,
        "textOpacity": tc_op,
        "boxColor": bc_hex,
        "boxOpacity": bc_op,
        "icon": background == "theme" || background == "lastframe",
        "layout": layout,
        "look": look_json(),
    })
}

fn find_video_tool(exe_name: &str) -> Option<PathBuf> {
    if exe_name.eq_ignore_ascii_case("ffmpeg.exe") {
        let hooked = crate::hooks::ffmpeg_path();
        if !hooked.is_empty() && Path::new(&hooked).is_file() {
            return Some(PathBuf::from(hooked));
        }
    }
    let candidates = [
        constants::helper_root().join(exe_name),
        config::get_clip_dir().join(exe_name),
        config::get_default_clip_dir().join(exe_name),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in path_env.split(';') {
            let trimmed = dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cand = Path::new(trimmed).join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn run_tool_capture(exe: &Path, args: &[&str], timeout_ms: u64) -> (i32, Vec<String>) {
    match crate::clips::util::run_native_capture(exe, args, timeout_ms, false, None) {
        Ok(res) if res.timed_out => (-1, vec!["process timed out".into()]),
        Ok(res) => (res.exit_code, res.output),
        Err(e) => (-1, vec![e.to_string()]),
    }
}

fn default_sound_wav(st: &mut CoverGateState) -> Option<PathBuf> {
    let source = default_sound_source();
    let wav = default_sound_path();
    if !source.is_file() {
        return None;
    }
    if let (Ok(wm), Ok(sm)) = (fs::metadata(&wav), fs::metadata(&source))
        && let (Ok(wt), Ok(st_time)) = (wm.modified(), sm.modified())
        && wt >= st_time
    {
        return Some(wav);
    }
    let src_stamp = stamp(Some(&source));
    if src_stamp == st.failed_default_sound {
        return None;
    }
    let _ffmpeg = find_video_tool("ffmpeg.exe")?;
    let conv = convert_sound(&source, &wav);
    if conv.get("ok").and_then(Value::as_bool) == Some(true) {
        return Some(wav);
    }
    st.failed_default_sound = src_stamp;
    None
}

fn sound_for(settings: &Value, video_sound: Option<&Path>, st: &mut CoverGateState) -> Option<PathBuf> {
    let play_vid_sound = settings
        .get("share_cover_video_sound")
        .and_then(Value::as_bool)
        .unwrap_or(DEFAULT_SHARE_COVER_VIDEO_SOUND);
    if play_vid_sound
        && let Some(vs) = video_sound
        && vs.is_file()
    {
        return Some(vs.to_path_buf());
    }
    match settings
        .get("share_cover_sound")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_COVER_SOUND)
    {
        "custom" => {
            let sp = sound_path();
            if sp.is_file() { Some(sp) } else { None }
        }
        "default" => default_sound_wav(st),
        _ => None,
    }
}

fn format_number(val: f64, decimals: usize) -> String {
    if !val.is_finite() {
        return "0".into();
    }
    let s = format!("{val:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

pub fn apply(settings: &Value, force: bool) {
    let mut g = gate().lock().unwrap_or_else(|e| e.into_inner());
    if !share_window::known_window_alive() {
        return;
    }
    let mut sw_state = share_window::send("STATE", 500);
    let mut width = sw_state
        .get("texture")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let mut height = sw_state
        .get("texture")
        .and_then(Value::as_array)
        .and_then(|a| a.get(1))
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;

    if force {
        for _ in 0..12 {
            if width >= 16 {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            sw_state = share_window::send("STATE", 500);
            width = sw_state
                .get("texture")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            height = sw_state
                .get("texture")
                .and_then(Value::as_array)
                .and_then(|a| a.get(1))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
        }
    }
    if sw_state.get("ok").and_then(Value::as_bool) != Some(true) || width < 16 || height < 16 {
        return;
    }

    let mut background = settings
        .get("share_cover_background")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_SHARE_COVER_BACKGROUND)
        .to_string();
    let (sel_video, sel_sound) = if background == "video" {
        selected_video().unwrap_or((None, None))
    } else {
        (None, None)
    };
    let img_p = image_path();
    if background == "image" && !img_p.is_file() {
        background = "theme".into();
    }
    if background == "video" && !sel_video.as_ref().is_some_and(|p| p.is_file()) {
        background = "theme".into();
    }

    let (bg_color, text_ink, accent_color) = active_menu_colors();
    let card_p = card_path();
    let request = build_render_request(
        settings,
        width,
        height,
        &background,
        &bg_color,
        &text_ink,
        &card_p.to_string_lossy(),
        &img_p.to_string_lossy(),
    );
    let sound = sound_for(
        settings,
        if background == "video" { sel_sound.as_deref() } else { None },
        &mut g,
    );
    let video = if background == "video" { sel_video } else { None };
    let backdrop = if background == "theme" {
        format!("BACKDROP {bg_color} {accent_color}")
    } else {
        "BACKDROP none".into()
    };
    let fps_num = settings.get("fpsNumerator").and_then(Value::as_f64).unwrap_or(0.0);
    let fps_den = settings.get("fpsDenominator").and_then(Value::as_f64).unwrap_or(0.0);
    let fps = if fps_den > 0.0 { fps_num / fps_den } else { 0.0 };
    let rate = format!("FPS {}", format_number(fps, 3));
    let volume = settings
        .get("share_cover_sound_volume")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SHARE_COVER_SOUND_VOLUME as i64) as i32;
    let obs_window = state().obs_main_window_hwnd.load(Ordering::Relaxed);
    let req_json = request.to_string();
    let img_field = request.get("image").and_then(Value::as_str).unwrap_or("");
    let sw_pid = sw_state.get("pid").and_then(Value::as_i64).unwrap_or(0);
    let sound_str = sound
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let signature = format!(
        "{req_json}|{backdrop}|{rate}|{}|{}|{sound_str}|{}|{volume}|{sw_pid}|{obs_window}",
        stamp(if img_field.is_empty() { None } else { Some(Path::new(img_field)) }),
        stamp(video.as_deref()),
        stamp(sound.as_deref())
    );
    if !force && signature == g.applied_signature {
        return;
    }

    if !pipe_client::render_share_card_and_wait(&req_json, 8000) {
        log::write("warn: the share card could not be drawn; the share window keeps the card it had");
        return;
    }

    let fit = request.get("fit").and_then(Value::as_str).unwrap_or(DEFAULT_SHARE_COVER_FIT);
    let video_cmd = match video {
        Some(ref v) => format!("VIDEO {fit} {}", v.to_string_lossy()),
        None => "VIDEO none".into(),
    };
    let video_reply = share_window::send(&video_cmd, 500);
    let backdrop_reply = share_window::send(&backdrop, 500);
    let rate_reply = share_window::send(&rate, 500);
    let card_mode = match background.as_str() {
        "theme" => "theme ",
        "lastframe" => "over ",
        "video" => "video ",
        _ => "full ",
    };
    let card_reply = share_window::send(&format!("CARD {card_mode}{}", card_p.to_string_lossy()), 500);
    let sound_cmd = match sound {
        Some(ref s) => format!("SOUND {volume} {}", s.to_string_lossy()),
        None => "SOUND none".into(),
    };
    let sound_reply = share_window::send(&sound_cmd, 500);

    let ok = [
        &video_reply,
        &backdrop_reply,
        &rate_reply,
        &card_reply,
        &sound_reply,
    ]
    .iter()
    .all(|r| r.get("ok").and_then(Value::as_bool) == Some(true));
    let err_msg = [
        &video_reply,
        &backdrop_reply,
        &rate_reply,
        &card_reply,
        &sound_reply,
    ]
    .iter()
    .find_map(|r| r.get("message").and_then(Value::as_str))
    .unwrap_or("");
    let sound_desc = match sound {
        Some(ref s) => format!(
            " with {}",
            s.file_name().and_then(|n| n.to_str()).unwrap_or("")
        ),
        None => " without sound".into(),
    };
    let suffix = if ok { String::new() } else { format!(": {err_msg}") };
    log::write(&format!(
        "Share card {width}x{height} {background} at {} fps{sound_desc}{suffix}",
        &rate[4..]
    ));
    if ok {
        g.applied_signature = signature;
    }
}

pub fn import_media(source: &Path) -> Value {
    let still = is_still_image(source);
    let mut result = if still {
        import_image(source)
    } else {
        import_video(source)
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return result;
    }
    if still {
        let _ = remove_video();
    } else {
        remove(&image_path());
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "background".into(),
            Value::String(if still { "image" } else { "video" }.into()),
        );
    }
    result
}

fn is_still_image(source: &Path) -> bool {
    let wide = win32::to_wide(&source.to_string_lossy());
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Option<bool> {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let decoder = wic
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .ok()?;
            let fmt = decoder.GetContainerFormat().ok()?;
            if fmt == GUID_ContainerFormatGif {
                let count = decoder.GetFrameCount().ok()?;
                return Some(count <= 1);
            }
            Some(true)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        res.unwrap_or(false)
    }
}

fn import_image(source: &Path) -> Value {
    let wide = win32::to_wide(&source.to_string_lossy());
    let dest = image_path();
    let tmp = PathBuf::from(format!("{}.tmp", dest.to_string_lossy()));
    let res = unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let inner = (|| -> Result<(), String> {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| e.to_string())?;
            let decoder = wic
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .map_err(|e| e.to_string())?;
            let frame0 = decoder.GetFrame(0).map_err(|e| e.to_string())?;
            let mut sw = 0u32;
            let mut sh = 0u32;
            frame0.GetSize(&mut sw, &mut sh).map_err(|e| e.to_string())?;
            if sw == 0 || sh == 0 {
                return Err("empty image".into());
            }
            let scale = (MAX_IMAGE_WIDTH as f64 / sw as f64)
                .min(MAX_IMAGE_HEIGHT as f64 / sh as f64)
                .min(1.0);
            let dw = ((sw as f64 * scale).round() as u32).max(1);
            let dh = ((sh as f64 * scale).round() as u32).max(1);

            let scaler = wic.CreateBitmapScaler().map_err(|e| e.to_string())?;
            scaler
                .Initialize(&frame0, dw, dh, WICBitmapInterpolationModeFant)
                .map_err(|e| e.to_string())?;
            let conv = wic.CreateFormatConverter().map_err(|e| e.to_string())?;
            conv.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| e.to_string())?;

            let stride = dw * 4;
            let mut pixels = vec![0u8; (stride * dh) as usize];
            conv.CopyPixels(std::ptr::null(), stride, &mut pixels)
                .map_err(|e| e.to_string())?;
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            win32::encode_bgra_wic(&pixels, dw, dh, &tmp, false).map_err(|e| e.to_string())?;
            win32::move_file_replace(&tmp, &dest).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        inner
    };
    let _ = fs::remove_file(&tmp);
    match res {
        Ok(()) => json!({ "ok": true }),
        Err(_) => json!({ "ok": false, "message": locales::message("screenshare.theImageCouldNotBeUsed", &[]) }),
    }
}

pub fn import_sound(source: &Path) -> Value {
    convert_sound(source, &sound_path())
}

fn convert_sound(source: &Path, target: &Path) -> Value {
    let Some(ffmpeg) = find_video_tool("ffmpeg.exe") else {
        return json!({ "ok": false, "message": locales::message("screenshare.theSoundNeedsFfmpeg", &[]) });
    };
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = PathBuf::from(format!("{}.tmp.wav", target.to_string_lossy()));
    let src_s = source.to_string_lossy().into_owned();
    let tmp_s = tmp.to_string_lossy().into_owned();
    let max_s = MAX_SOUND_SECONDS.to_string();
    let (code, output) = run_tool_capture(
        &ffmpeg,
        &[
            "-hide_banner", "-loglevel", "error", "-y", "-i", &src_s, "-vn", "-t", &max_s,
            "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le", &tmp_s,
        ],
        120_000,
    );
    let size = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if code != 0 || size < 1024 {
        log::write(&format!("Share card sound conversion failed: {}", output.join(" ")));
        let _ = fs::remove_file(&tmp);
        return json!({ "ok": false, "message": locales::message("screenshare.theSoundCouldNotBeUsed", &[]) });
    }
    let res = win32::move_file_replace(&tmp, target);
    let _ = fs::remove_file(&tmp);
    match res {
        Ok(()) => json!({ "ok": true }),
        Err(_) => json!({ "ok": false, "message": locales::message("screenshare.theSoundCouldNotBeUsed", &[]) }),
    }
}

fn probe(ffprobe: &Path, path: &Path) -> Option<Value> {
    let p_s = path.to_string_lossy().into_owned();
    let (code, output) = run_tool_capture(
        ffprobe,
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,r_frame_rate,duration:stream_disposition=attached_pic:format=duration",
            "-of",
            "json",
            &p_s,
        ],
        30_000,
    );
    if code != 0 {
        return None;
    }
    serde_json::from_str::<Value>(&output.join("\n")).ok()
}

pub fn parse_seconds(val: Option<&Value>) -> f64 {
    let Some(s) = val.and_then(|v| v.as_str()) else {
        return 0.0;
    };
    match s.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => n,
        _ => 0.0,
    }
}

pub fn parse_frame_rate(rate: Option<&str>) -> f64 {
    let Some(r) = rate else {
        return 0.0;
    };
    let mut parts = r.split('/');
    let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
        return 0.0;
    };
    let (Ok(top), Ok(bot)) = (a.parse::<f64>(), b.parse::<f64>()) else {
        return 0.0;
    };
    if bot <= 0.0 || !top.is_finite() || !bot.is_finite() {
        0.0
    } else {
        top / bot
    }
}

fn import_video(source: &Path) -> Value {
    let (Some(ffmpeg), Some(ffprobe)) = (find_video_tool("ffmpeg.exe"), find_video_tool("ffprobe.exe")) else {
        return json!({ "ok": false, "message": locales::message("screenshare.theVideoNeedsFfmpeg", &[]) });
    };
    let unusable = || json!({ "ok": false, "message": locales::message("screenshare.theVideoCouldNotBeUsed", &[]) });
    let max_s_str = MAX_VIDEO_SECONDS.to_string();
    let too_long = || {
        json!({
            "ok": false,
            "message": locales::message("screenshare.theVideoIsTooLong", &[("count", max_s_str.clone())]),
        })
    };
    let limit = MAX_VIDEO_SECONDS as f64 + VIDEO_SECONDS_SLACK;

    let Some(info) = probe(&ffprobe, source) else {
        return unusable();
    };
    let Some(streams) = info.get("streams").and_then(Value::as_array) else {
        return unusable();
    };
    let Some(picture) = streams.iter().find(|s| {
        s.get("codec_type").and_then(Value::as_str) == Some("video")
            && s.get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(Value::as_i64)
                != Some(1)
    }) else {
        return unusable();
    };
    let has_sound = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"));
    let named = parse_seconds(picture.get("duration"));
    if named > limit {
        return too_long();
    }
    let fps = parse_frame_rate(picture.get("r_frame_rate").and_then(Value::as_str));

    let vp = video_path();
    let vsp = video_sound_path();
    if let Some(parent) = vp.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let revision = uuid::Uuid::new_v4().simple().to_string();
    let tmp_video = version_path(&vp, &revision);
    let tmp_sound = version_path(&vsp, &revision);
    let fit_sound = version_path(&vsp, &format!("{revision}.fit"));

    let mut published = false;
    let out = (|| -> Value {
        let fps_part = if fps > MAX_VIDEO_FPS {
            format!(",fps={}", MAX_VIDEO_FPS as i32)
        } else {
            String::new()
        };
        let filter = format!(
            "scale=w='min({MAX_VIDEO_WIDTH},iw)':h='min({MAX_VIDEO_HEIGHT},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2:out_color_matrix=bt709,setsar=1{fps_part},format=yuv420p"
        );
        let src_s = source.to_string_lossy().into_owned();
        let limit_s = format_number(limit, 3);
        let tmp_v_s = tmp_video.to_string_lossy().into_owned();
        let (code, output) = run_tool_capture(
            &ffmpeg,
            &[
                "-hide_banner", "-loglevel", "error", "-y", "-i", &src_s,
                "-map", "0:V:0", "-an", "-sn", "-dn", "-t", &limit_s,
                "-vf", &filter, "-c:v", "libx264", "-preset", "veryfast", "-crf", "20",
                "-maxrate", "12M", "-bufsize", "24M",
                "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
                "-color_range", "tv", "-movflags", "+faststart", &tmp_v_s,
            ],
            300_000,
        );
        let seconds = if tmp_video.is_file() {
            probe(&ffprobe, &tmp_video)
                .as_ref()
                .and_then(|p| p.get("format"))
                .and_then(|f| f.get("duration"))
                .map(|d| parse_seconds(Some(d)))
                .unwrap_or(0.0)
        } else {
            0.0
        };
        if code != 0 || seconds <= 0.0 {
            log::write(&format!("Share card video import failed: {}", output.join(" ")));
            return unusable();
        }
        if seconds >= limit - 0.01 {
            return too_long();
        }

        let mut sound_seconds = 0.0f64;
        if has_sound {
            let max_snd_s = MAX_SOUND_SECONDS.to_string();
            let tmp_s_s = tmp_sound.to_string_lossy().into_owned();
            let (scode, sout) = run_tool_capture(
                &ffmpeg,
                &[
                    "-hide_banner", "-loglevel", "error", "-y", "-i", &src_s,
                    "-map", "0:a:0", "-vn", "-t", &max_snd_s,
                    "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le", &tmp_s_s,
                ],
                120_000,
            );
            sound_seconds = if tmp_sound.is_file() {
                probe(&ffprobe, &tmp_sound)
                    .as_ref()
                    .and_then(|p| p.get("format"))
                    .and_then(|f| f.get("duration"))
                    .map(|d| parse_seconds(Some(d)))
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            if scode != 0 || sound_seconds <= 0.0 {
                log::write(&format!("Share card video sound import failed: {}", sout.join(" ")));
                return unusable();
            }
            if sound_seconds <= seconds + VIDEO_SECONDS_SLACK {
                let len_s = format_number(seconds, 6);
                let apad = format!("apad=whole_dur={len_s}");
                let fit_s = fit_sound.to_string_lossy().into_owned();
                let (fcode, fout) = run_tool_capture(
                    &ffmpeg,
                    &[
                        "-hide_banner", "-loglevel", "error", "-y", "-i", &tmp_s_s,
                        "-af", &apad, "-t", &len_s, "-c:a", "pcm_s16le", &fit_s,
                    ],
                    120_000,
                );
                if fcode != 0 || !fit_sound.is_file() {
                    log::write(&format!("Share card video sound fit failed: {}", fout.join(" ")));
                    return unusable();
                }
                if win32::move_file_replace(&fit_sound, &tmp_sound).is_err() {
                    return unusable();
                }
                sound_seconds = seconds;
            }
        }

        if let Err(e) = select_video(&revision) {
            return json!({ "ok": false, "message": e });
        }
        published = true;
        let snd_note = if has_sound {
            format!(" with {sound_seconds:.2} s of sound")
        } else {
            " without sound".into()
        };
        log::write(&format!("Share card video imported: {seconds:.2} s{snd_note}"));
        json!({ "ok": true, "hasSound": has_sound })
    })();

    remove(&fit_sound);
    if !published {
        remove(&tmp_video);
        remove(&tmp_sound);
    }
    out
}

pub fn remove(path: &Path) {
    if path.exists()
        && let Err(e) = fs::remove_file(path)
    {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        log::write(&format!("warn: could not remove {name}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_opacity_handles_rgb_and_rgba() {
        let (c1, o1) = split_opacity("#ffffff");
        assert_eq!(c1, "#ffffff");
        assert!((o1 - 1.0).abs() < 1e-6);

        let (c2, o2) = split_opacity("#00000096");
        assert_eq!(c2, "#000000");
        assert!((o2 - 0x96 as f64 / 255.0).abs() < 1e-6);

        let (c3, o3) = split_opacity("#11223300");
        assert_eq!(c3, "#112233");
        assert!((o3 - 0.0).abs() < 1e-6);
    }

    #[test]
    fn parse_frame_rate_and_seconds_work() {
        assert!((parse_frame_rate(Some("30000/1001")) - 29.97002997).abs() < 1e-4);
        assert!((parse_frame_rate(Some("60/1")) - 60.0).abs() < 1e-6);
        assert_eq!(parse_frame_rate(Some("0/0")), 0.0);
        assert_eq!(parse_frame_rate(None), 0.0);

        assert!((parse_seconds(Some(&json!("12.5"))) - 12.5).abs() < 1e-6);
        assert_eq!(parse_seconds(Some(&json!("N/A"))), 0.0);
        assert_eq!(parse_seconds(Some(&json!("-5"))), 0.0);
    }

    #[test]
    fn build_render_request_sets_expected_fields_per_background() {
        let settings = json!({
            "share_cover_fit": "fill",
            "share_cover_text": "  BRB soon  ",
            "share_cover_text_color": "#aabbcc80",
            "share_cover_box_color": "#00000096",
        });
        let req_theme = build_render_request(
            &settings,
            1920,
            1080,
            "theme",
            "#1d1f26",
            "#ffffff",
            "card.png",
            "img.png",
        );
        assert_eq!(req_theme["width"], 1920);
        assert_eq!(req_theme["height"], 1080);
        assert_eq!(req_theme["background"], "theme");
        assert_eq!(req_theme["image"], "");
        assert_eq!(req_theme["icon"], true);
        assert_eq!(req_theme["text"], "BRB soon");
        assert_eq!(req_theme["textColor"], "#aabbcc");
        assert!((req_theme["textOpacity"].as_f64().unwrap() - 0x80 as f64 / 255.0).abs() < 1e-6);
        assert_eq!(req_theme["fit"], "fill");
        assert_eq!(req_theme["look"]["logo"], 220);

        let req_img = build_render_request(
            &settings,
            1280,
            720,
            "image",
            "#1d1f26",
            "#ffffff",
            "card.png",
            "img.png",
        );
        assert_eq!(req_img["image"], "img.png");
        assert_eq!(req_img["icon"], false);
    }

    #[test]
    fn active_menu_colors_reflects_theme_accent() {
        let custom = json!({
            "theme": "custom",
            "themeCustom": {
                "bg": "#111111",
                "panel": "#1a1b20",
                "field": "#22242c",
                "text": "#f0f0f0",
                "accent": "#ff5500",
                "border": "#333333",
                "danger": "#e33b57",
                "dark": true
            }
        });
        let (bg, text, accent) = active_menu_colors_for(&custom, Some((0x201b1a, 0, 0xf0f0f0, true)));
        assert_eq!(bg, "#1a1b20");
        assert_eq!(text, "#f0f0f0");
        assert_eq!(accent, "#FF5500");
    }

    #[test]
    fn run_tool_capture_handles_large_stdout_and_stderr_without_deadlock() {
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let script = "for /L %i in (1,1,2600) do @(echo O_012345678901234567890123456789012345678901234567890123456789 & echo E_012345678901234567890123456789012345678901234567890123456789>&2)";
        let (code, lines) = run_tool_capture(cmd, &["/C", script], 15_000);
        assert_eq!(code, 0, "cmd exited {code}: {:?}", lines.first());
        let total_bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
        assert!(total_bytes > 256 * 1024, "expected >256 KB output, got {total_bytes}");
    }
}
