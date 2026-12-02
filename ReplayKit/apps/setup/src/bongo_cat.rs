// install the Bango Cat folder (modes, pictures, live2d models) that the bongo cat source of replaykit.dll draws, and take away the opengl bongobs-cat plugin older installs put next to it
use crate::config;
use crate::error::SetupError;
use crate::native_plugin;
use crate::obs;
use crate::setup_locale;
use crate::win32;
use replaykit_shared::values::{
    BUNDLE_BANGO_CAT_PLUGIN_DIR, BUNDLE_BANGO_CAT_ZIP_ROOT, OVERLAY_SCENE_BONGO_SOURCE_KIND,
    OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

const ZIP_ROOT: &str = BUNDLE_BANGO_CAT_ZIP_ROOT;

fn plugin_data() -> PathBuf {
    let mut p = config::programfiles_obs_dir().to_path_buf();
    for seg in BUNDLE_BANGO_CAT_PLUGIN_DIR.trim_end_matches('/').split('/') {
        p.push(seg);
    }
    p
}

fn legacy_plugin() -> Vec<PathBuf> {
    let obs_dir = config::programfiles_obs_dir();
    vec![
        obs_dir.join("obs-plugins").join("64bit").join("bongobs-cat.dll"),
        obs_dir
            .join("data")
            .join("obs-plugins")
            .join(OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND),
    ]
}

// the Bango Cat folder and the old opengl plugin, which an uninstall takes away
pub fn installed_paths() -> Vec<PathBuf> {
    let mut out = vec![plugin_data()];
    out.extend(legacy_plugin());
    out
}

fn is_safe_relative(parts: &[&str]) -> bool {
    !parts.is_empty() && parts.iter().all(|&p| !p.is_empty() && p != "." && p != "..")
}

fn target_path(rel_posix: &str) -> Result<PathBuf, SetupError> {
    let obs_dir = config::programfiles_obs_dir();
    let target_root = win32::full_path(obs_dir);
    let mut target = obs_dir.to_path_buf();
    for part in rel_posix.split('/') {
        target.push(part);
    }
    let target = win32::full_path(&target);
    if !win32::eq_path(&target, &target_root) && !win32::starts_with_dir(&target, &target_root) {
        return Err(setup_locale::error(
            "setup.anArchiveEntryIsOutsideItsFolder",
            &[("path", rel_posix)],
        ));
    }
    Ok(target)
}

fn sha256_reader<R: Read>(mut reader: R) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn matches_file(entry: &mut zip::read::ZipFile<'_, File>, path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != entry.size() {
        return false;
    }
    let Ok(bundled) = sha256_reader(entry) else {
        return false;
    };
    let Ok(installed_file) = File::open(path) else {
        return false;
    };
    let Ok(installed) = sha256_reader(installed_file) else {
        return false;
    };
    bundled == installed
}

pub fn is_bongo_cat_installed() -> bool {
    let Ok(zip_path) = config::bongo_cat_zip() else {
        return false;
    };
    if !plugin_data().is_dir() || !zip_path.is_file() {
        return false;
    }
    let Ok(file) = File::open(&zip_path) else {
        return false;
    };
    let Ok(mut zf) = ZipArchive::new(file) else {
        return false;
    };
    let mut checked_files = 0i32;
    for i in 0..zf.len() {
        let Ok(mut entry) = zf.by_index(i) else {
            return false;
        };
        let name = entry.name().replace('\\', "/");
        if !name.starts_with(ZIP_ROOT) || name.ends_with('/') {
            continue;
        }
        let rel_text = name[ZIP_ROOT.len()..].trim_matches('/');
        if rel_text.is_empty() {
            continue;
        }
        let parts: Vec<&str> = rel_text.split('/').collect();
        if !is_safe_relative(&parts) {
            return false;
        }
        let Ok(dest) = target_path(rel_text) else {
            return false;
        };
        if !matches_file(&mut entry, &dest) {
            return false;
        }
        checked_files += 1;
    }
    checked_files > 0
}

pub fn migrate_scene(scene: &mut Map<String, Value>) -> i32 {
    let mut changed = 0i32;
    let Some(Value::Array(sources)) = scene.get_mut("sources") else {
        return 0;
    };
    for item in sources.iter_mut() {
        let Some(source) = item.as_object_mut() else {
            continue;
        };
        let id = source.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let ver_id = source.get("versioned_id").and_then(|v| v.as_str()).unwrap_or("");
        if id != OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND
            && (id != OVERLAY_SCENE_BONGO_SOURCE_KIND || ver_id != OVERLAY_SCENE_LEGACY_BONGO_SOURCE_KIND)
        {
            continue;
        }
        source.insert("id".into(), Value::String(OVERLAY_SCENE_BONGO_SOURCE_KIND.into()));
        source.insert(
            "versioned_id".into(),
            Value::String(OVERLAY_SCENE_BONGO_SOURCE_KIND.into()),
        );
        changed += 1;
    }
    changed
}

