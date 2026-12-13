#![windows_subsystem = "windows"]

// native Rust OBS Studio role host (obs64.exe): runs CEF browser helper roles and the ReplayKit helper DLL under OBS's process group and audio session grouping
use replaykit_shared::values::{
    AUDIO_GROUP_OBS_SESSION_GROUP, REPLAYKIT_FOLDER_HELPER_EXE, REPLAYKIT_FOLDER_NAME,
    TOAST_IDENTITY_APP_ID,
};
use replaykit_shared::win32_common::{normalize_full_path, to_wide_null, to_wide_path};
use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::thread;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HINSTANCE, HMODULE, LocalFree,
};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioSessionControl, IAudioSessionManager, IMMDeviceEnumerator,
    MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree,
};
use windows::Win32::System::Diagnostics::Debug::{
    OutputDebugStringA, SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows::Win32::System::Environment::{GetCommandLineW, GetEnvironmentVariableW};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::LibraryLoader::{
    AddDllDirectory, GetModuleFileNameW, GetModuleHandleW, GetProcAddress,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
    SetDefaultDllDirectories,
};
use windows::Win32::System::Threading::{GetCurrentProcess, INFINITE, Sleep};
use windows::Win32::UI::Shell::{
    CommandLineToArgvW, FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    SetCurrentProcessExplicitAppUserModelID,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxA};
use windows::core::{BOOL, GUID, PCSTR, PCWSTR, PWSTR};

const OBS_HOST_VERSION: &str = env!("OBS_HOST_VERSION");
const OBS_BROWSER_ROLE_PATH: &str = env!("OBS_BROWSER_ROLE_PATH");

#[unsafe(no_mangle)]
pub extern "C" fn ProcessHostVersion() -> u32 {
    1
}

struct ProcessGroup {
    handle: Option<HANDLE>,
}

impl ProcessGroup {
    fn join() -> Result<Self, String> {
        let mut grouped = BOOL(0);
        unsafe { IsProcessInJob(GetCurrentProcess(), None, &mut grouped) }
            .map_err(|_| "Cannot query the OBS process group.".to_string())?;
        if grouped.as_bool() {
            return Ok(Self { handle: None });
        }
        let handle = unsafe { CreateJobObjectW(None, None) }
            .map_err(|_| "Cannot establish the OBS process group.".to_string())?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_ok()
                && AssignProcessToJobObject(handle, GetCurrentProcess()).is_ok()
        };
        if !ok {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err("Cannot establish the OBS process group.".to_string());
        }
        Ok(Self {
            handle: Some(handle),
        })
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn parse_guid(s: &str) -> Option<GUID> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let data1 = u32::from_str_radix(&hex[0..8], 16).ok()?;
    let data2 = u16::from_str_radix(&hex[8..12], 16).ok()?;
    let data3 = u16::from_str_radix(&hex[12..16], 16).ok()?;
    let mut data4 = [0u8; 8];
    for (idx, slot) in data4.iter_mut().enumerate() {
        let off = 16 + idx * 2;
        *slot = u8::from_str_radix(&hex[off..off + 2], 16).ok()?;
    }
    Some(GUID::from_values(data1, data2, data3, data4))
}

fn executable_path() -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return Err("Cannot locate the OBS host.".to_string());
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len])))
}

fn load_module(path: &Path) -> Result<HMODULE, String> {
    let resolved = std::fs::canonicalize(path)
        .ok()
        .map(|p| {
            let s = p.to_string_lossy();
            PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
        })
        .unwrap_or_else(|| normalize_full_path(path));
    let wide = to_wide_path(&resolved);
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    module.map_err(|_| {
        let code = unsafe { GetLastError().0 };
        let leaf = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        format!("Cannot load {leaf} (Windows error {code}).")
    })
}

fn check_hr(hr: windows::core::HRESULT) -> Result<(), String> {
    if hr.is_err() {
        return Err(format!(
            "The ReplayKit runtime could not start (HRESULT {}).",
            hr.0 as u32
        ));
    }
    Ok(())
}

fn roaming_appdata() -> Result<PathBuf, String> {
    let mut env_buf = vec![0u16; 32768];
    let key = to_wide_null("APPDATA");
    let len = unsafe { GetEnvironmentVariableW(PCWSTR(key.as_ptr()), Some(&mut env_buf)) } as usize;
    if len >= env_buf.len() {
        return Err("The application data directory is invalid.".to_string());
    }
    let root = if len > 0 {
        PathBuf::from(OsString::from_wide(&env_buf[..len]))
    } else {
        let roaming = unsafe { SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, None) }
            .map_err(|e| {
                format!(
                    "The ReplayKit runtime could not start (HRESULT {}).",
                    e.code().0 as u32
                )
            })?;
        let text = unsafe { roaming.to_string() };
        unsafe {
            CoTaskMemFree(Some(roaming.0 as *const core::ffi::c_void));
        }
        let text = text.map_err(|_| "The application data directory is invalid.".to_string())?;
        PathBuf::from(text)
    };
    if !root.is_absolute() {
        return Err("The application data directory must be absolute.".to_string());
    }
    Ok(root)
}

