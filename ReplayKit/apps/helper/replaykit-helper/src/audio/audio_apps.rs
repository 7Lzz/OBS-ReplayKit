// audio session discovery, recording audio app list and exe icon png extraction
use crate::config;
use crate::log;
use crate::obs_request;
use crate::shared_values::{
    DESKTOP_EXCLUSIONS_PROGRAMS, OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, REPLAYKIT_FOLDER_NAME,
};
use crate::state::constants;
use crate::win32;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
use windows::core::{Interface, PCWSTR};

const ACTIVE_SESSION_PROPERTY: &str = "active_session_list";
pub const NO_APP_EXE: &str = "replaykit-no-app.exe";
const MAX_APPS: usize = 200;
const MAX_SEEN: usize = 120;
const FORGET_AFTER_DAYS: i64 = 120;

pub fn desktop_audio_exclude_list() -> Vec<&'static str> {
    DESKTOP_EXCLUSIONS_PROGRAMS.to_vec()
}

#[derive(Clone, Debug)]
struct SeenApp {
    exe: String,
    path: String,
    last_seen_utc: DateTime<Utc>,
}

fn seen_gate() -> &'static Mutex<Option<HashMap<String, SeenApp>>> {
    static GATE: OnceLock<Mutex<Option<HashMap<String, SeenApp>>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}

// strips optional "[pid] " prefix and validates bare printable .exe filename
pub fn clean_exe(raw: Option<&str>) -> Option<String> {
    let mut name = raw?.trim();
    if name.is_empty() {
        return None;
    }
    if name.starts_with('[')
        && let Some(close) = name.find(']')
        && close > 0
    {
        name = name[close + 1..].trim();
    }
    if name.len() < 5 || name.len() > 64 {
        return None;
    }
    if !name.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }
    for ch in name.chars() {
        if (ch as u32) < 32
            || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            return None;
        }
    }
    Some(name.to_string())
}

pub fn is_builtin_excluded(exe: &str) -> bool {
    DESKTOP_EXCLUSIONS_PROGRAMS
        .iter()
        .any(|e| e.eq_ignore_ascii_case(exe))
}

pub fn normalize_choices(raw: Option<&Value>) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(source) = raw.and_then(Value::as_object) else {
        return result;
    };
    for (k, v) in source {
        if result.len() >= MAX_APPS {
            break;
        }
        let Some(exe) = clean_exe(Some(k)) else {
            continue;
        };
        let Some(b) = v.as_bool() else {
            continue;
        };
        if result.keys().any(|ek| ek.eq_ignore_ascii_case(&exe)) {
            continue;
        }
        result.insert(exe, Value::Bool(b));
    }
    result
}

pub fn is_enabled(mode: &str, choices: Option<&Map<String, Value>>, exe: &str) -> bool {
    if mode != "specific" {
        return true;
    }
    let Some(map) = choices else {
        return false;
    };
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(exe))
        .and_then(|(_, v)| v.as_bool())
        .unwrap_or(false)
}

pub fn build_capture_list(mode: &str, choices: Option<&Map<String, Value>>) -> (Vec<Value>, bool) {
    let mut entries = Vec::new();
    if mode == "specific" {
        if let Some(map) = choices {
            for (k, v) in map {
                if v.as_bool() != Some(true) || is_builtin_excluded(k) {
                    continue;
                }
                entries.push(json!({ "value": k }));
            }
        }
        if entries.is_empty() {
            entries.push(json!({ "value": NO_APP_EXE }));
        }
        return (entries, false);
    }
    for name in desktop_audio_exclude_list() {
        entries.push(json!({ "value": name }));
    }
    (entries, true)
}

fn seen_path() -> PathBuf {
    constants::obs_config_dir()
        .join(REPLAYKIT_FOLDER_NAME)
        .join("cache")
        .join("audio_apps_seen.json")
}

// dotnet DateTime.Ticks (100ns intervals since 0001-01-01) <-> chrono DateTime<Utc>
const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

fn ticks_to_utc(ticks: i64) -> DateTime<Utc> {
    if ticks <= DOTNET_UNIX_EPOCH_TICKS {
        return Utc::now();
    }
    let since_unix = ticks - DOTNET_UNIX_EPOCH_TICKS;
    let secs = since_unix / 10_000_000;
    let nanos = ((since_unix % 10_000_000) * 100) as u32;
    DateTime::<Utc>::from_timestamp(secs, nanos).unwrap_or_else(Utc::now)
}

fn utc_to_ticks(dt: DateTime<Utc>) -> i64 {
    DOTNET_UNIX_EPOCH_TICKS
        .saturating_add(dt.timestamp().saturating_mul(10_000_000))
        .saturating_add((dt.timestamp_subsec_nanos() / 100) as i64)
}

