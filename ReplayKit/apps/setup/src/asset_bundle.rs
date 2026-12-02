// unpacks the embedded assets.bundle.zip RCDATA resource into a private per-process temp folder and cleans it up on exit
use crate::setup_locale;
use crate::win32;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LoadResource, LockResource, SizeofResource,
};
use windows::core::PCWSTR;
use zip::ZipArchive;

const RT_RCDATA: PCWSTR = PCWSTR(10 as *const u16);

pub const RESOURCE_NAME: &str = "ASSETS_BUNDLE_ZIP";

struct State {
    extracted_path: Option<PathBuf>,
    last_error: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    extracted_path: None,
    last_error: None,
});

// returns the raw bytes of the embedded assets.bundle.zip Win32 RCDATA resource, or None in an unbundled debug build
pub fn resource_bytes() -> Option<&'static [u8]> {
    let wname = win32::wide(RESOURCE_NAME);
    unsafe {
        let hrsrc = FindResourceW(None, PCWSTR(wname.as_ptr()), RT_RCDATA);
        if hrsrc.is_invalid() {
            return None;
        }
        let size = SizeofResource(None, hrsrc) as usize;
        if size == 0 {
            return None;
        }
        let hglobal = LoadResource(None, hrsrc).ok()?;
        let ptr = LockResource(hglobal) as *const u8;
        if ptr.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(ptr, size))
    }
}

pub fn last_error() -> Option<String> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).last_error.clone()
}

pub fn try_extract() -> Option<PathBuf> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref p) = state.extracted_path {
        return Some(p.clone());
    }
    state.last_error = None;
    let bytes = resource_bytes()?;

    let mut destination: Option<PathBuf> = None;
    let res: Result<PathBuf, String> = (|| {
        // rebuilt releases can share a version. each process owns fresh files instead of trusting a reusable temp directory and completion marker.
        let dest = win32::create_temp_subdirectory("OBSReplayKit-bundle-").map_err(|e| e.to_string())?;
        destination = Some(dest.clone());
        let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let raw_name = entry.name().replace('\\', "/");
            let target = win32::full_path(&dest.join(&raw_name));
            if !win32::starts_with_dir(&target, &dest) {
                return Err(setup_locale::message("setup.bundledEntryIsOutsideTheUnpack", &[]));
            }
            if entry.is_dir() || raw_name.ends_with('/') {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = fs::File::create(&target).map_err(|e| e.to_string())?;
            io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        }
        Ok(dest)
    })();

    match res {
        Ok(dest) => {
            state.extracted_path = Some(dest.clone());
            Some(dest)
        }
        Err(msg) => {
            state.last_error = Some(format!("Unpacking the bundled ReplayKit files failed: {msg}"));
            if let Some(ref dest) = destination {
                delete_extracted(dest);
            }
            None
        }
    }
}

pub fn cleanup() {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = state.extracted_path.take() {
        delete_extracted(&path);
    }
}

fn delete_extracted(path: &Path) {
    let _ = fs::remove_dir_all(path);
}
