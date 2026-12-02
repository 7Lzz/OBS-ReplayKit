// reads config/obs-versions.json, fetches the obs binaries of a line's tested version (cached under build/cache/dependencies/obs-versions), assembles the plugin sdk (headers, qt6, import libs), and checks dll imports against obs exports

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use serde::Deserialize;
use zip::ZipArchive;

use crate::http;
use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, remove_work_dir, sha256_file_lower,
};
use crate::vs::{find_vs_build_tools, run_capture_stdout, run_streaming};

// the dlls of bin\64bit of a line's tested obs, which is all an import library or an import check needs
const OBS_IMPORT_DLLS: &[&str] = &["obs.dll", "obs-frontend-api.dll"];
const QT_MARKER_NAME: &str = ".replaykit-extracted";

#[derive(Debug, Clone, Deserialize)]
pub struct ObsVersionsManifest {
    pub lines: Vec<ObsLine>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ObsLine {
    pub tested: String,
    pub portable: ObsArchive,
    #[serde(rename = "pluginLayout")]
    pub plugin_layout: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ObsArchive {
    pub url: String,
    pub sha256: String,
}

pub struct ObsSdk {
    pub version: String,
    pub headers: PathBuf,
    pub qt: PathBuf,
    pub implibs: PathBuf,
}

pub fn read_obs_versions(layout: &BuildLayout) -> Result<ObsVersionsManifest, String> {
    let raw = fs::read_to_string(&layout.obs_versions_manifest).map_err(|e| {
        format!(
            "Could not read {}: {e}",
            layout.obs_versions_manifest.display()
        )
    })?;
    let manifest: ObsVersionsManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid obs-versions.json: {e}"))?;
    if manifest.lines.is_empty() {
        return Err("obs-versions.json lists no lines.".to_string());
    }
    let ver_re = Regex::new(r"^\d+\.\d+\.\d+$").unwrap();
    let url_re = Regex::new(
        r"^https://github\.com/obsproject/obs-studio/releases/download/[0-9A-Za-z.\-]+/[0-9A-Za-z.\-]+\.zip$",
    )
    .unwrap();
    let sha_re = Regex::new(r"^[0-9a-f]{64}$").unwrap();
    for line in &manifest.lines {
        if !ver_re.is_match(&line.tested) {
            return Err(format!(
                "obs-versions.json has a bad tested version: {}",
                line.tested
            ));
        }
        if !url_re.is_match(&line.portable.url) {
            return Err(format!(
                "obs-versions.json line {} has no official portable zip.",
                line.tested
            ));
        }
        if !sha_re.is_match(&line.portable.sha256) {
            return Err(format!(
                "obs-versions.json line {} has a bad portable sha256.",
                line.tested
            ));
        }
    }
    Ok(manifest)
}

/// the plugins are built against the oldest line, so they only import what every supported obs exports
pub fn get_build_line(layout: &BuildLayout) -> Result<ObsLine, String> {
    let manifest = read_obs_versions(layout)?;
    Ok(manifest.lines.into_iter().next().unwrap())
}

pub fn host_component_paths(line: &ObsLine) -> [String; 3] {
    let browser = if line.plugin_layout == "modern" {
        "core/obs-browser"
    } else {
        "obs-plugins/64bit"
    };
    [
        "bin/64bit/replaykit-host/obs64.exe".to_string(),
        format!("{browser}/obs-browser.dll"),
        format!("{browser}/obs-browser-role.dll"),
    ]
}

pub fn portable_zip_path(layout: &BuildLayout, line: &ObsLine) -> Result<PathBuf, String> {
    let file_name = line
        .portable
        .url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Invalid portable URL: {}", line.portable.url))?;
    Ok(layout.obs_versions_cache.join(file_name))
}

pub fn get_obs_binaries(layout: &BuildLayout, line: &ObsLine) -> Result<PathBuf, String> {
    assert_build_path(&layout.obs_versions_cache)?;
    let version = &line.tested;
    let dir = layout.obs_versions_cache.join(version).join("bin/64bit");
    let marker = layout
        .obs_versions_cache
        .join(version)
        .join(".replaykit-binaries");
    if marker.is_file()
        && fs::read_to_string(&marker)
            .map(|s| s.trim() == line.portable.sha256)
            .unwrap_or(false)
        && OBS_IMPORT_DLLS.iter().all(|name| dir.join(name).is_file())
    {
        return Ok(dir);
    }

    fs::create_dir_all(&layout.obs_versions_cache)
        .map_err(|e| format!("Could not create {}: {e}", layout.obs_versions_cache.display()))?;
    let zip_path = portable_zip_path(layout, line)?;
    let mut hash = if zip_path.is_file() {
        sha256_file_lower(&zip_path)?
    } else {
        String::new()
    };
    if hash != line.portable.sha256 {
        println!("downloading OBS {version} (about 200 MB, kept for later builds)...");
        http::download_to_file(&line.portable.url, &zip_path)?;
        hash = sha256_file_lower(&zip_path)?;
        if hash != line.portable.sha256 {
            let _ = fs::remove_file(&zip_path);
            return Err(format!(
                "The OBS {version} download does not match obs-versions.json (sha256 {hash})."
            ));
        }
    }

    fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    if marker.is_file() {
        let _ = fs::remove_file(&marker);
    }
    let dll_re = Regex::new(r"(?i)^bin/64bit/([^/]+\.dll)$").unwrap();
    let mut extracted = HashSet::new();
    let file = File::open(&zip_path)
        .map_err(|e| format!("Could not open {}: {e}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("Could not read {}: {e}", zip_path.display()))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Could not read entry {i}: {e}"))?;
        let full = entry.name().replace('\\', "/");
        let Some(cap) = dll_re.captures(&full) else {
            continue;
        };
        let leaf = cap[1].to_string();
        let target = dir.join(&leaf);
        let mut out = File::create(&target)
            .map_err(|e| format!("Could not create {}: {e}", target.display()))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| format!("Could not extract {full}: {e}"))?;
        extracted.insert(leaf.to_ascii_lowercase());
    }
    for &name in OBS_IMPORT_DLLS {
        if !extracted.contains(&name.to_ascii_lowercase()) {
            return Err(format!("The OBS {version} zip has no bin\\64bit\\{name}."));
        }
    }
    fs::write(&marker, format!("{hash}\r\n").as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", marker.display()))?;
    Ok(dir)
}

fn tree_file_count(dir: &Path) -> usize {
    collect_files_recursive(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_none_or(|n| n != QT_MARKER_NAME)
        })
        .count()
}

