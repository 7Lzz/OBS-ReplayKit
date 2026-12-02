// install the win-capture-audio obs plugin -- powers the "Desktop Audio (excl. Discord)" source via windows 10+ per-process loopback. without it the scenes audio_capture source cant instantiate and obs has no desktop audio. gpl-2.0, from bozbez/win-capture-audio. the bundled zip is the replaykit build of Ayrton09s maintained fork, made by plugins/win-capture-audio from the vendored source and its patches; the 2022 release that older setups put in is replaced by it
use crate::config;
use crate::installer;
use crate::obs;
use replaykit_shared::values::BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

fn dll_path() -> PathBuf {
    let mut p = config::programfiles_obs_dir().to_path_buf();
    for seg in config::win_capture_audio_dll_rel().split('/') {
        p.push(seg);
    }
    p
}

// the dll, its symbols and its data folder in obs, which an uninstall takes away
pub fn installed_paths() -> Vec<PathBuf> {
    let dll = dll_path();
    let pdb = dll.with_extension("pdb");
    let mut data_dir = config::programfiles_obs_dir().to_path_buf();
    for seg in BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR
        .trim_end_matches('/')
        .split('/')
    {
        data_dir.push(seg);
    }
    vec![dll, pdb, data_dir]
}

// true iff the win-capture-audio dll is installed for obs.
fn is_installed() -> bool {
    dll_path().is_file()
}

// true when this build carries the plugin and there is an obs to install it into, so a missing or old dll is a problem and not just a machine that has no use for it
pub fn is_expected() -> bool {
    config::win_capture_audio_zip()
        .map(|p| p.is_file())
        .unwrap_or(false)
        && obs::core_installed_at(config::programfiles_obs_dir())
}

// the installed dll is byte for byte the one in the bundled zip
pub fn is_current() -> bool {
    if !is_installed() {
        return false;
    }
    let Ok(Some(bundled)) = bundled_dll_hash() else {
        return false;
    };
    let Ok(installed) = installed_dll_hash() else {
        return false;
    };
    installed.eq_ignore_ascii_case(&bundled)
}

fn hash_of<R: Read>(mut reader: R) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

// the sha256 of the dll inside the bundled zip, None when the zip has none
fn bundled_dll_hash() -> Result<Option<String>, String> {
    let zip_path = config::win_capture_audio_zip().map_err(|e| e.to_string())?;
    let file = File::open(&zip_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
    let rel = config::win_capture_audio_dll_rel();
    let found_idx = (0..archive.len()).find(|&i| {
        archive
            .by_index(i)
            .map(|e| e.name().replace('\\', "/").eq_ignore_ascii_case(&rel))
            .unwrap_or(false)
    });
    let Some(idx) = found_idx else {
        return Ok(None);
    };
    let Ok(entry) = archive.by_index(idx) else {
        return Ok(None);
    };
    hash_of(entry).map(Some).map_err(|e| e.to_string())
}

fn installed_dll_hash() -> io::Result<String> {
    let file = File::open(dll_path())?;
    hash_of(file)
}

fn extract_zip_overwrite(zip_path: &Path, target_dir: &Path) -> io::Result<()> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let dest = target_dir.join(enclosed);
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&dest)?;
            io::copy(&mut entry, &mut out)?;
        }
    }
    Ok(())
}

// extract the bundled plugin into the obs install. idempotent: the bundled dll is put in when none is installed or when the installed one is not the bundled one, and left alone when it is. assumes obs is closed like the other plugin installs
pub fn install_win_capture_audio(log: &mut dyn FnMut(&str)) -> bool {
    let Ok(zip_path) = config::win_capture_audio_zip() else {
        return false;
    };
    if !zip_path.is_file() {
        log(&format!(
            "(no {} bundled, skipping)",
            zip_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return false;
    }

    let obs_dir = config::programfiles_obs_dir();
    if !obs::core_installed_at(obs_dir) {
        log(&format!(
            "OBS not installed at {} (no bin\\64bit\\obs64.exe) - install OBS first, then re-run",
            obs_dir.display()
        ));
        return false;
    }

    let bundled = match bundled_dll_hash() {
        Ok(Some(h)) => h,
        Ok(None) => {
            log(&format!(
                "the bundled plugin zip has no {}",
                config::win_capture_audio_dll_rel()
            ));
            return false;
        }
        Err(e) => {
            log(&format!("failed to read the bundled plugin: {e}"));
            return false;
        }
    };

    if is_installed() {
        let installed = match installed_dll_hash() {
            Ok(h) => Some(h),
            Err(e) => {
                log(&format!("warn: could not read the installed plugin: {e}"));
                None
            }
        };
        if installed
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(&bundled))
        {
            log("win-capture-audio plugin already installed");
            return true;
        }
        log("replacing the installed win-capture-audio plugin with the bundled build");
    }

    log(&format!(
        "extracting {} -> {}",
        zip_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        obs_dir.display()
    ));

    // a virus scanner or the indexer can hold a freshly closed dll for a moment, so the extraction is tried again for a while before it counts as failed
    match installer::write_with_retry(|| extract_zip_overwrite(&zip_path, &obs_dir)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            log(&format!(
                "permission denied writing to {}: {e}",
                obs_dir.display()
            ));
            return false;
        }
        Err(e) => {
            log(&format!("failed to extract plugin: {e}"));
            return false;
        }
    }

    let dll = dll_path();
    if !is_installed() {
        log(&format!(
            "warn: plugin DLL not found after extraction at expected path {}",
            dll.display()
        ));
        return false;
    }
    if !is_current() {
        log("warn: the installed win-capture-audio plugin is not the bundled one after extraction");
        return false;
    }

    log(&format!("installed -> {}", dll.display()));
    log("    obs loads it on its next launch");
    true
}
