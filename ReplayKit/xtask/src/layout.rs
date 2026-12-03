// build directory layout and filesystem helpers shared by every xtask step; everything generated lands under the gitignored build\ directory beside ReplayKit\

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const RUST_TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[derive(Serialize, Deserialize)]
pub struct BuildStamp {
    pub inputs: String,
    pub outputs: String,
}

pub struct BuildLayout {
    pub kit_root: PathBuf,
    pub build_root: PathBuf,
    pub payload: PathBuf,
    pub plugins: PathBuf,
    pub cache: PathBuf,
    pub generated: PathBuf,
    pub native: PathBuf,
    pub obs_versions_manifest: PathBuf,
    pub obs_versions_cache: PathBuf,
}

impl BuildLayout {
    pub fn discover() -> Result<Self, String> {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let kit_root = normalize_path(
            manifest_dir
                .parent()
                .ok_or("xtask manifest dir has no ReplayKit parent")?,
        );
        let repo_root = normalize_path(
            kit_root
                .parent()
                .ok_or("ReplayKit dir has no repository root parent")?,
        );
        let build_root = repo_root.join("build");
        let payload = build_root.join("payload");
        let plugins = payload.join("plugins");
        let cache = build_root.join("cache");
        let generated = cache.join("generated");
        let dependencies = cache.join("dependencies");
        let native = cache.join("native");
        let obs_versions_manifest = kit_root.join("config").join("obs-versions.json");
        let obs_versions_cache = dependencies.join("obs-versions");
        Ok(Self {
            kit_root,
            build_root,
            payload,
            plugins,
            cache,
            generated,
            native,
            obs_versions_manifest,
            obs_versions_cache,
        })
    }
}

/// lexical full-path normalization without resolving symlinks so reparse points can still be detected
pub fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// refuses any junction or symlink along a build path
pub fn assert_build_path(path: &Path) -> Result<(), String> {
    let mut dir = normalize_path(path);
    loop {
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(format!(
                "Build paths cannot use junctions or symlinks: {}",
                dir.display()
            ));
        }
        match dir.parent() {
            Some(parent) if parent != dir && parent.parent().is_some() => {
                dir = parent.to_path_buf();
            }
            _ => break,
        }
    }
    Ok(())
}

/// deletes a directory only when it sits strictly inside work_dir and traverses no reparse points
pub fn remove_work_dir(work_dir: &Path, path: &Path) -> Result<(), String> {
    let root = format!(
        "{}\\",
        normalize_path(work_dir)
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    );
    let target = normalize_path(path);
    let target_lower = target
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    if !target_lower.starts_with(&root) {
        return Err(format!(
            "Build cleanup is outside the work directory: {}",
            target.display()
        ));
    }
    assert_build_path(&target)?;
    if target.exists() {
        fs::remove_dir_all(&target)
            .map_err(|e| format!("Could not remove {}: {e}", target.display()))?;
    }
    Ok(())
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

pub fn sha256_file_lower(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Could not open {} for hashing: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Could not read {} for hashing: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn sha256_file_upper(path: &Path) -> Result<String, String> {
    Ok(sha256_file_lower(path)?.to_ascii_uppercase())
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    meta.modified().ok()
}

/// true only when target exists and is at least as new as every input file
pub fn is_output_current(target: &Path, inputs: &[PathBuf]) -> bool {
    let Some(target_time) = file_mtime(target) else {
        return false;
    };
    for input in inputs {
        let Some(input_time) = file_mtime(input) else {
            return false;
        };
        if input_time > target_time {
            return false;
        }
    }
    true
}

pub fn copy_file_to_dir(src: &Path, dst_dir: &Path) -> Result<PathBuf, String> {
    let name = src
        .file_name()
        .ok_or_else(|| format!("Path has no file name: {}", src.display()))?;
    fs::create_dir_all(dst_dir)
        .map_err(|e| format!("Could not create {}: {e}", dst_dir.display()))?;
    let dst = dst_dir.join(name);
    fs::copy(src, &dst).map_err(|e| {
        format!(
            "Could not copy {} to {}: {e}",
            src.display(),
            dst.display()
        )
    })?;
    Ok(dst)
}

pub fn copy_file_creating_parents(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    fs::copy(src, dst).map_err(|e| {
        format!(
            "Could not copy {} to {}: {e}",
            src.display(),
            dst.display()
        )
    })?;
    Ok(())
}

/// writes utf-8 text without bom only when the destination does not already hold the exact same bytes
pub fn write_if_changed(path: &Path, text: &str) -> Result<bool, String> {
    assert_build_path(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    if let Ok(existing) = fs::read_to_string(path)
        && existing == text
    {
        return Ok(false);
    }
    fs::write(path, text.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    Ok(true)
}

pub fn collect_files_recursive(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    collect_files_inner(root, &mut out)
        .map_err(|e| format!("Could not walk {}: {e}", root.display()))?;
    out.sort();
    Ok(out)
}

fn collect_files_inner(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_files_inner(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

pub fn find_cargo() -> Result<PathBuf, String> {
    if let Some(cargo) = std::env::var_os("CARGO") {
        let p = PathBuf::from(cargo);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("cargo.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let candidate = PathBuf::from(profile)
            .join(".cargo")
            .join("bin")
            .join("cargo.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("Rust cargo executable not found. Install the Rust MSVC toolchain (rustup) and retry."
        .to_string())
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)))
}

pub fn fingerprint_files(paths: &[PathBuf]) -> Result<String, String> {
    let mut sorted = paths.to_vec();
    sorted.sort();
    let mut lines = Vec::with_capacity(sorted.len());
    for p in sorted {
        if !p.is_file() {
            lines.push(format!("missing:{}", p.display()));
        } else {
            let hash = sha256_file_upper(&p)?;
            lines.push(format!("{}\t{hash}", p.display()));
        }
    }
    Ok(lines.join("\n"))
}

pub fn rustflags_with_static_crt(extra: Option<&str>) -> String {
    let flags = match extra {
        Some(e) if !e.trim().is_empty() => format!("-C target-feature=+crt-static {e}"),
        _ => "-C target-feature=+crt-static".to_string(),
    };
    match std::env::var("RUSTFLAGS") {
        Ok(prev) if !prev.trim().is_empty() => format!("{prev} {flags}"),
        _ => flags,
    }
}

pub fn path_is_inside(root: &Path, candidate: &Path) -> bool {
    let root_norm = format!(
        "{}\\",
        normalize_path(root)
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    );
    let cand_norm = normalize_path(candidate)
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    cand_norm.starts_with(&root_norm)
}
