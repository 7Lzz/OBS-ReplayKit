// OBS config files touched by settings: close warning, sleep override, Windows startup shortcut,
// basic.ini profile parameters, and hotkey JSON codecs
use crate::config;
use crate::locales;
use crate::obs_request::{self, ObsResult};
use crate::pipe_client;
use crate::settings::{obs_user_ini, schema};
use crate::shared::{obs_ini, windows_env};
use crate::shared_values::{
    HOTKEY_MODIFIERS_ORDER, OBS_LAUNCH_ARGUMENTS, OBS_LAUNCH_LEGACY_RUN_VALUE_NAME,
    OBS_LAUNCH_STARTUP_SHORTCUT_NAME, SLEEP_OVERRIDE_PROCESS, SLEEP_OVERRIDE_REQUESTS,
};
use crate::state::{constants, state};
use crate::win32;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Startup, IShellLinkW, KF_FLAG_DONT_VERIFY, SEE_MASK_NOCLOSEPROCESS,
    SHGetKnownFolderPath, SHELLEXECUTEINFOW, ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{Interface, PCWSTR};

// the start minimized switch of OBS as its user.ini holds it, or None when the file or key is absent
pub fn read_obs_start_minimized() -> Option<bool> {
    let val = obs_user_ini::read("BasicWindow", "SysTrayWhenStarted")?;
    Some(val.trim().eq_ignore_ascii_case("true"))
}

pub fn set_obs_close_warning_config(disabled: bool) -> Value {
    let root = constants::obs_config_dir();
    if let Err(e) = fs::create_dir_all(&root) {
        return json!({ "ok": false, "message": e.to_string() });
    }
    let confirm_on_exit = if disabled { "false" } else { "true" };
    let mut changed = Vec::new();
    for name in ["user.ini", "global.ini"] {
        let path = root.join(name);
        let text = if path.is_file() {
            match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => return json!({ "ok": false, "message": e.to_string() }),
            }
        } else {
            String::new()
        };
        let next = obs_ini::set(&text, "General", "ConfirmOnExit", confirm_on_exit);
        if next != text {
            if let Err(e) = config::write_utf8(&path, &next) {
                return json!({ "ok": false, "message": e.to_string() });
            }
            changed.push(name.to_string());
        }
    }
    json!({ "ok": true, "confirmOnExit": confirm_on_exit, "changed": changed })
}

// requestsoverride only covers obs64.exe and never changes the power plan, just whether that one
// process may hold off sleep and display-off; the override stays until powercfg clears it
pub fn invoke_powercfg(arguments: &[&str]) -> Value {
    let mut allowed: HashSet<&str> = SLEEP_OVERRIDE_REQUESTS.iter().copied().collect();
    allowed.insert("/requestsoverride");
    allowed.insert("PROCESS");
    allowed.insert(SLEEP_OVERRIDE_PROCESS);
    for &arg in arguments {
        if !allowed.contains(arg) {
            return json!({
                "ok": false,
                "message": locales::message("settings.invalidPowerConfigurationRequest", &[]),
            });
        }
    }
    let child = Command::new(windows_env::system_powercfg())
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut proc_handle) = child else {
        return json!({
            "ok": false,
            "message": locales::message("settings.powercfgCouldNotStart", &[]),
        });
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match proc_handle.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = proc_handle.kill();
                    let _ = proc_handle.wait();
                    return json!({
                        "ok": false,
                        "message": locales::message("settings.powercfgTimedOut", &[]),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => return json!({ "ok": false, "message": e.to_string() }),
        }
    }
    match proc_handle.wait_with_output() {
        Ok(out) => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let trimmed = combined.trim();
            let code = out.status.code().unwrap_or(-1);
            if code != 0 {
                let line = trimmed
                    .lines()
                    .map(|l| l.trim_end_matches('\r'))
                    .find(|l| !l.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        locales::message("settings.powercfgExitedCode", &[("code", code.to_string())])
                    });
                return json!({ "ok": false, "message": line, "exitCode": code });
            }
            json!({ "ok": true, "message": trimmed, "exitCode": 0 })
        }
        Err(e) => json!({ "ok": false, "message": e.to_string() }),
    }
}

