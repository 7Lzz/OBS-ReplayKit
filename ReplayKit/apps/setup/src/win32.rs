// win32 filesystem, process, registry, and string helpers shared across setup modules
use std::fs;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, VerQueryValueW, VS_FIXEDFILEINFO,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{PCWSTR, PWSTR};

pub use replaykit_shared::win32_common::{
    normalize_full_path as full_path, to_wide_null as wide,
    to_wide_path as wide_path,
};

// every dll this exe imports is a windows one, and the setup runs as admin from the folder it was downloaded to, so a dll of the same name dropped next to it must never be the one loaded
pub fn harden_dll_search() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

pub fn current_exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

pub fn full_path_str(p: &Path) -> String {
    full_path(p).to_string_lossy().into_owned()
}

pub fn eq_path(a: &Path, b: &Path) -> bool {
    full_path_str(a)
        .trim_end_matches(['\\', '/'])
        .eq_ignore_ascii_case(full_path_str(b).trim_end_matches(['\\', '/']))
}

pub fn starts_with_dir(target: &Path, dir: &Path) -> bool {
    let mut prefix = full_path_str(dir).trim_end_matches(['\\', '/']).to_string();
    prefix.push('\\');
    let full = full_path_str(target);
    full.len() >= prefix.len() && full[..prefix.len()].eq_ignore_ascii_case(&prefix)
}

pub fn relative_path(base: &Path, target: &Path) -> PathBuf {
    let base_full = full_path(base);
    let target_full = full_path(target);
    let base_comps: Vec<_> = base_full.components().collect();
    let target_comps: Vec<_> = target_full.components().collect();
    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common]
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&target_comps[common].as_os_str().to_string_lossy())
    {
        common += 1;
    }
    if common == 0 {
        return target_full;
    }
    let mut rel = PathBuf::new();
    for _ in common..base_comps.len() {
        rel.push("..");
    }
    for comp in &target_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel
    }
}

pub fn move_file_replace(source: &Path, destination: &Path) -> io::Result<()> {
    let src = wide_path(source);
    let dst = wide_path(destination);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH;
    unsafe { MoveFileExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), flags) }
        .map_err(|_| io::Error::last_os_error())
}

pub fn create_temp_subdirectory(prefix: &str) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..32 {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let candidate = base.join(format!("{prefix}{}", &id[..12]));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique temporary directory",
    ))
}

pub fn reg_query_sz(hkey: HKEY, name: &str) -> Option<String> {
    let wname = wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let err = unsafe { RegQueryValueExW(hkey, PCWSTR(wname.as_ptr()), None, Some(&mut ty), None, Some(&mut size)) };
    if err.is_err() || ty != REG_SZ || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
    };
    if err.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

pub fn reg_query_dword(hkey: HKEY, name: &str) -> Option<u32> {
    let wname = wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut val = 0u32;
    let mut size = 4u32;
    let err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    if err.is_err() || ty != REG_DWORD {
        return None;
    }
    Some(val)
}

pub fn reg_enum_subkeys(hkey: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0u32;
    loop {
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let res = unsafe {
            RegEnumKeyExW(
                hkey,
                index,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if res.is_err() {
            break;
        }
        index += 1;
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

pub fn reg_open_read(root: HKEY, subkey: &str, extra_flags: u32) -> Option<HKEY> {
    let wsub = wide(subkey);
    let mut h = HKEY::default();
    let sam = windows::Win32::System::Registry::REG_SAM_FLAGS(KEY_READ.0 | extra_flags);
    if unsafe { RegOpenKeyExW(root, PCWSTR(wsub.as_ptr()), Some(0), sam, &mut h) }.is_ok() {
        Some(h)
    } else {
        None
    }
}

pub struct RegKeyGuard(pub HKEY);
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcEntry {
    pub pid: u32,
    pub exe_name: String,
    pub image_path: Option<PathBuf>,
    pub session_id: Option<u32>,
}

pub fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let res = query_handle_image_path(handle);
    unsafe {
        let _ = CloseHandle(handle);
    }
    res
}

pub fn query_handle_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut stack_buf = [0u16; 512];
    let mut len = stack_buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(stack_buf.as_mut_ptr()),
            &mut len,
        )
    };
    if ok.is_ok() && len > 0 {
        let s = std::ffi::OsString::from_wide(&stack_buf[..len as usize]);
        return Some(PathBuf::from(s));
    }
    if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    };
    if ok.is_ok() && len > 0 {
        let s = std::ffi::OsString::from_wide(&buf[..len as usize]);
        Some(PathBuf::from(s))
    } else {
        None
    }
}

pub fn process_session_id(pid: u32) -> Option<u32> {
    let mut sid = 0u32;
    if unsafe { ProcessIdToSessionId(pid, &mut sid) }.is_ok() {
        Some(sid)
    } else {
        None
    }
}

pub fn list_processes_by_names(names: &[&str]) -> Vec<ProcEntry> {
    let mut out = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while ok {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        let stem = Path::new(&exe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&exe_name);
        if names.iter().any(|n| {
            let n_stem = Path::new(n).file_stem().and_then(|s| s.to_str()).unwrap_or(n);
            stem.eq_ignore_ascii_case(n_stem)
        }) {
            let pid = entry.th32ProcessID;
            let image_path = query_process_image_path(pid);
            let session_id = process_session_id(pid);
            out.push(ProcEntry {
                pid,
                exe_name,
                image_path,
                session_id,
            });
        }
        ok = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    out
}

pub fn file_version_string(path: &Path) -> Option<String> {
    let wpath = wide_path(path);
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wpath.as_ptr()), Some(&mut handle)) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(PCWSTR(wpath.as_ptr()), Some(0), size, buf.as_mut_ptr() as *mut _) }.is_err() {
        return None;
    }
    let sub = wide("\\");
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if !unsafe { VerQueryValueW(buf.as_ptr() as *const _, PCWSTR(sub.as_ptr()), &mut ptr, &mut len) }.as_bool()
        || ptr.is_null()
        || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
    {
        return None;
    }
    let info = unsafe { &*(ptr as *const VS_FIXEDFILEINFO) };
    let major = (info.dwFileVersionMS >> 16) & 0xFFFF;
    let minor = info.dwFileVersionMS & 0xFFFF;
    let build = (info.dwFileVersionLS >> 16) & 0xFFFF;
    let rev = info.dwFileVersionLS & 0xFFFF;
    Some(format!("{major}.{minor}.{build}.{rev}"))
}

pub fn is_valid_filename_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." {
        return false;
    }
    !seg.chars().any(|c| {
        (c as u32) < 0x20 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    })
}

pub fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::GetCurrentProcess;

    #[test]
    fn query_handle_image_path_returns_current_exe_via_stack_buffer() {
        let got = query_handle_image_path(unsafe { GetCurrentProcess() })
            .expect("current process image path should resolve");
        let expected = current_exe_path();
        assert!(eq_path(&got, &expected), "got {got:?}, expected {expected:?}");
    }
}
