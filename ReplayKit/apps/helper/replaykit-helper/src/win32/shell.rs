use super::to_wide;
use super::window::focus_hwnd;
// Win32 and COM interop for window management, job objects, processes, files, Explorer, clipboard, DPAPI, thumbnails, and icons
use crate::log;
use crate::process_args;
use crate::shared::windows_env;
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, GetLastError, HANDLE,
    HGLOBAL, LocalFree, POINT,
};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{
    CreateHardLinkW, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Shell::{
    DROPFILES, Folder2, IShellFolderViewDual, IShellWindows,
    IWebBrowserApp,
    ShellExecuteW, ShellWindows,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{BOOL, Interface, PCWSTR};

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

pub fn move_file_replace(src: &Path, dest: &Path) -> io::Result<()> {
    let src_w = to_wide(&src.to_string_lossy());
    let dest_w = to_wide(&dest.to_string_lossy());
    let start = Instant::now();
    for attempt in 1u32.. {
        let ok = unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dest_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
            .is_ok()
        };
        if ok {
            if attempt > 1 {
                let name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("");
                log::write(&format!(
                    "MoveFileReplace: {name} was busy, replaced on attempt {attempt} after {} ms",
                    start.elapsed().as_millis()
                ));
            }
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if (err != ERROR_ACCESS_DENIED && err != ERROR_SHARING_VIOLATION)
            || start.elapsed() >= Duration::from_millis(250)
        {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    unreachable!()
}

pub fn create_hard_link(new_link: &Path, existing: &Path) -> io::Result<()> {
    let link_w = to_wide(&new_link.to_string_lossy());
    let existing_w = to_wide(&existing.to_string_lossy());
    unsafe {
        CreateHardLinkW(PCWSTR(link_w.as_ptr()), PCWSTR(existing_w.as_ptr()), None)
            .map_err(|e| io::Error::from_raw_os_error(e.code().0))
    }
}

pub fn shell_open(target: &str, args: Option<&str>, workdir: Option<&Path>) -> bool {
    let op = to_wide("open");
    let file = to_wide(target);
    let params = args.map(to_wide);
    let dir = workdir.map(|d| to_wide(&d.to_string_lossy()));
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            params.as_ref().map(|p| PCWSTR(p.as_ptr())).unwrap_or(PCWSTR::null()),
            dir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

fn full_path_for_compare(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    let norm = replaykit_shared::win32_common::normalize_full_path(Path::new(path));
    Some(norm.to_string_lossy().trim_end_matches(['\\', '/']).to_string())
}

fn file_url_to_local_path(loc: &str) -> Option<String> {
    if loc.len() < 5 || !loc[..5].eq_ignore_ascii_case("file:") {
        return None;
    }
    let rest = &loc[5..];
    let decoded = urlencoding::decode(rest)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| rest.to_string());
    if let Some(drive) = decoded.strip_prefix("///") {
        Some(drive.replace('/', "\\"))
    } else if let Some(unc) = decoded.strip_prefix("//") {
        Some(format!("\\\\{}", unc.replace('/', "\\")))
    } else {
        Some(decoded.replace('/', "\\"))
    }
}

// find an already-open File Explorer window showing target_path via ShellWindows so opening a folder raises the existing window instead of stacking duplicates
pub fn get_explorer_hwnd_for_path(target_path: &Path) -> isize {
    let Some(full) = full_path_for_compare(&target_path.to_string_lossy()) else {
        return 0;
    };
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let found = get_explorer_hwnd_inner(&full);
    if init.is_ok() {
        unsafe { CoUninitialize() };
    }
    found
}

fn shell_folder_view_path(browser: &IWebBrowserApp) -> Option<String> {
    let doc = unsafe { browser.Document() }.ok()?;
    let view = doc.cast::<IShellFolderViewDual>().ok()?;
    let folder = unsafe { view.Folder() }.ok()?;
    let folder2 = folder.cast::<Folder2>().ok()?;
    let item = unsafe { folder2.Self_() }.ok()?;
    let path = unsafe { item.Path() }.ok()?;
    Some(path.to_string())
}

fn get_explorer_hwnd_inner(full: &str) -> isize {
    let Ok(windows) = (unsafe { CoCreateInstance::<_, IShellWindows>(&ShellWindows, None, CLSCTX_ALL) }) else {
        return 0;
    };
    let Ok(count) = (unsafe { windows.Count() }) else {
        return 0;
    };
    for i in 0..count {
        let mut var = VARIANT::default();
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = i;
        }
        let Ok(disp) = (unsafe { windows.Item(&var) }) else {
            continue;
        };
        let Ok(browser) = disp.cast::<IWebBrowserApp>() else {
            continue;
        };
        let win_path = unsafe { browser.LocationURL() }
            .ok()
            .map(|b| b.to_string())
            .and_then(|u| file_url_to_local_path(&u))
            .or_else(|| shell_folder_view_path(&browser));
        let Some(here) = win_path.as_deref().and_then(full_path_for_compare) else {
            continue;
        };
        if here.eq_ignore_ascii_case(full)
            && let Ok(hwnd) = unsafe { browser.HWND() }
            && hwnd.0 != 0
        {
            return hwnd.0;
        }
    }
    0
}

// shows a file in Explorer: a window that already has its folder open is raised, else the folder opens with the file selected
pub fn reveal_in_explorer(full: &Path) -> bool {
    if let Some(parent) = full.parent() {
        let existing = get_explorer_hwnd_for_path(parent);
        if existing != 0 {
            let _ = focus_hwnd(existing);
            return true;
        }
    }
    // explorer.exe /select,"<path>" opens the containing folder with the file highlighted; arguments must be one raw string because Explorer parses /select,<rest> as a unit
    let arg = format!("/select,{}", process_args::quote(&full.to_string_lossy()));
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()
        .is_ok()
}

pub fn open_folder_in_explorer(folder: &Path) -> bool {
    let existing = get_explorer_hwnd_for_path(folder);
    if existing != 0 {
        let _ = focus_hwnd(existing);
        return true;
    }
    let arg = process_args::quote(&folder.to_string_lossy());
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()
        .is_ok()
}

use std::os::windows::process::CommandExt;

pub fn clipboard_set_text(text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * 2;
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            let ptr = GlobalLock(hmem);
            let transferred = if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_ok()
            } else {
                false
            };
            if !transferred {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
            }
            transferred
        } else {
            false
        };
        let _ = CloseClipboard();
        ok
    }
}

