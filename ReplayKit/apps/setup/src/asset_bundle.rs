// unpacks the embedded assets.bundle.zip RCDATA resource into a private per-process temp folder and cleans it up on exit
use crate::setup_locale;
use crate::win32;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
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

pub fn extract_archive_bytes(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let raw_name = entry.name().replace('\\', "/");
        let target = win32::full_path(&dest.join(&raw_name));
        if !win32::starts_with_dir(&target, dest) {
            return Err(setup_locale::message("setup.bundledEntryIsOutsideTheUnpack", &[]));
        }
        if entry.is_dir() || raw_name.ends_with('/') {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let out = fs::File::create(&target).map_err(|e| e.to_string())?;
        let mut writer = BufWriter::with_capacity(64 * 1024, out);
        io::copy(&mut entry, &mut writer).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

// single-parse indexed view over a zip archive's central directory for O(1) case-insensitive lookups
pub(crate) struct ZipIndex<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    by_lower: HashMap<String, String>,
    names: Vec<String>,
}

impl<'a> ZipIndex<'a> {
    pub(crate) fn open(bytes: &'a [u8]) -> Result<Self, String> {
        let archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let mut by_lower = HashMap::with_capacity(archive.len());
        let mut names = Vec::with_capacity(archive.len());
        for raw_name in archive.file_names() {
            let normalized = raw_name.replace('\\', "/");
            by_lower.insert(normalized.to_ascii_lowercase(), raw_name.to_string());
            names.push(normalized);
        }
        Ok(Self {
            archive,
            by_lower,
            names,
        })
    }

    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    pub(crate) fn read_entry(&mut self, entry_path: &str) -> Option<Vec<u8>> {
        let key = entry_path.replace('\\', "/").to_ascii_lowercase();
        let orig_name = self.by_lower.get(&key)?;
        let mut entry = self.archive.by_name(orig_name).ok()?;
        let mut buf = Vec::with_capacity(entry.size().min(4 * 1024 * 1024) as usize);
        entry.read_to_end(&mut buf).ok()?;
        Some(buf)
    }

    pub(crate) fn read_entry_string(
        &mut self,
        entry_path: &str,
        max_bytes: u64,
    ) -> Result<Option<String>, String> {
        let key = entry_path.replace('\\', "/").to_ascii_lowercase();
        let Some(orig_name) = self.by_lower.get(&key) else {
            return Ok(None);
        };
        let Ok(mut entry) = self.archive.by_name(orig_name) else {
            return Ok(None);
        };
        if entry.size() > max_bytes {
            return Ok(None);
        }
        let mut raw = String::with_capacity(entry.size().min(max_bytes) as usize);
        entry.read_to_string(&mut raw).map_err(|e| e.to_string())?;
        Ok(Some(raw))
    }
}

static BUNDLE_INDEX: OnceLock<Option<Mutex<ZipIndex<'static>>>> = OnceLock::new();

pub(crate) fn with_bundle_index<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut ZipIndex<'static>) -> R,
{
    let lock = BUNDLE_INDEX
        .get_or_init(|| {
            let bytes = resource_bytes()?;
            ZipIndex::open(bytes).ok().map(Mutex::new)
        })
        .as_ref()?;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut guard))
}

pub(crate) fn read_bundled_entry(entry_path: &str) -> Option<Vec<u8>> {
    with_bundle_index(|idx| idx.read_entry(entry_path)).flatten()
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
        extract_archive_bytes(bytes, &dest)?;
        Ok(dest)
    })();

    match res {
        Ok(dest) => {
            state.extracted_path = Some(dest.clone());
            Some(dest)
        }
        Err(msg) => {
            state.last_error = Some(setup_locale::message(
                "setup.unpackingBundledFilesFailed",
                &[("error", &msg)],
            ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[test]
    fn extracts_zstd_deflate_and_stored_entries() {
        let mut raw = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut raw);
            let payload = "OBS ReplayKit bundle payload ".repeat(64);
            writer
                .start_file(
                    "zstd.txt",
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Zstd)
                        .compression_level(Some(19)),
                )
                .unwrap();
            writer.write_all(payload.as_bytes()).unwrap();
            writer
                .start_file(
                    "deflate.txt",
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated)
                        .compression_level(Some(9)),
                )
                .unwrap();
            writer.write_all(b"deflated entry").unwrap();
            writer
                .start_file(
                    "sub/stored.png",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(&[1u8, 2, 3, 4]).unwrap();
            writer.finish().unwrap();
        }
        let dest = win32::create_temp_subdirectory("OBSReplayKit-zip-test-").unwrap();
        let res = extract_archive_bytes(raw.get_ref(), &dest);
        let zstd_out = fs::read_to_string(dest.join("zstd.txt"));
        let def_out = fs::read_to_string(dest.join("deflate.txt"));
        let sto_out = fs::read(dest.join("sub/stored.png"));
        delete_extracted(&dest);
        res.unwrap();
        assert_eq!(zstd_out.unwrap(), "OBS ReplayKit bundle payload ".repeat(64));
        assert_eq!(def_out.unwrap(), "deflated entry");
        assert_eq!(sto_out.unwrap(), vec![1u8, 2, 3, 4]);
    }

    #[test]
    fn extract_archive_rejects_path_traversal_and_buffers_large_entries() {
        // reject traversal entry
        let mut traversal = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut traversal);
            writer
                .start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"evil").unwrap();
            writer.finish().unwrap();
        }
        let dest = win32::create_temp_subdirectory("OBSReplayKit-zip-trav-").unwrap();
        let err = extract_archive_bytes(traversal.get_ref(), &dest).unwrap_err();
        assert!(!err.is_empty());
        assert!(!dest.parent().unwrap().join("escape.txt").exists());
        delete_extracted(&dest);

        // verify >64 KiB buffered extraction integrity
        let big_payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut big_zip = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut big_zip);
            writer
                .start_file(
                    "dir/big.bin",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(&big_payload).unwrap();
            writer.finish().unwrap();
        }
        let dest2 = win32::create_temp_subdirectory("OBSReplayKit-zip-buf-").unwrap();
        extract_archive_bytes(big_zip.get_ref(), &dest2).unwrap();
        let got = fs::read(dest2.join("dir/big.bin")).unwrap();
        delete_extracted(&dest2);
        assert_eq!(got, big_payload);
    }
}
