// thin native stub exe that loads replaykit_helper.dll from its own directory and hands off GetCommandLineW
#![windows_subsystem = "console"]

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
};

type RunHelperFn = unsafe extern "C" fn(*const u16) -> i32;

fn self_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    buf.truncate(len as usize);
    let path = PathBuf::from(OsString::from_wide(&buf));
    path.parent().map(PathBuf::from)
}

fn main() {
    let code = run();
    std::process::exit(code);
}

fn run() -> i32 {
    let Some(dir) = self_dir() else {
        eprintln!("OBSReplayKit: could not locate executable directory.");
        return 1;
    };
    let dll = dir.join("replaykit_helper.dll");
    let wide: Vec<u16> = dll.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if module.is_null() {
        eprintln!("OBSReplayKit: could not load {}.", dll.display());
        return 1;
    }
    let sym = unsafe { GetProcAddress(module, c"RunHelper".as_ptr().cast()) };
    let Some(proc) = sym else {
        eprintln!("OBSReplayKit: RunHelper entry point missing in replaykit_helper.dll.");
        return 1;
    };
    let run_helper: RunHelperFn = unsafe { std::mem::transmute(proc) };
    unsafe { run_helper(GetCommandLineW()) }
}