fn is_qt_sdk_valid(dir: &Path) -> bool {
    if !dir.join("lib/cmake/Qt6/Qt6Config.cmake").is_file() {
        return false;
    }
    let marker = dir.join(QT_MARKER_NAME);
    let Ok(raw) = fs::read_to_string(&marker) else {
        return false;
    };
    let Ok(expected) = raw.trim().parse::<usize>() else {
        return false;
    };
    tree_file_count(dir) >= expected
}

fn is_header_checkout_valid(dir: &Path) -> bool {
    if !dir.join("libobs/obs.h").is_file() || !dir.join(".git").exists() {
        return false;
    }
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    !text.lines().any(|line| {
        let bytes = line.as_bytes();
        bytes.len() >= 2 && (bytes[0] == b'D' || bytes[1] == b'D')
    })
}

pub fn new_import_lib(
    dll_path: &Path,
    dll_name: &str,
    out_dir: &Path,
    out_name: &str,
) -> Result<(), String> {
    let tools = find_vs_build_tools()?;
    let exports_text = run_capture_stdout(
        Command::new(tools.join("dumpbin.exe"))
            .arg("/exports")
            .arg(dll_path),
        &format!("Could not inspect exports: {}", dll_path.display()),
    )?;
    let header_re = Regex::new(r"^\s*ordinal\s+hint\s+RVA\s+name").unwrap();
    let row_re = Regex::new(r"^\s*\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]+\s+(\S+)").unwrap();
    let mut in_table = false;
    let mut names = Vec::new();
    for line in exports_text.lines() {
        if header_re.is_match(line) {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        if let Some(cap) = row_re.captures(line) {
            let sym = cap[1].split('=').next().unwrap_or("").trim();
            if !sym.is_empty() {
                names.push(sym.to_string());
            }
        }
    }
    if names.is_empty() {
        return Err(format!("no exports parsed for {}", dll_path.display()));
    }
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("Could not create {}: {e}", out_dir.display()))?;
    let def_path = out_dir.join(format!("{out_name}.def"));
    let mut def = format!("LIBRARY {dll_name}\r\nEXPORTS\r\n");
    for sym in &names {
        def.push_str("    ");
        def.push_str(sym);
        def.push_str("\r\n");
    }
    fs::write(&def_path, def.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", def_path.display()))?;
    let lib_out = out_dir.join(format!("{out_name}.lib"));
    let _ = run_capture_stdout(
        Command::new(tools.join("lib.exe"))
            .arg(format!("/def:{}", def_path.display()))
            .arg(format!("/out:{}", lib_out.display()))
            .arg("/machine:x64"),
        &format!("Could not generate import library: {out_name}"),
    )?;
    Ok(())
}

/// assembles the libobs/frontend headers, obs-deps qt6 package, and obs.lib/obs-frontend-api.lib for an obs line
pub fn get_obs_sdk(layout: &BuildLayout, line: &ObsLine, work_dir: &Path) -> Result<ObsSdk, String> {
    let version = &line.tested;
    fs::create_dir_all(work_dir)
        .map_err(|e| format!("Could not create {}: {e}", work_dir.display()))?;

    println!("reading CMakePresets.json for obs-studio tag {version}...");
    let b64_raw = run_capture_stdout(
        Command::new("gh").args([
            "api",
            &format!("repos/obsproject/obs-studio/contents/CMakePresets.json?ref={version}"),
            "--jq",
            ".content",
        ]),
        "Could not read OBS dependency metadata.",
    )?;
    let b64_clean: String = b64_raw.chars().filter(|c| !c.is_whitespace()).collect();
    let presets_bytes = BASE64
        .decode(b64_clean.as_bytes())
        .map_err(|e| format!("Could not decode CMakePresets.json base64: {e}"))?;
    let presets_val: serde_json::Value = serde_json::from_slice(&presets_bytes)
        .map_err(|e| format!("Invalid CMakePresets.json: {e}"))?;
    let deps_version = presets_val
        .get("configurePresets")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|p| p.get("name").and_then(|n| n.as_str()) == Some("dependencies"))
        })
        .and_then(|p| p.pointer("/vendor/obsproject.com~1obs-studio/dependencies/qt6/version"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            format!("could not find qt6 dependency version in CMakePresets.json for {version}")
        })?
        .to_string();
    println!("obs-deps tag for OBS {version}: {deps_version}");

    let headers = work_dir.join(format!("obs-src-{version}"));
    if !is_header_checkout_valid(&headers) {
        println!("checking out obs-studio {version} headers (libobs/, frontend/api/)...");
        remove_work_dir(work_dir, &headers)?;
        run_streaming(
            Command::new("git")
                .args([
                    "clone",
                    "--filter=blob:none",
                    "--no-checkout",
                    "--depth",
                    "1",
                    "--branch",
                    version,
                    "https://github.com/obsproject/obs-studio.git",
                ])
                .arg(&headers),
            "OBS header checkout failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&headers)
                .args(["sparse-checkout", "set", "--no-cone", "libobs", "frontend/api"]),
            "OBS sparse checkout failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&headers)
                .args(["checkout", version]),
            "OBS version checkout failed.",
        )?;
    }
    let obs_config = headers.join("libobs/obsconfig.h");
    if !obs_config.is_file() {
        fs::write(
            &obs_config,
            b"#pragma once\r\n#define OBS_RELEASE_CANDIDATE 0\r\n#define OBS_BETA 0\r\n",
        )
        .map_err(|e| format!("Could not write {}: {e}", obs_config.display()))?;
    }

    let qt = work_dir.join(format!("qt6-{deps_version}"));
    if !is_qt_sdk_valid(&qt) {
        println!("downloading obs-deps qt6 ({deps_version}, ~250MB)...");
        let qt_zip = work_dir.join("qt6.zip");
        let qt_url = format!(
            "https://github.com/obsproject/obs-deps/releases/download/{deps_version}/windows-deps-qt6-{deps_version}-x64.zip"
        );
        http::download_to_file(&qt_url, &qt_zip)?;
        remove_work_dir(work_dir, &qt)?;
        crate::zip_util::extract_zip_to_dir(&qt_zip, &qt)?;
        let _ = fs::remove_file(&qt_zip);
        let count = tree_file_count(&qt);
        fs::write(qt.join(QT_MARKER_NAME), format!("{count}\r\n").as_bytes())
            .map_err(|e| format!("Could not write Qt marker: {e}"))?;
    }

    let bin = get_obs_binaries(layout, line)?;
    let implibs = work_dir.join(format!("implibs-{version}"));
    fs::create_dir_all(&implibs)
        .map_err(|e| format!("Could not create {}: {e}", implibs.display()))?;
    println!("generating obs.lib / obs-frontend-api.lib from the OBS {version} dlls...");
    for &name in OBS_IMPORT_DLLS {
        let stem = Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap();
        new_import_lib(&bin.join(name), name, &implibs, stem)?;
    }

    Ok(ObsSdk {
        version: version.clone(),
        headers,
        qt,
        implibs,
    })
}

