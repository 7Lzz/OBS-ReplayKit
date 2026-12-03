// zip helpers writing canonical forward-slash entries and hashing/extracting entries safely

use std::fs::{self, File};
use std::io::{self, BufWriter, Read};
use std::path::Path;

use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::layout::{collect_files_recursive, hex_lower, normalize_path, path_is_inside};

#[derive(Clone, Copy, Debug)]
pub enum ZipPreset {
    DeflateFast,
    DeflateBest,
    Zstd(i64),
}

fn is_precompressed(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    // PNGs are intentionally excluded: lightly-compressed asset PNGs (e.g. Bango Cat textures) still shrink significantly under Deflate/Zstd
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "zip" | "opus" | "mp3" | "webp" | "jpg" | "jpeg" | "woff2"
    )
}

fn options_for(path: &Path, preset: ZipPreset) -> SimpleFileOptions {
    if is_precompressed(path) {
        return SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    }
    match preset {
        ZipPreset::DeflateFast => {
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
        }
        ZipPreset::DeflateBest => SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9)),
        ZipPreset::Zstd(level) => SimpleFileOptions::default()
            .compression_method(CompressionMethod::Zstd)
            .compression_level(Some(level)),
    }
}

/// packs every file under src_dir into dest_zip using preset compression, storing pre-compressed media/archives verbatim
pub fn create_zip_with_preset(
    src_dir: &Path,
    dest_zip: &Path,
    preset: ZipPreset,
) -> Result<(), String> {
    if dest_zip.exists() {
        fs::remove_file(dest_zip)
            .map_err(|e| format!("Could not remove {}: {e}", dest_zip.display()))?;
    }
    if let Some(parent) = dest_zip.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let files = collect_files_recursive(src_dir)?;
    let base = normalize_path(src_dir);
    let file = File::create(dest_zip)
        .map_err(|e| format!("Could not create {}: {e}", dest_zip.display()))?;
    let mut writer = ZipWriter::new(BufWriter::new(file));
    for path in files {
        let rel = normalize_path(&path)
            .strip_prefix(&base)
            .map_err(|_| format!("File {} is outside {}", path.display(), base.display()))?
            .to_string_lossy()
            .replace('\\', "/");
        let options = options_for(&path, preset);
        writer
            .start_file(&rel, options)
            .map_err(|e| format!("Could not start zip entry {rel}: {e}"))?;
        let mut src = File::open(&path)
            .map_err(|e| format!("Could not open {}: {e}", path.display()))?;
        io::copy(&mut src, &mut writer)
            .map_err(|e| format!("Could not pack {rel}: {e}"))?;
    }
    writer
        .finish()
        .map_err(|e| format!("Could not finish {}: {e}", dest_zip.display()))?;
    Ok(())
}

pub fn extract_zip_to_dir(zip_path: &Path, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Could not create {}: {e}", dest_dir.display()))?;
    let file = File::open(zip_path)
        .map_err(|e| format!("Could not open {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Could not read zip {}: {e}", zip_path.display()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Could not read entry {i} of {}: {e}", zip_path.display()))?;
        let name = entry.name().replace('\\', "/");
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("Unsafe zip entry path in {}: {name}", zip_path.display()));
        };
        let target = dest_dir.join(rel);
        if !path_is_inside(dest_dir, &target) {
            return Err(format!("Zip entry escapes target: {name}"));
        }
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("Could not create {}: {e}", target.display()))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        let mut out = File::create(&target)
            .map_err(|e| format!("Could not create {}: {e}", target.display()))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| format!("Could not extract {name}: {e}"))?;
    }
    Ok(())
}

pub fn extract_single_entry(zip_path: &Path, entry_name: &str, dest_path: &Path) -> Result<(), String> {
    let want = entry_name.replace('\\', "/");
    let file = File::open(zip_path)
        .map_err(|e| format!("Could not open {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Could not read zip {}: {e}", zip_path.display()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Could not read entry {i}: {e}"))?;
        if entry.name().replace('\\', "/").eq_ignore_ascii_case(&want) {
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
            }
            let mut out = File::create(dest_path)
                .map_err(|e| format!("Could not create {}: {e}", dest_path.display()))?;
            io::copy(&mut entry, &mut out)
                .map_err(|e| format!("Could not extract {want}: {e}"))?;
            return Ok(());
        }
    }
    Err(format!("{} has no {entry_name}", zip_path.display()))
}

pub fn hash_zip_entry_upper(zip_path: &Path, entry_name: &str) -> Result<String, String> {
    let want = entry_name.replace('\\', "/");
    let file = File::open(zip_path)
        .map_err(|e| format!("Could not open {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Could not read zip {}: {e}", zip_path.display()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Could not read entry {i}: {e}"))?;
        if entry.name().replace('\\', "/").eq_ignore_ascii_case(&want) {
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 65536];
            loop {
                let n = entry
                    .read(&mut buf)
                    .map_err(|e| format!("Could not read {want}: {e}"))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            return Ok(hex_lower(&hasher.finalize()).to_ascii_uppercase());
        }
    }
    Err(format!("The official OBS archive has no {entry_name}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_pick_stored_for_precompressed_and_preset_otherwise() {
        assert_eq!(
            options_for(Path::new("a/b/art.WEBP"), ZipPreset::Zstd(19)),
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        );
        assert_eq!(
            options_for(Path::new("a/b/sound.opus"), ZipPreset::DeflateBest),
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        );
        assert_eq!(
            options_for(Path::new("a/b/plugin.zip"), ZipPreset::Zstd(3)),
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        );
        assert_eq!(
            options_for(Path::new("a/b/games.json"), ZipPreset::Zstd(19)),
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Zstd)
                .compression_level(Some(19))
        );
        assert_eq!(
            options_for(Path::new("a/b/plugin.dll"), ZipPreset::DeflateBest),
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(9))
        );
    }
}
