// safe extraction and SHA-256 verification of bundled plugin archives
use crate::error::SetupError;
use crate::setup_locale;
use crate::win32;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

struct PlannedFile {
    index: usize,
    relative: String,
    target: PathBuf,
}

fn collect_files(
    archive: &mut ZipArchive<File>,
    root: &Path,
    prefix: &str,
    include: Option<&dyn Fn(&str) -> bool>,
) -> Result<Vec<PlannedFile>, SetupError> {
    let dir = win32::full_path(root);
    let mut files = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let name = entry.name().replace('\\', "/");
        if !name.starts_with(prefix) || name.ends_with('/') {
            continue;
        }
        let relative = &name[prefix.len()..];
        if let Some(inc) = include
            && !inc(relative)
        {
            continue;
        }
        let parts: Vec<&str> = relative.split('/').collect();
        if parts.iter().any(|p| !win32::is_valid_filename_segment(p)) {
            return Err(setup_locale::error(
                "setup.anArchiveEntryIsOutsideItsFolder",
                &[("path", name.as_str())],
            ));
        }
        let mut target = dir.clone();
        for p in &parts {
            target.push(p);
        }
        target = win32::full_path(&target);
        if !win32::starts_with_dir(&target, &dir) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.bundledFileEscapesItsInstallDirectory",
                &[],
            )));
        }
        files.push(PlannedFile {
            index: i,
            relative: relative.to_string(),
            target,
        });
    }
    if files.is_empty() {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theBundledArchiveContainsNoInstallable",
            &[],
        )));
    }
    Ok(files)
}

type BytesNormalizer<'a> = &'a dyn Fn(&str, Vec<u8>) -> Vec<u8>;

fn expected_bytes(
    archive: &mut ZipArchive<File>,
    index: usize,
    relative: &str,
    normalize: Option<BytesNormalizer<'_>>,
) -> Result<Vec<u8>, SetupError> {
    let mut entry = archive.by_index(index)?;
    let mut buf = Vec::with_capacity(entry.size().min(16 * 1024 * 1024) as usize);
    entry.read_to_end(&mut buf)?;
    if let Some(norm) = normalize {
        Ok(norm(relative, buf))
    } else {
        Ok(buf)
    }
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

pub fn is_current(
    archive_path: &Path,
    root: &Path,
    prefix: &str,
    include: Option<&dyn Fn(&str) -> bool>,
    normalize: Option<BytesNormalizer<'_>>,
) -> bool {
    if !archive_path.is_file() {
        return false;
    }
    let Ok(f) = File::open(archive_path) else {
        return false;
    };
    let Ok(mut zip) = ZipArchive::new(f) else {
        return false;
    };
    let Ok(files) = collect_files(&mut zip, root, prefix, include) else {
        return false;
    };
    for file in files {
        if !file.target.is_file() {
            return false;
        }
        let Ok(exp) = expected_bytes(&mut zip, file.index, &file.relative, normalize) else {
            return false;
        };
        let Ok(inst) = sha256_file(&file.target) else {
            return false;
        };
        if sha256_bytes(&exp) != inst {
            return false;
        }
    }
    true
}

pub fn install(
    archive_path: &Path,
    root: &Path,
    mut log: Option<&mut dyn FnMut(&str)>,
    prefix: &str,
    include: Option<&dyn Fn(&str) -> bool>,
    normalize: Option<BytesNormalizer<'_>>,
) -> Result<bool, SetupError> {
    {
        let f = File::open(archive_path)?;
        let mut zip = ZipArchive::new(f)?;
        let files = collect_files(&mut zip, root, prefix, include)?;
        for file in files {
            if let Some(parent) = file.target.parent() {
                fs::create_dir_all(parent)?;
            }
            let temporary = PathBuf::from(format!(
                "{}.{}.tmp",
                file.target.display(),
                uuid::Uuid::new_v4().simple()
            ));
            let res: Result<(), SetupError> = (|| {
                let bytes = expected_bytes(&mut zip, file.index, &file.relative, normalize)?;
                let mut out = File::create_new(&temporary)?;
                out.write_all(&bytes)?;
                out.sync_all()?;
                drop(out);
                win32::move_file_replace(&temporary, &file.target)?;
                Ok(())
            })();
            if temporary.exists() {
                let _ = fs::remove_file(&temporary);
            }
            res?;
        }
    }
    if is_current(archive_path, root, prefix, include, normalize) {
        return Ok(true);
    }
    if let Some(ref mut l) = log {
        l("warn: installed files do not match the bundled archive.");
    }
    Ok(false)
}