pub fn get_dll_exports(dumpbin: &Path, path: &Path) -> Result<HashSet<String>, String> {
    let text = run_capture_stdout(
        Command::new(dumpbin).arg("/exports").arg(path),
        &format!("Could not read the exports of {}", path.display()),
    )?;
    let header_re = Regex::new(r"^\s*ordinal\s+hint\s+RVA\s+name").unwrap();
    let row_re = Regex::new(r"^\s*\d+\s+[0-9A-Fa-f]+\s+(?:[0-9A-Fa-f]+\s+)?(\S+)").unwrap();
    let mut in_table = false;
    let mut names = HashSet::new();
    for line in text.lines() {
        if header_re.is_match(line) {
            in_table = true;
            continue;
        }
        if in_table && let Some(cap) = row_re.captures(line) {
            names.insert(cap[1].to_string());
        }
    }
    Ok(names)
}

/// what a dll imports from the obs binaries in obs_bin that they do not export, as dll!name
pub fn get_missing_imports(dll: &Path, obs_bin: &Path) -> Result<Vec<String>, String> {
    let dumpbin = find_vs_build_tools()?.join("dumpbin.exe");
    let text = run_capture_stdout(
        Command::new(&dumpbin).arg("/imports").arg(dll),
        &format!("Could not read the imports of {}", dll.display()),
    )?;
    let dll_re = Regex::new(r"^\s{4}(\S+\.dll)\s*$").unwrap();
    let sym_re = Regex::new(r"^\s+[0-9A-Fa-f]+\s+(\S+)\s*$").unwrap();
    let obs_prefix_re = Regex::new(r"^(?:obs|qt6|w32-pthreads)").unwrap();

    let mut imports: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(cap) = dll_re.captures(line) {
            let name = cap[1].to_ascii_lowercase();
            imports.entry(name.clone()).or_default();
            current = Some(name);
            continue;
        }
        if let Some(ref cur) = current
            && let Some(cap) = sym_re.captures(line)
        {
            imports.get_mut(cur).unwrap().push(cap[1].to_string());
        }
    }

    let mut missing = Vec::new();
    for (name, symbols) in imports {
        let target = obs_bin.join(&name);
        if !target.is_file() {
            if obs_prefix_re.is_match(&name) {
                missing.push(format!("{name} (not shipped)"));
            }
            continue;
        }
        let exports = get_dll_exports(&dumpbin, &target)?;
        for sym in symbols {
            if !exports.contains(&sym) {
                missing.push(format!("{name}!{sym}"));
            }
        }
    }
    Ok(missing)
}