fn run_helper() -> Result<i32, String> {
    check_hr(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) })?;
    let root = roaming_appdata()?;
    let assembly = root
        .join("obs-studio")
        .join(REPLAYKIT_FOLDER_NAME)
        .join(REPLAYKIT_FOLDER_HELPER_EXE);
    let helper_dir = assembly
        .parent()
        .ok_or_else(|| "The ReplayKit helper library is missing.".to_string())?;
    let helper_dll = helper_dir.join("replaykit_helper.dll");
    if !helper_dll.is_file() {
        return Err("The ReplayKit helper library is missing.".to_string());
    }
    let dir_wide = to_wide_path(helper_dir);
    let configured = unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).is_ok()
            && !AddDllDirectory(PCWSTR(dir_wide.as_ptr())).is_null()
    };
    if !configured {
        return Err("Cannot configure the helper library directory.".to_string());
    }

    let module = load_module(&helper_dll)?;
    let proc = unsafe { GetProcAddress(module, PCSTR(c"RunHelper".as_ptr().cast())) }
        .ok_or_else(|| "The ReplayKit helper library is incompatible.".to_string())?;
    let run_fn: extern "C" fn(*const u16) -> i32 = unsafe { std::mem::transmute(proc) };
    let cmd = unsafe { GetCommandLineW() };
    Ok(run_fn(cmd.0))
}

// puts the pages and the helper under the grouping id the plugin gives obs, so the windows mixer shows them as one slider; a thread of its own holds the sessions for the life of the process, since windows drops a default session nobody holds and the helper needs its main thread free of the multithreaded apartment
fn group_audio_with_obs() {
    let Some(group_guid) = parse_guid(AUDIO_GROUP_OBS_SESSION_GROUP) else {
        return;
    };
    let _ = thread::spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        let mut held: Vec<IAudioSessionControl> = Vec::new();
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            && let Ok(devices) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            && let Ok(count) = devices.GetCount()
        {
            for i in 0..count {
                if let Ok(device) = devices.Item(i)
                    && let Ok(manager) = device.Activate::<IAudioSessionManager>(CLSCTX_ALL, None)
                    && let Ok(session) = manager.GetAudioSessionControl(None, 0)
                    && session
                        .SetGroupingParam(&group_guid, std::ptr::null())
                        .is_ok()
                {
                    held.push(session);
                }
            }
        }
        Sleep(INFINITE);
        drop(held);
    });
}

#[derive(Debug, PartialEq, Eq)]
enum Role {
    Version,
    HostCheck,
    Helper,
    Browser { audio_service: bool },
}

fn parse_role(arguments: &[String]) -> Result<Role, String> {
    if arguments.len() == 2 && arguments[1] == "--version" {
        return Ok(Role::Version);
    }
    let mut helper = false;
    let mut browser = false;
    let mut check = false;
    let mut audio_service = false;
    for (i, argument) in arguments.iter().enumerate().skip(1) {
        if argument == "--replaykit-helper" {
            if i != 1 || helper {
                return Err("Invalid helper startup arguments.".to_string());
            }
            helper = true;
        }
        if argument.starts_with("--type=") {
            if browser || argument.len() <= 7 || argument.len() > 80 {
                return Err("Invalid browser startup arguments.".to_string());
            }
            browser = true;
        }
        if argument == "--host-check" {
            check = true;
        }
        if argument.contains("audio.mojom.AudioService") {
            audio_service = true;
        }
    }
    if browser && helper {
        return Err("Conflicting OBS host roles.".to_string());
    }
    if check {
        if arguments.len() != 2 || browser || helper {
            return Err("Invalid host verification arguments.".to_string());
        }
        return Ok(Role::HostCheck);
    }
    if helper {
        return Ok(Role::Helper);
    }
    if browser {
        return Ok(Role::Browser { audio_service });
    }
    Err("This OBS role host only starts browser or ReplayKit helper processes. Start OBS Studio normally.".to_string())
}

fn run(directory: &Path, arguments: &[String]) -> Result<i32, String> {
    match parse_role(arguments)? {
        Role::Version => {
            let line = format!("OBS Studio role host - {OBS_HOST_VERSION}\n");
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.flush();
            Ok(0)
        }
        Role::HostCheck => {
            let role = load_module(&directory.join(OBS_BROWSER_ROLE_PATH))?;
            if unsafe { GetProcAddress(role, PCSTR(c"RunBrowser".as_ptr().cast())) }.is_none() {
                return Err("The OBS host components are incompatible.".to_string());
            }
            Ok(0)
        }
        Role::Helper => {
            let _group = ProcessGroup::join()?;
            group_audio_with_obs();
            run_helper()
        }
        Role::Browser { audio_service } => {
            let _group = ProcessGroup::join()?;
            // only the audio service plays sound, so the other browser processes leave the sessions alone
            if audio_service {
                group_audio_with_obs();
            }
            let module = load_module(&directory.join(OBS_BROWSER_ROLE_PATH))?;
            let proc = unsafe { GetProcAddress(module, PCSTR(c"RunBrowser".as_ptr().cast())) }
                .ok_or_else(|| "The browser host component is incompatible.".to_string())?;
            let run_fn: extern "C" fn(HINSTANCE) -> i32 = unsafe { std::mem::transmute(proc) };
            let inst = unsafe { GetModuleHandleW(None) }
                .map(|m| HINSTANCE(m.0))
                .map_err(|_| "Cannot locate the OBS host module.".to_string())?;
            Ok(run_fn(inst))
        }
    }
}