pub fn clipboard_get_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = GetClipboardData(CF_UNICODETEXT).ok().and_then(|h| {
            let ptr = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let s = OsString::from_wide(std::slice::from_raw_parts(ptr, len))
                .to_string_lossy()
                .into_owned();
            let _ = GlobalUnlock(HGLOBAL(h.0));
            Some(s)
        });
        let _ = CloseClipboard();
        result
    }
}

pub fn clipboard_set_file_drop(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide_files: Vec<u16> = Vec::new();
    for p in paths {
        wide_files.extend(p.as_os_str().encode_wide());
        wide_files.push(0);
    }
    wide_files.push(0);
    let header_size = std::mem::size_of::<DROPFILES>();
    let total = header_size + wide_files.len() * 2;
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total) {
            let ptr = GlobalLock(hmem) as *mut u8;
            let transferred = if !ptr.is_null() {
                let df = DROPFILES {
                    pFiles: header_size as u32,
                    pt: POINT { x: 0, y: 0 },
                    fNC: BOOL(0),
                    fWide: BOOL(1),
                };
                std::ptr::write(ptr as *mut DROPFILES, df);
                std::ptr::copy_nonoverlapping(
                    wide_files.as_ptr() as *const u8,
                    ptr.add(header_size),
                    wide_files.len() * 2,
                );
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_HDROP, Some(HANDLE(hmem.0))).is_ok()
            } else {
                false
            };
            if !transferred {
                let _ = windows::Win32::Foundation::GlobalFree(Some(hmem));
            }
            transferred
        } else {
            false
        };
        let _ = CloseClipboard();
        ok
    }
}

pub fn dpapi_protect(plain: &[u8]) -> io::Result<Vec<u8>> {
    unsafe {
        let inp = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(&inp, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let slice = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)));
        Ok(slice)
    }
}

pub fn dpapi_unprotect(cipher: &[u8]) -> io::Result<Vec<u8>> {
    unsafe {
        let inp = CRYPT_INTEGER_BLOB {
            cbData: cipher.len() as u32,
            pbData: cipher.as_ptr() as *mut u8,
        };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(&inp, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let slice = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)));
        Ok(slice)
    }
}

