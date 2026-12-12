use super::{from_wide_null, to_wide};
// Win32 and COM interop for window management, job objects, processes, files, Explorer, clipboard, DPAPI, thumbnails, and icons
use crate::state::constants;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, FILETIME, GetLastError, HANDLE, MAX_PATH, STILL_ACTIVE,
};
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateProcessW,
    GetCurrentProcess, GetExitCodeProcess,
    GetProcessTimes, INFINITE, OpenProcess, OpenProcessToken, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{PCWSTR, PWSTR};
pub fn is_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }
}

pub fn process_name_for_pid(pid: u32) -> Option<String> {
    process_image_path(pid).and_then(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
    })
}

pub fn process_start_time_filetime(pid: u32) -> Option<i64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        Some(((created.dwHighDateTime as i64) << 32) | (created.dwLowDateTime as i64))
    }
}

#[derive(Clone, Debug)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
}

pub fn list_processes() -> Vec<ProcessEntry> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                out.push(ProcessEntry {
                    pid: entry.th32ProcessID,
                    parent_pid: entry.th32ParentProcessID,
                    exe_name: from_wide_null(&entry.szExeFile),
                });
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

pub fn find_obs_processes() -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    for p in list_processes() {
        if constants::is_obs_process_name(&p.exe_name)
            && let Some(path) = process_image_path(p.pid)
        {
            out.push((p.pid, path));
        }
    }
    out
}

pub fn obs_app_path_from_registry() -> Option<PathBuf> {
    let subkey = to_wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\obs64.exe");
    for view in [KEY_READ | KEY_WOW64_64KEY, KEY_READ | KEY_WOW64_32KEY] {
        unsafe {
            let mut key = windows::Win32::System::Registry::HKEY::default();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(subkey.as_ptr()), Some(0), view, &mut key)
                .is_err()
            {
                continue;
            }
            let mut buf = vec![0u16; MAX_PATH as usize * 2];
            let mut bytes = (buf.len() * 2) as u32;
            let mut reg_type = REG_VALUE_TYPE(0);
            let ok = RegQueryValueExW(
                key,
                PCWSTR::null(),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut bytes),
            )
            .is_ok();
            let _ = RegCloseKey(key);
            if !ok || bytes < 2 {
                continue;
            }
            let s = from_wide_null(&buf[..(bytes as usize / 2)]);
            if !s.is_empty() {
                let p = PathBuf::from(&s);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

// PROCESS_QUERY_LIMITED_INFORMATION works cross-integrity-level (non-elevated helper watching an elevated OBS), unlike SYNCHRONIZE access
pub fn open_parent_for_sync(pid: u32) -> isize {
    if pid == 0 {
        return 0;
    }
    unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    }
}

pub fn parent_exited(handle: isize) -> bool {
    if handle == 0 {
        return false;
    }
    unsafe {
        let mut code = 0u32;
        if GetExitCodeProcess(HANDLE(handle as *mut _), &mut code).is_err() {
            return true;
        }
        code != STILL_ACTIVE.0 as u32
    }
}

pub fn close_handle(handle: isize) {
    if handle != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(handle as *mut _));
        }
    }
}

pub fn wait_for_process_exit(pid: u32, timeout_ms: u32) -> bool {
    unsafe {
        let handle = match OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => {
                // access denied means the process still exists at a higher integrity level; only a missing process counts as exited
                return GetLastError() != ERROR_ACCESS_DENIED;
            }
        };
        let wait = WaitForSingleObject(handle, timeout_ms);
        let _ = CloseHandle(handle);
        wait.0 == 0
    }
}

pub fn force_terminate_and_wait(pid: u32, timeout_ms: u32) -> bool {
    unsafe {
        let handle = match OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => h,
            Err(_) => {
                // access denied means the process still exists at higher privilege; only a missing process counts as exited
                return GetLastError() != ERROR_ACCESS_DENIED;
            }
        };
        let _ = TerminateProcess(handle, 1);
        let wait = WaitForSingleObject(handle, timeout_ms);
        let _ = CloseHandle(handle);
        wait.0 == 0
    }
}

pub fn is_obs_family_process(pid: u32) -> bool {
    let Some(name) = process_name_for_pid(pid) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "obs64" || lower == "obs" || lower.starts_with("obs-")
}


pub fn create_kill_on_close_job() -> isize {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            return 0;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        job.0 as isize
    }
}

fn start_detached_handle(command_line: &str, working_dir: Option<&Path>) -> Option<(HANDLE, u32)> {
    let mut cmd_wide = to_wide(command_line);
    let cwd_wide = working_dir.map(|p| to_wide(&p.to_string_lossy()));
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE.0 as u16,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW.0 | CREATE_BREAKAWAY_FROM_JOB.0),
            None,
            cwd_wide
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    Some((pi.hProcess, pi.dwProcessId))
}

pub fn spawn_detached(command_line: &str, working_dir: Option<&Path>) -> u32 {
    match start_detached_handle(command_line, working_dir) {
        Some((h, pid)) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            pid
        }
        None => 0,
    }
}

pub fn run_detached(command_line: &str, working_dir: Option<&Path>) -> Option<u32> {
    let (h, _) = start_detached_handle(command_line, working_dir)?;
    unsafe {
        let wait = WaitForSingleObject(h, INFINITE);
        let mut code = 0u32;
        let ok = wait.0 == 0 && GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        if ok { Some(code) } else { None }
    }
}


pub fn trim_working_set() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

// 480x270 jpeg (quality 86) via shell thumbnail handler + wic, letterboxed on black

pub fn run_hidden_output(exe: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .output()
}


pub fn exe_file_version(path: &Path) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW};
    let wide = to_wide(&path.to_string_lossy());
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wide.as_ptr()), Some(0), size, data.as_mut_ptr() as *mut core::ffi::c_void).ok()?;
        let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let root = to_wide("\\");
        if !VerQueryValueW(data.as_ptr() as *const core::ffi::c_void, PCWSTR(root.as_ptr()), &mut info, &mut len).as_bool() || info.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
            return None;
        }
        let fixed = &*(info as *const VS_FIXEDFILEINFO);
        Some(format!("{}.{}.{}.{}", fixed.dwFileVersionMS >> 16, fixed.dwFileVersionMS & 0xFFFF, fixed.dwFileVersionLS >> 16, fixed.dwFileVersionLS & 0xFFFF))
    }
}