fn read_command_line_args() -> Result<(String, Vec<String>), String> {
    let raw_ptr = unsafe { GetCommandLineW() };
    let full_cmd = unsafe { raw_ptr.to_string() }.unwrap_or_default();
    let mut count: i32 = 0;
    let parsed = unsafe { CommandLineToArgvW(raw_ptr, &mut count) };
    if parsed.is_null() || count <= 0 {
        return Err("Cannot read startup arguments.".to_string());
    }
    let slice = unsafe { std::slice::from_raw_parts(parsed, count as usize) };
    let args_res: Result<Vec<String>, _> = slice
        .iter()
        .map(|p: &PWSTR| unsafe { p.to_string() })
        .collect();
    unsafe {
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(parsed.cast())));
    }
    let args = args_res.map_err(|_| "Cannot read startup arguments.".to_string())?;
    Ok((full_cmd, args))
}

fn app_main() -> Result<i32, String> {
    let (_, arguments) = read_command_line_args()?;
    let exe = executable_path()?;
    let directory = exe
        .parent()
        .ok_or_else(|| "Cannot locate the OBS host.".to_string())?;
    let parent_dir = directory
        .parent()
        .ok_or_else(|| "Cannot configure the OBS library directory.".to_string())?;
    let parent_wide = to_wide_path(parent_dir);
    let configured = unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).is_ok()
            && !AddDllDirectory(PCWSTR(parent_wide.as_ptr())).is_null()
    };
    if !configured {
        return Err("Cannot configure the OBS library directory.".to_string());
    }
    let aumid = to_wide_null(TOAST_IDENTITY_APP_ID);
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid.as_ptr())) }.map_err(|e| {
        format!(
            "The ReplayKit runtime could not start (HRESULT {}).",
            e.code().0 as u32
        )
    })?;
    run(directory, &arguments)
}

fn main() {
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
    }
    let code = match app_main() {
        Ok(c) => c,
        Err(msg) => {
            if let Ok(cmsg) = CString::new(msg.as_str()) {
                unsafe { OutputDebugStringA(PCSTR(cmsg.as_ptr().cast())) };
            }
            let _ = writeln!(std::io::stderr(), "{msg}");
            let cmd = unsafe { GetCommandLineW().to_string() }.unwrap_or_default();
            let diagnostic = cmd.contains("--host-")
                || cmd.contains("--version")
                || cmd.contains("--help");
            if !diagnostic && !cmd.contains("--type=")
                && let Ok(cmsg) = CString::new(msg.as_str())
            {
                unsafe {
                    let _ = MessageBoxA(
                        None,
                        PCSTR(cmsg.as_ptr().cast()),
                        PCSTR(c"ReplayKit OBS host".as_ptr().cast()),
                        MB_OK | MB_ICONERROR,
                    );
                }
            }
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_obs_audio_group_guid() {
        let g = parse_guid(AUDIO_GROUP_OBS_SESSION_GROUP).expect("valid guid");
        assert_eq!(g.data1, 0x3c7e_91a4);
        assert_eq!(g.data2, 0x0b2d);
        assert_eq!(g.data3, 0x4f6e);
        assert_eq!(g.data4, [0x8a, 0x15, 0x7d, 0x9c, 0x2e, 0x4b, 0x6f, 0x02]);
    }

    #[test]
    fn validates_role_arguments() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_role(&s(&["obs64.exe", "--version"])).unwrap(), Role::Version);
        assert_eq!(parse_role(&s(&["obs64.exe", "--host-check"])).unwrap(), Role::HostCheck);
        assert_eq!(parse_role(&s(&["obs64.exe", "--replaykit-helper", "--port", "8767"])).unwrap(), Role::Helper);
        assert_eq!(
            parse_role(&s(&["obs64.exe", "--type=utility", "--utility-sub-type=audio.mojom.AudioService"])).unwrap(),
            Role::Browser { audio_service: true }
        );
        assert!(parse_role(&s(&["obs64.exe"])).is_err());
        assert!(parse_role(&s(&["obs64.exe", "--replaykit-helper", "--type=renderer"])).is_err());
        assert!(parse_role(&s(&["obs64.exe", "--foo", "--replaykit-helper"])).is_err());
        assert!(parse_role(&s(&["obs64.exe", "--type="])).is_err());
    }

    #[test]
    fn process_host_version_and_invalid_guid_handling() {
        assert_eq!(ProcessHostVersion(), 1);
        assert!(parse_guid("not-a-guid").is_none());
        assert!(parse_guid("zzzzzzzz-0b2d-4f6e-8a15-7d9c2e4b6f02").is_none());
    }
}