fn migrate_scenes(log: &mut dyn FnMut(&str)) -> Result<(), SetupError> {
    let directory = config::obs_config().join("basic").join("scenes");
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        let mut val: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        let Some(scene) = val.as_object_mut() else {
            continue;
        };
        let changed = migrate_scene(scene);
        if changed == 0 {
            continue;
        }
        let staged = PathBuf::from(format!(
            "{}.{}.tmp",
            path.display(),
            uuid::Uuid::new_v4().simple()
        ));
        let backup = PathBuf::from(format!("{}.replaykit-bongo-backup", path.display()));
        let res: Result<(), SetupError> = (|| {
            let formatted = format!("{}\n", serde_json::to_string_pretty(&val)?);
            fs::write(&staged, formatted.as_bytes())?;
            let _ = fs::copy(&path, &backup);
            win32::move_file_replace(&staged, &path)?;
            Ok(())
        })();
        if staged.exists() {
            let _ = fs::remove_file(&staged);
        }
        res?;
        log(&format!(
            "migrated {changed} Bongo Cat source(s) to the ReplayKit renderer in {}",
            path.display()
        ));
    }
    Ok(())
}

fn finish_install(log: &mut dyn FnMut(&str)) -> bool {
    if !native_plugin::is_current(false) {
        log("warn: Bongo Cat needs the current ReplayKit plugin; the saved sources were left unchanged.");
        return false;
    }
    if let Err(e) = migrate_scenes(log) {
        log(&format!("warn: Bongo Cat scene migration failed: {e}"));
        return false;
    }
    remove_legacy_plugin(log);
    true
}

// the old plugin is only files; obs is closed while setup runs, and a file that cannot go is reported and left, since nothing loads its source any more
fn remove_legacy_plugin(log: &mut dyn FnMut(&str)) {
    for path in legacy_plugin() {
        if path.is_file() {
            match fs::remove_file(&path) {
                Ok(()) => log(&format!("removed the old Bongo Cat plugin file {}", path.display())),
                Err(e) => log(&format!(
                    "could not remove the old Bongo Cat plugin at {}: {e}",
                    path.display()
                )),
            }
        } else if path.is_dir() {
            match fs::remove_dir_all(&path) {
                Ok(()) => log(&format!("removed the old Bongo Cat plugin folder {}", path.display())),
                Err(e) => log(&format!(
                    "could not remove the old Bongo Cat plugin at {}: {e}",
                    path.display()
                )),
            }
        }
    }
}

// extract the Bango Cat folder of the archive into the obs install root.
pub fn install_bongo_cat(log: &mut dyn FnMut(&str)) -> bool {
    let data_dir = plugin_data();
    if is_bongo_cat_installed() {
        log(&format!("Bongo Cat files already installed at {}", data_dir.display()));
        return finish_install(log);
    }
    let obs_dir = config::programfiles_obs_dir();
    if !obs::core_installed_at(&obs_dir) {
        log(&format!(
            "OBS is not installed at {} (no bin\\64bit\\obs64.exe); skipping Bongo Cat",
            obs_dir.display()
        ));
        return false;
    }
    let Ok(zip_path) = config::bongo_cat_zip() else {
        return false;
    };
    if !zip_path.is_file() {
        log(&format!(
            "{} is not bundled in assets; skipping Bongo Cat",
            zip_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return false;
    }

    log(&format!(
        "extracting {} -> {}",
        zip_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        obs_dir.display()
    ));

    let extract_res: Result<(), SetupError> = (|| {
        let file = File::open(&zip_path)?;
        let mut zf = ZipArchive::new(file)?;
        for i in 0..zf.len() {
            let mut entry = zf.by_index(i)?;
            let orig_name = entry.name().to_string();
            let name = orig_name.replace('\\', "/");
            if !name.starts_with(ZIP_ROOT) {
                continue;
            }
            let rel_text = name[ZIP_ROOT.len()..].trim_matches('/');
            if rel_text.is_empty() {
                continue;
            }
            let parts: Vec<&str> = rel_text.split('/').collect();
            if !is_safe_relative(&parts) {
                return Err(setup_locale::error(
                    "setup.anArchiveEntryIsOutsideItsFolder",
                    &[("path", orig_name.as_str())],
                ));
            }
            let dest = target_path(rel_text)?;
            let is_dir = name.ends_with('/') && entry.size() == 0;
            if is_dir {
                fs::create_dir_all(&dest)?;
                continue;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut dst = File::create(&dest)?;
            io::copy(&mut entry, &mut dst)?;
        }
        Ok(())
    })();

    if let Err(e) = extract_res {
        log(&format!("Bongo Cat extraction failed: {e}"));
        return false;
    }

    if !is_bongo_cat_installed() {
        log(&format!(
            "warn: Bongo Cat files could not be verified after extraction at {}",
            data_dir.display()
        ));
        return false;
    }

    log(&format!("installed -> {}", data_dir.display()));
    finish_install(log)
}
