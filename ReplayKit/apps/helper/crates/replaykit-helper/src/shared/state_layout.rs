// user-data state directory layout, legacy fallback resolution, and one-time migration
use crate::shared_values::{
    STATE_LAYOUT_CLIPS_INDEX_ERROR_FILE, STATE_LAYOUT_FOLDER, STATE_LAYOUT_HELPER_CONFIG_FILE,
    STATE_LAYOUT_HOTKEY_SIGNAL_FILE, STATE_LAYOUT_SHARE_COVER_CARD_FILE, STATE_OLD_PLACES,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Default, Debug)]
pub struct MigrationResult {
    pub moved: usize,
    pub removed: usize,
    pub left: usize,
}

fn is_regenerated(file: &str) -> bool {
    file.eq_ignore_ascii_case(STATE_LAYOUT_HOTKEY_SIGNAL_FILE)
        || file.eq_ignore_ascii_case(STATE_LAYOUT_HELPER_CONFIG_FILE)
        || file.eq_ignore_ascii_case(STATE_LAYOUT_CLIPS_INDEX_ERROR_FILE)
        || file.eq_ignore_ascii_case(STATE_LAYOUT_SHARE_COVER_CARD_FILE)
}

fn find_entry(file: &str) -> Option<(&'static str, &'static [&'static str])> {
    STATE_OLD_PLACES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(file))
        .copied()
}

pub fn folder_path(root: &Path) -> PathBuf {
    root.join(STATE_LAYOUT_FOLDER)
}

pub fn path_for(root: &Path, file: &str) -> PathBuf {
    if find_entry(file).is_none() {
        root.join(file)
    } else {
        root.join(STATE_LAYOUT_FOLDER).join(file)
    }
}

pub fn legacy_paths(root: &Path, file: &str) -> Vec<PathBuf> {
    let Some((_, olds)) = find_entry(file) else {
        return Vec::new();
    };
    olds.iter()
        .map(|old| {
            let clean = old.trim_end_matches('/');
            if clean.is_empty() {
                root.join(file)
            } else {
                root.join(clean.replace('/', "\\")).join(file)
            }
        })
        .collect()
}

pub fn resolve(root: &Path, file: &str) -> PathBuf {
    let current = path_for(root, file);
    if current.exists() {
        return current;
    }
    for old in legacy_paths(root, file) {
        if old.exists() {
            return old;
        }
    }
    current
}

pub fn all_paths(root: &Path, file: &str) -> Vec<PathBuf> {
    let mut v = vec![path_for(root, file)];
    v.extend(legacy_paths(root, file));
    v
}

fn try_move(from: &Path, to: &Path) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..6 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e.to_string();
                if to.exists() {
                    return Err("the new place was filled in the meantime".into());
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
    Err(last)
}

fn sweep_replace_leftovers(folder: &Path, log: &mut dyn FnMut(&str)) -> usize {
    let Ok(entries) = fs::read_dir(folder) else {
        return 0;
    };
    let mut removed = 0;
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let upper = name.to_ascii_uppercase();
        if !upper.contains("~RF") || !upper.ends_with(".TMP") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        if now.duration_since(mtime).unwrap_or_default() < Duration::from_secs(3600) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
            log(&format!("removed leftover {name}"));
        }
    }
    removed
}

pub fn run(root: &Path, mut log: impl FnMut(&str)) -> MigrationResult {
    let mut result = MigrationResult::default();
    if root.as_os_str().is_empty() || !root.exists() {
        return result;
    }
    let _ = fs::create_dir_all(folder_path(root));

    for &(file, olds) in STATE_OLD_PLACES {
        let current = folder_path(root).join(file);
        for &old_folder in olds {
            let clean = old_folder.trim_end_matches('/');
            let old = if clean.is_empty() {
                root.join(file)
            } else {
                root.join(clean.replace('/', "\\")).join(file)
            };
            let where_label = if clean.is_empty() {
                "the replaykit folder"
            } else {
                clean
            };
            if !old.exists() {
                continue;
            }
            if current.exists() {
                if is_regenerated(file) && fs::remove_file(&old).is_ok() {
                    result.removed += 1;
                    log(&format!("removed the old copy of {file} ({where_label})"));
                } else {
                    result.left += 1;
                    log(&format!(
                        "warn: {file} exists in the old and in the new place; the new one is used and the old one stays at {}",
                        old.display()
                    ));
                }
                continue;
            }
            match try_move(&old, &current) {
                Ok(()) => {
                    result.moved += 1;
                    log(&format!("moved {file} from {where_label} to {STATE_LAYOUT_FOLDER}"));
                }
                Err(failure) => {
                    result.left += 1;
                    log(&format!(
                        "warn: could not move {file} yet, the old copy keeps being used: {failure}"
                    ));
                }
            }
        }
    }

    let retired = root.join("scripts").join("helper").join("helper_startup_status.json");
    if retired.exists() && fs::remove_file(&retired).is_ok() {
        result.removed += 1;
    }
    result.removed += sweep_replace_leftovers(&root.join("scripts").join("helper"), &mut log);
    result.removed += sweep_replace_leftovers(root, &mut log);
    result.removed += sweep_replace_leftovers(&folder_path(root), &mut log);
    result
}