pub fn set_sleep_override_setting(allow_sleep: bool) -> Value {
    let mut args = vec!["/requestsoverride", "PROCESS", SLEEP_OVERRIDE_PROCESS];
    if allow_sleep {
        args.extend_from_slice(SLEEP_OVERRIDE_REQUESTS);
    }
    let result = invoke_powercfg(&args);
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return json!({ "ok": false, "message": result["message"] });
    }
    let mode = if allow_sleep { "allow_sleep" } else { "obs_default" };
    json!({ "ok": true, "mode": mode })
}

pub fn set_sleep_override_elevated(allow_sleep: bool) -> Value {
    let mut args = vec!["/requestsoverride", "PROCESS", SLEEP_OVERRIDE_PROCESS];
    if allow_sleep {
        args.extend_from_slice(SLEEP_OVERRIDE_REQUESTS);
    }
    let verb = win32::to_wide("runas");
    let file = win32::to_wide(&windows_env::system_powercfg().to_string_lossy());
    let params = win32::to_wide(&args.join(" "));
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let ok = unsafe { ShellExecuteExW(&mut sei).is_ok() };
    if !ok {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return json!({ "ok": false, "message": locales::message("settings.adminPromptDeclined", &[]) });
        }
        return json!({
            "ok": false,
            "message": locales::message("settings.windowsErrorCode", &[("code", err.0.to_string())]),
        });
    }
    if sei.hProcess.is_invalid() {
        return json!({ "ok": false, "message": locales::message("settings.powercfgCouldNotStart", &[]) });
    }
    let wait = unsafe { WaitForSingleObject(sei.hProcess, 120_000) };
    let mut code = 1u32;
    let got_code = wait.0 == 0 && unsafe { GetExitCodeProcess(sei.hProcess, &mut code) }.is_ok();
    unsafe {
        let _ = CloseHandle(sei.hProcess);
    }
    if wait.0 != 0 {
        return json!({ "ok": false, "message": locales::message("settings.powercfgDidNotFinish", &[]) });
    }
    if got_code && code == 0 {
        json!({ "ok": true })
    } else {
        json!({
            "ok": false,
            "message": locales::message("settings.powercfgExitedCode", &[("code", code.to_string())]),
        })
    }
}

// powercfg only takes a request override from an administrator, so when Windows refuses it
// the same command is run again through the UAC prompt, which the user can allow or decline
pub fn apply_sleep_override_setting(allow_sleep: bool) -> Value {
    let mut result = set_sleep_override_setting(allow_sleep);
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        result = set_sleep_override_elevated(allow_sleep);
    }
    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        json!({ "applied": ["Windows sleep"], "warnings": [] })
    } else {
        let msg = result.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        json!({
            "applied": [],
            "warnings": [locales::message("settings.sleepNotAppliedError", &[("error", msg)])],
        })
    }
}