fn load_seen_locked(slot: &mut Option<HashMap<String, SeenApp>>) -> &mut HashMap<String, SeenApp> {
    if slot.is_some() {
        return slot.as_mut().unwrap();
    }
    let mut map = HashMap::new();
    let path = seen_path();
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() < 262_144
        && let Ok(text) = fs::read_to_string(&path)
        && let Ok(root) = serde_json::from_str::<Value>(&text)
        && let Some(apps) = root.get("apps").and_then(Value::as_array)
    {
        for item in apps {
            let Some(exe) = clean_exe(item.get("exe").and_then(Value::as_str)) else {
                continue;
            };
            let ticks = item.get("seen").and_then(Value::as_i64).unwrap_or(0);
            let p = item.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let last_seen = if ticks > 0 { ticks_to_utc(ticks) } else { Utc::now() };
            map.insert(
                exe.to_ascii_lowercase(),
                SeenApp {
                    exe,
                    path: p,
                    last_seen_utc: last_seen,
                },
            );
        }
    }
    *slot = Some(map);
    slot.as_mut().unwrap()
}

fn save_seen_locked(seen: &HashMap<String, SeenApp>) {
    let path = seen_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut values: Vec<&SeenApp> = seen.values().collect();
    values.sort_by_key(|a| std::cmp::Reverse(a.last_seen_utc));
    let apps: Vec<Value> = values
        .into_iter()
        .take(MAX_SEEN)
        .map(|a| {
            json!({
                "exe": a.exe,
                "path": a.path,
                "seen": utc_to_ticks(a.last_seen_utc),
            })
        })
        .collect();
    let _ = config::write_utf8(&path, &json!({ "apps": apps }).to_string());
}

// enumerates active render sessions via wasapi IAudioSessionManager2 and QueryFullProcessImageNameW
pub fn enumerate_wasapi_active_sessions() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let res = (|| -> Option<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None).ok()?;
            let sessions = manager.GetSessionEnumerator().ok()?;
            let count = sessions.GetCount().ok()?;
            for i in 0..count {
                let Ok(ctrl) = sessions.GetSession(i) else {
                    continue;
                };
                if ctrl.GetState().ok() != Some(AudioSessionStateActive) {
                    continue;
                }
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = ctrl2.GetProcessId() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                let Some(path) = win32::process_image_path(pid) else {
                    continue;
                };
                let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Some(exe) = clean_exe(Some(fname)) else {
                    continue;
                };
                if !out.iter().any(|(e, _)| e.eq_ignore_ascii_case(&exe)) {
                    out.push((exe, path.to_string_lossy().into_owned()));
                }
            }
            Some(())
        })();
        let _ = res;
        if init.is_ok() {
            CoUninitialize();
        }
    }
    out
}

fn read_active_sessions() -> (Vec<String>, bool, HashMap<String, String>) {
    let mut found: Vec<String> = Vec::new();
    let mut paths: HashMap<String, String> = HashMap::new();
    let reply = obs_request::invoke(
        "GetInputPropertiesListPropertyItems",
        Some(&json!({
            "inputName": OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
            "propertyName": ACTIVE_SESSION_PROPERTY,
        })),
        2500,
    );
    if reply.ok {
        if let Some(items) = reply
            .data
            .as_ref()
            .and_then(|d| d.get("propertyItems"))
            .and_then(Value::as_array)
        {
            for item in items {
                let exe = clean_exe(item.get("itemValue").and_then(Value::as_str))
                    .or_else(|| clean_exe(item.get("itemName").and_then(Value::as_str)));
                if let Some(exe) = exe
                    && !found.iter().any(|f| f.eq_ignore_ascii_case(&exe))
                {
                    found.push(exe);
                }
            }
        }
        return (found, true, paths);
    }

    // supplement with native wasapi session enumeration when obs does not answer
    for (exe, path) in enumerate_wasapi_active_sessions() {
        paths.insert(exe.to_ascii_lowercase(), path);
        if !found.iter().any(|f| f.eq_ignore_ascii_case(&exe)) {
            found.push(exe);
        }
    }
    (found, false, paths)
}

fn snapshot_running_paths_for(wanted_stems: &[String]) -> HashMap<String, String> {
    let mut wanted: std::collections::HashSet<String> =
        wanted_stems.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut out = HashMap::new();
    if wanted.is_empty() {
        return out;
    }
    for proc_entry in win32::list_processes() {
        let p_stem = Path::new(&proc_entry.exe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&proc_entry.exe_name)
            .to_ascii_lowercase();
        if !wanted.contains(&p_stem) {
            continue;
        }
        if let Some(path) = win32::process_image_path(proc_entry.pid) {
            out.insert(p_stem.clone(), path.to_string_lossy().into_owned());
            wanted.remove(&p_stem);
            if wanted.is_empty() {
                break;
            }
        }
    }
    out
}

fn image_path_of_running(exe: &str) -> Option<String> {
    let stem = Path::new(exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(exe)
        .to_string();
    snapshot_running_paths_for(&[stem])
        .into_values()
        .next()
}

pub fn get_apps_payload(mode: &str, choices: Option<&Map<String, Value>>) -> Value {
    let (active, obs_answered, wasapi_paths) = read_active_sessions();
    let missing_stems: Vec<String> = active
        .iter()
        .filter(|exe| !is_builtin_excluded(exe) && !wasapi_paths.contains_key(&exe.to_ascii_lowercase()))
        .map(|exe| {
            Path::new(exe)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(exe)
                .to_string()
        })
        .collect();
    let running_paths = snapshot_running_paths_for(&missing_stems);
    let mut apps: Vec<Value> = Vec::new();
    {
        let mut guard = seen_gate().lock().unwrap_or_else(|e| e.into_inner());
        let seen = load_seen_locked(&mut guard);
        let mut changed = false;
        let now = Utc::now();

        for exe in &active {
            if is_builtin_excluded(exe) {
                continue;
            }
            let key = exe.to_ascii_lowercase();
            let stem_key = Path::new(exe)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(exe)
                .to_ascii_lowercase();
            let path = wasapi_paths
                .get(&key)
                .or_else(|| running_paths.get(&stem_key))
                .cloned()
                .unwrap_or_default();
            let rec = match seen.get_mut(&key) {
                Some(r) => r,
                None => {
                    changed = true;
                    seen.insert(
                        key.clone(),
                        SeenApp {
                            exe: exe.clone(),
                            path: String::new(),
                            last_seen_utc: now,
                        },
                    );
                    seen.get_mut(&key).unwrap()
                }
            };
            if !path.is_empty() && rec.path != path {
                rec.path = path;
                changed = true;
            }
            if now.signed_duration_since(rec.last_seen_utc) > Duration::hours(1) {
                rec.last_seen_utc = now;
                changed = true;
            }
        }

        let cutoff = now - Duration::days(FORGET_AFTER_DAYS);
        let stale_keys: Vec<String> = seen
            .iter()
            .filter(|(_, a)| {
                a.last_seen_utc < cutoff
                    && !choices
                        .map(|m| m.keys().any(|k| k.eq_ignore_ascii_case(&a.exe)))
                        .unwrap_or(false)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale_keys {
            seen.remove(&k);
            changed = true;
        }
        if changed {
            save_seen_locked(seen);
        }

        let mut names: Vec<String> = seen.values().map(|a| a.exe.clone()).collect();
        if let Some(map) = choices {
            for k in map.keys() {
                if !names.iter().any(|n| n.eq_ignore_ascii_case(k)) {
                    names.push(k.clone());
                }
            }
        }
        for exe in names {
            if is_builtin_excluded(&exe) {
                continue;
            }
            let stem = Path::new(&exe)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&exe);
            apps.push(json!({
                "exe": exe,
                "name": stem,
                "active": active.iter().any(|a| a.eq_ignore_ascii_case(&exe)),
                "enabled": is_enabled(mode, choices, &exe),
            }));
        }
    }

    apps.sort_by(|a, b| {
        let a_act = a.get("active").and_then(Value::as_bool).unwrap_or(false);
        let b_act = b.get("active").and_then(Value::as_bool).unwrap_or(false);
        b_act.cmp(&a_act).then_with(|| {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            an.cmp(&bn)
        })
    });

    json!({ "ok": true, "obs": obs_answered, "apps": apps })
}

// extracts associated icon of a previously observed running exe as png bytes using shell + wic
pub fn get_icon_png(raw_exe: &str) -> Option<Vec<u8>> {
    let exe = clean_exe(Some(raw_exe))?;
    let cached_path = {
        let mut guard = seen_gate().lock().unwrap_or_else(|e| e.into_inner());
        let seen = load_seen_locked(&mut guard);
        let key = exe.to_ascii_lowercase();
        seen.get(&key).map(|r| r.path.clone())
    };
    let path = match cached_path {
        Some(p) if !p.is_empty() => p,
        fallback => image_path_of_running(&exe).or(fallback)?,
    };
    if path.is_empty() || !Path::new(&path).is_file() {
        return None;
    }
    extract_exe_icon_png(Path::new(&path))
}

pub fn get_icon_base64(raw_exe: &str) -> Option<String> {
    let bytes = get_icon_png(raw_exe)?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn extract_exe_icon_png(exe_path: &Path) -> Option<Vec<u8>> {
    let wide = win32::to_wide(&exe_path.to_string_lossy());
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> Option<Vec<u8>> {
            let mut sfi = SHFILEINFOW::default();
            let ok = SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(0),
                Some(&mut sfi),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            );
            if ok == 0 || sfi.hIcon.0.is_null() {
                return None;
            }
            let hicon = sfi.hIcon;
            let png = (|| -> Option<Vec<u8>> {
                let wic: IWICImagingFactory =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
                let bmp = wic.CreateBitmapFromHICON(hicon).ok()?;
                let mut w = 0u32;
                let mut h = 0u32;
                bmp.GetSize(&mut w, &mut h).ok()?;
                if w == 0 || h == 0 {
                    return None;
                }
                let conv = wic.CreateFormatConverter().ok()?;
                conv.Initialize(
                    &bmp,
                    &GUID_WICPixelFormat32bppBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .ok()?;
                let stride = w * 4;
                let mut pixels = vec![0u8; (stride * h) as usize];
                conv.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;

                let scratch = constants::scratch_dir();
                let _ = fs::create_dir_all(&scratch);
                let tmp = scratch.join(format!("appicon_{}.png", uuid::Uuid::new_v4().simple()));
                let enc_ok = win32::encode_bgra_wic(&pixels, w, h, &tmp, false).is_ok();
                let bytes = if enc_ok { fs::read(&tmp).ok() } else { None };
                let _ = fs::remove_file(&tmp);
                bytes
            })();
            let _ = DestroyIcon(hicon);
            png
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        result
    }
}

// ensures built-in exclusions (including OBSReplayKit.exe and ReplayKitShare.exe) are set on desktop audio capture
pub fn ensure_desktop_audio_exclusions() {
    let current = obs_request::invoke(
        "GetInputSettings",
        Some(&json!({ "inputName": OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME })),
        3000,
    );
    if !current.ok {
        return;
    }
    let Some(live) = current
        .data
        .as_ref()
        .and_then(|d| d.get("inputSettings"))
        .and_then(Value::as_object)
    else {
        return;
    };
    let raw_settings = config::read_settings_raw();
    if raw_settings.get("recordingAudioMode").and_then(Value::as_str) == Some("output_device")
        || live.get("output_device").and_then(Value::as_bool) == Some(true)
    {
        return;
    }
    if live.get("exclude").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let excluded: Vec<String> = live
        .get("executable_list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("value").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let required = desktop_audio_exclude_list();
    if required
        .iter()
        .all(|name| excluded.iter().any(|e| e.eq_ignore_ascii_case(name)))
    {
        return;
    }
    let (entries, exclude) = build_capture_list("all", None);
    let set = obs_request::invoke(
        "SetInputSettings",
        Some(&json!({
            "inputName": OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME,
            "inputSettings": {
                "mode": "session",
                "executable_list": entries,
                "exclude": exclude,
                "output_device": false,
                "device_id": "",
            },
            "overlay": true,
        })),
        3000,
    );
    if !set.ok {
        log::write(&format!("EnsureDesktopAudioExclusions: {}", set.message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_exe_parses_and_rejects_invalid_names() {
        assert_eq!(clean_exe(Some("[1234] brave.exe")).as_deref(), Some("brave.exe"));
        assert_eq!(clean_exe(Some("  Spotify.EXE  ")).as_deref(), Some("Spotify.EXE"));
        assert_eq!(clean_exe(Some(r"C:\foo\bar.exe")), None);
        assert_eq!(clean_exe(Some(".exe")), None);
        assert_eq!(clean_exe(Some("notexe.dll")), None);
    }

    #[test]
    fn build_capture_list_handles_all_and_specific_modes() {
        let (all_entries, exclude_all) = build_capture_list("all", None);
        assert!(exclude_all);
        assert!(all_entries.iter().any(|v| v["value"] == crate::shared_values::SHARE_WINDOW_EXE_NAME));

        let (empty_spec, exclude_spec) = build_capture_list("specific", None);
        assert!(!exclude_spec);
        assert_eq!(empty_spec.len(), 1);
        assert_eq!(empty_spec[0]["value"], NO_APP_EXE);

        let mut map = Map::new();
        map.insert("spotify.exe".into(), Value::Bool(true));
        map.insert("Discord.exe".into(), Value::Bool(true));
        map.insert("muted.exe".into(), Value::Bool(false));
        let (spec, _) = build_capture_list("specific", Some(&map));
        assert_eq!(spec.len(), 1);
        assert_eq!(spec[0]["value"], "spotify.exe");
    }
}