pub fn get_startup_shortcut_path() -> Result<PathBuf, String> {
    if let Ok(pw) = unsafe { SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DONT_VERIFY, None) } {
        let s = unsafe { pw.to_string().unwrap_or_default() };
        unsafe { CoTaskMemFree(Some(pw.0 as _)) };
        if !s.trim().is_empty() {
            return Ok(PathBuf::from(s).join(OBS_LAUNCH_STARTUP_SHORTCUT_NAME));
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.trim().is_empty()
    {
        return Ok(PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join(OBS_LAUNCH_STARTUP_SHORTCUT_NAME));
    }
    Err(locales::message("settings.windowsStartupFolderWasNotFound", &[]))
}

fn get_obs_startup_target() -> Result<PathBuf, String> {
    match constants::resolve_obs_exe() {
        Some(p) if p.is_file() => Ok(p),
        _ => Err(locales::message("settings.obsExecutableWasNotFound", &[])),
    }
}

pub fn remove_legacy_obs_run_value() {
    let subkey = win32::to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let val_name = win32::to_wide(OBS_LAUNCH_LEGACY_RUN_VALUE_NAME);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_ok()
        {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

pub fn new_obs_startup_shortcut() -> Result<(), String> {
    let shortcut_path = get_startup_shortcut_path()?;
    let obs_path = get_obs_startup_target()?;
    if let Some(parent) = shortcut_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let desc = locales::message("settings.startObsReplaykitWhenWindowsSigns", &[]);
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let w_obs = win32::to_wide(&obs_path.to_string_lossy());
            link.SetPath(PCWSTR(w_obs.as_ptr())).map_err(|e| e.to_string())?;
            let w_args = win32::to_wide(OBS_LAUNCH_ARGUMENTS);
            link.SetArguments(PCWSTR(w_args.as_ptr())).map_err(|e| e.to_string())?;
            if let Some(dir) = obs_path.parent() {
                let w_dir = win32::to_wide(&dir.to_string_lossy());
                link.SetWorkingDirectory(PCWSTR(w_dir.as_ptr())).map_err(|e| e.to_string())?;
            }
            link.SetIconLocation(PCWSTR(w_obs.as_ptr()), 0).map_err(|e| e.to_string())?;
            let w_desc = win32::to_wide(&desc);
            link.SetDescription(PCWSTR(w_desc.as_ptr())).map_err(|e| e.to_string())?;
            let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let w_lnk = win32::to_wide(&shortcut_path.to_string_lossy());
            pf.Save(PCWSTR(w_lnk.as_ptr()), true).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

pub fn remove_obs_startup_shortcut() -> Result<(), String> {
    let shortcut_path = get_startup_shortcut_path()?;
    if shortcut_path.is_file() {
        fs::remove_file(&shortcut_path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn set_obs_startup_setting(enabled: bool) -> Value {
    remove_legacy_obs_run_value();
    let res = if enabled {
        new_obs_startup_shortcut()
    } else {
        remove_obs_startup_shortcut()
    };
    remove_legacy_obs_run_value();
    match res {
        Ok(()) => json!({ "ok": true }),
        Err(msg) => json!({ "ok": false, "message": msg }),
    }
}

// writes the clip folder picked in settings into helper_config.json
pub fn update_helper_config_clip_dir(clip_dir: &str) -> Result<(), String> {
    config::load_config();
    let cfg_path = {
        let mut g = state().config.lock().unwrap_or_else(|e| e.into_inner());
        g.config.insert("clipDir".into(), Value::String(clip_dir.to_string()));
        g.config_path.clone()
    };
    if cfg_path.as_os_str().is_empty() {
        return Ok(());
    }
    let script_dir = config::get_script_dir().unwrap_or_default();
    let obj = json!({
        "scriptDir": script_dir,
        "clipDir": clip_dir,
        "loggingEnabled": state().log_enabled.load(Ordering::Relaxed),
    });
    let text = serde_json::to_string_pretty(&obj).map_err(|e| e.to_string())?;
    config::write_utf8(&cfg_path, &text).map_err(|e| e.to_string())?;
    state().config.lock().unwrap_or_else(|e| e.into_inner()).config_mtime = None;
    config::load_config();
    Ok(())
}

// OBS profile parameters and monitoring device
pub fn set_obs_profile_parameter_safe(category: &str, name: &str, value: &str) -> ObsResult {
    obs_request::invoke(
        "SetProfileParameter",
        Some(&json!({
            "parameterCategory": category,
            "parameterName": name,
            "parameterValue": value,
        })),
        3000,
    )
}

pub fn get_obs_profile_parameter_safe(category: &str, name: &str) -> ObsResult {
    obs_request::invoke(
        "GetProfileParameter",
        Some(&json!({
            "parameterCategory": category,
            "parameterName": name,
        })),
        3000,
    )
}

pub fn get_obs_profile_parameter_value(category: &str, name: &str) -> Value {
    let result = get_obs_profile_parameter_safe(category, name);
    if !result.ok {
        return json!({ "ok": false, "value": "", "message": result.message });
    }
    let Some(val) = result
        .data
        .as_ref()
        .and_then(|d| d.get("parameterValue"))
        .and_then(Value::as_str)
    else {
        return json!({
            "ok": false,
            "value": "",
            "message": locales::message(
                "settings.obsDidNotReturnCategoryName",
                &[("category", category.to_string()), ("name", name.to_string())],
            ),
        });
    };
    json!({ "ok": true, "value": val, "message": "" })
}

pub fn set_obs_monitoring_device(device_id: &str, device_name: &str) -> Value {
    let id = device_id.trim();
    let name = device_name.trim();
    if id.is_empty() || name.is_empty() {
        return json!({
            "ok": false,
            "applied": [],
            "message": locales::message("settings.obsMonitoringDeviceIdNameIs", &[]),
        });
    }
    if id.len() > 512
        || name.len() > 256
        || id.bytes().any(|b| b < 0x20)
        || name.bytes().any(|b| b < 0x20)
    {
        return json!({
            "ok": false,
            "applied": [],
            "message": locales::message("settings.obsMonitoringDeviceIdNameIs2", &[]),
        });
    }
    let req = json!({ "id": id, "name": name }).to_string();
    if !pipe_client::apply_obs_config("MONITORDEVICE", &req, 3000) {
        return json!({
            "ok": false,
            "applied": [],
            "message": locales::message("settings.monitoringDeviceNotConfirmed", &[("device", name.to_string())]),
        });
    }
    json!({ "ok": true, "applied": ["OBS monitoring device verified"], "message": "" })
}

// hotkey codecs between ReplayKit settings and OBS basic.ini JSON
pub fn convert_keybind_to_obs_binding(combo: Option<&Value>) -> Option<Value> {
    let obj = combo?.as_object()?;
    let key = obj.get("key").and_then(Value::as_str)?.trim();
    if key.is_empty() {
        return None;
    }
    let mut bind = Map::new();
    for &modifier in HOTKEY_MODIFIERS_ORDER {
        if obj.get(modifier).and_then(Value::as_bool) == Some(true) {
            bind.insert(modifier.to_string(), Value::Bool(true));
        }
    }
    bind.insert("key".into(), Value::String(key.to_string()));
    Some(Value::Object(bind))
}

pub fn convert_keybinds_to_obs_bindings(combo: Option<&Value>, extra: Option<&Value>) -> Value {
    let mut list = Vec::new();
    let bind = convert_keybind_to_obs_binding(combo);
    let extra_bind = convert_keybind_to_obs_binding(extra);
    if let Some(ref b) = bind {
        list.push(b.clone());
    }
    if let Some(eb) = extra_bind
        && bind.as_ref().is_none_or(|b| b != &eb)
    {
        list.push(eb);
    }
    Value::Array(list)
}

pub fn convert_clip_keybind_to_basic_ini(combo: Option<&Value>, extra: Option<&Value>) -> String {
    json!({ "ReplayBuffer.Save": convert_keybinds_to_obs_bindings(combo, extra) }).to_string()
}

pub fn convert_recording_keybind_to_basic_ini(combo: Option<&Value>, extra: Option<&Value>) -> String {
    json!({ "bindings": convert_keybinds_to_obs_bindings(combo, extra) }).to_string()
}

pub fn convert_recording_basic_ini_to_keybind(raw: &str, index: usize) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return json!({});
    };
    let Some(bindings) = data.get("bindings").and_then(Value::as_array) else {
        return json!({});
    };
    let Some(entry) = bindings.get(index).filter(|v| !v.is_null()) else {
        return json!({});
    };
    if index == 0 {
        schema::normalize_recording_keybind(Some(entry)).unwrap_or_else(|_| json!({}))
    } else {
        schema::normalize_extra_keybind(Some(entry), "recordingKeybindExtra")
            .unwrap_or_else(|_| json!({}))
    }
}

pub fn convert_clip_basic_ini_to_keybind(raw: &str, index: usize) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return json!({});
    };
    let Some(bindings) = data
        .get("bindings")
        .or_else(|| data.get("ReplayBuffer.Save"))
        .and_then(Value::as_array)
    else {
        return json!({});
    };
    let Some(entry) = bindings.get(index).filter(|v| !v.is_null()) else {
        return json!({});
    };
    if index == 0 {
        schema::normalize_clip_keybind(Some(entry)).unwrap_or_else(|_| json!({}))
    } else {
        schema::normalize_extra_keybind(Some(entry), "clipKeybindExtra")
            .unwrap_or_else(|_| json!({}))
    }
}

fn parse_obs_major(ver: &str) -> Option<u32> {
    let first = ver.trim().split('.').next()?;
    let digits: String = first.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

pub fn get_replay_buffer_hotkey_json() -> ObsResult {
    let result = obs_request::invoke("GetVersion", None, 3000);
    if !result.ok {
        return result;
    }
    let ver = result
        .data
        .as_ref()
        .and_then(|d| d.get("obsVersion"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(major) = parse_obs_major(ver) else {
        return ObsResult {
            ok: false,
            unavailable: false,
            request_type: "GetVersion".into(),
            code: 0,
            message: locales::message("settings.obsVersionIsInvalid", &[]),
            data: None,
        };
    };
    let key = if major >= 33 {
        "OBSBasic.SaveReplayBuffer"
    } else {
        "ReplayBuffer"
    };
    get_obs_profile_parameter_safe("Hotkeys", key)
}

pub fn set_replay_buffer_hotkey_json(combo: Option<&Value>, extra: Option<&Value>) -> ObsResult {
    let r = set_obs_profile_parameter_safe(
        "Hotkeys",
        "ReplayBuffer",
        &convert_clip_keybind_to_basic_ini(combo, extra),
    );
    if !r.ok {
        return r;
    }
    set_obs_profile_parameter_safe(
        "Hotkeys",
        "OBSBasic.SaveReplayBuffer",
        &convert_recording_keybind_to_basic_ini(combo, extra),
    )
}

pub fn set_recording_hotkey_pair_json(start_json: &str, stop_json: &str) -> Value {
    let mut errors = Vec::new();
    for (name, val) in [
        ("OBSBasic.StartRecording", start_json),
        ("OBSBasic.StopRecording", stop_json),
    ] {
        let r = set_obs_profile_parameter_safe("Hotkeys", name, val);
        if !r.ok {
            errors.push(format!("{name}: {}", r.message));
        }
    }
    if !errors.is_empty() {
        json!({ "ok": false, "message": errors.join("; ") })
    } else {
        json!({ "ok": true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_ini_roundtrip_and_dedup() {
        let primary = json!({ "control": true, "key": "OBS_KEY_F8" });
        let dup = json!({ "control": true, "key": "OBS_KEY_F8" });
        let extra = json!({ "alt": true, "key": "OBS_KEY_F9" });

        let dedup_json = convert_clip_keybind_to_basic_ini(Some(&primary), Some(&dup));
        let parsed: Value = serde_json::from_str(&dedup_json).unwrap();
        assert_eq!(parsed["ReplayBuffer.Save"].as_array().unwrap().len(), 1);

        let pair_json = convert_clip_keybind_to_basic_ini(Some(&primary), Some(&extra));
        assert_eq!(convert_clip_basic_ini_to_keybind(&pair_json, 0), primary);
        assert_eq!(convert_clip_basic_ini_to_keybind(&pair_json, 1), extra);
    }
}
