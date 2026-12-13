// builds win-capture-audio from the pinned upstream tree and replaykit patches against the obs 28.0.0 headers; verifies sources, dll imports, and strings, then stages the plugin files

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use serde_json::json;

use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, copy_file_creating_parents,
    is_output_current, normalize_path, path_is_inside, remove_work_dir, sha256_bytes,
    sha256_file_lower,
};
use crate::obs_versions::{get_build_line, get_obs_binaries};
use crate::vs::{
    apply_vs_env, find_vs_build_tools, find_vs_ninja, find_vs_vcvars, run_capture_stdout,
    run_streaming,
};

const UPSTREAM_COMMIT: &str = "d11b381d41333964735a57d60bda54747f2232d9";
const OBS_TAG: &str = "28.0.0";
const OBS_COMMIT: &str = "09da3ac4397ee9b1431c9c97cd2c71484b240382";
const WIL_COMMIT: &str = "f02a61c68590c22de2efeeaf881032419f6fef54";
const REPO_URL: &str = "https://github.com/7Lzz/OBS-ReplayKit";

const ALLOWED_IMPORTS: &[&str] = &[
    "obs.dll",
    "kernel32.dll",
    "user32.dll",
    "ole32.dll",
    "oleaut32.dll",
    "advapi32.dll",
    "mmdevapi.dll",
    "ksuser.dll",
    "avrt.dll",
    "psapi.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "msvcp140.dll",
    "ntdll.dll",
];

fn compute_sdk_stamp(obs_line: &str, obs_sha256: &str, len: u64, mtime: u64) -> String {
    format!("{OBS_COMMIT}|{obs_line}|{obs_sha256}|{len}|{mtime}")
}

fn verify_hash_manifest(root: &Path, manifest_path: &Path, what: &str) -> Result<usize, String> {
    let raw = fs::read_to_string(manifest_path)
        .map_err(|e| format!("Could not read {}: {e}", manifest_path.display()))?;
    let line_re = Regex::new(r"^([0-9a-f]{64})  (.+)$").expect("valid manifest regex");
    let mut expected = BTreeMap::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(cap) = line_re.captures(line) {
            expected.insert(cap[2].to_string(), cap[1].to_string());
        } else if !line.trim().is_empty() {
            return Err(format!("unreadable line in {}: {line}", manifest_path.display()));
        }
    }

    let root_norm = normalize_path(root);
    let mut seen = BTreeSet::new();
    for file in collect_files_recursive(root)? {
        let rel = normalize_path(&file)
            .strip_prefix(&root_norm)
            .map_err(|_| format!("File outside root: {}", file.display()))?
            .to_string_lossy()
            .replace('\\', "/");
        let Some(want) = expected.get(&rel) else {
            return Err(format!("{what} holds a file that is not in its manifest: {rel}"));
        };
        let hash = sha256_file_lower(&file)?;
        if &hash != want {
            return Err(format!("{what} was changed: {rel}"));
        }
        seen.insert(rel);
    }
    for rel in expected.keys() {
        if !seen.contains(rel) {
            return Err(format!("{what} is missing a file of its manifest: {rel}"));
        }
    }
    Ok(expected.len())
}

fn is_pinned_checkout(dir: &Path, commit: &str) -> bool {
    if !dir.join(".git").exists() {
        return false;
    }
    let Ok(head) = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
    else {
        return false;
    };
    if !head.status.success() || String::from_utf8_lossy(&head.stdout).trim() != commit {
        return false;
    }
    let Ok(status) = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain"])
        .output()
    else {
        return false;
    };
    status.status.success() && String::from_utf8_lossy(&status.stdout).trim().is_empty()
}

fn copy_headers(src_dir: &Path, dst_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_dir)
        .map_err(|e| format!("Could not create {}: {e}", dst_dir.display()))?;
    for entry in fs::read_dir(src_dir)
        .map_err(|e| format!("Could not read {}: {e}", src_dir.display()))?
    {
        let entry = entry.map_err(|e| format!("Could not read {}: {e}", src_dir.display()))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("h"))
        {
            copy_file_creating_parents(&path, &dst_dir.join(entry.file_name()))?;
        }
    }
    Ok(())
}

// the work dir sits inside the replaykit repo, where git apply reads the paths of a git-style patch from the repo root and skips them with exit 0 -- the ceiling keeps git from finding that repo, and a skip that still happens fails the build
fn git_apply(src_dir: &Path, ceiling: &Path, patch: &Path, check: bool) -> Result<(), String> {
    let name = patch
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| patch.display().to_string());
    let what = if check {
        "patch does not apply"
    } else {
        "patch failed"
    };
    let mut cmd = Command::new("git");
    cmd.current_dir(src_dir)
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .arg("apply");
    if check {
        cmd.arg("--check");
    }
    let out = cmd
        .args(["--verbose", "--whitespace=nowarn"])
        .arg(patch)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {name} ({e})"))?;
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(format!("{what}: {name}: {}", report.trim()));
    }
    if let Some(line) = report.lines().find(|l| l.starts_with("Skipped patch")) {
        return Err(format!("{what}: {name}: {line}"));
    }
    Ok(())
}

pub fn run(
    layout: &BuildLayout,
    work_dir_override: Option<&Path>,
    out_dir_override: Option<&Path>,
    pristine: bool,
    force: bool,
) -> Result<(), String> {
    let wca_root = layout.kit_root.join("plugins/win-capture-audio");
    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.native.join("win-capture-audio"));
    assert_build_path(&work_dir)?;

    let out_dir = normalize_path(
        &out_dir_override.map(PathBuf::from).unwrap_or_else(|| {
            if pristine {
                work_dir.join("win-capture-audio.pristine")
            } else {
                layout.plugins.join("win-capture-audio")
            }
        }),
    );
    assert_build_path(&out_dir)?;
    let out_dll = out_dir.join("win-capture-audio.dll");
    let upstream_dir = wca_root.join("upstream");
    let patch_dir = wca_root.join("patches");

    let mut inputs = collect_files_recursive(&upstream_dir)?;
    inputs.extend(collect_files_recursive(&patch_dir)?);
    inputs.push(wca_root.join("MANIFEST.sha256"));
    inputs.push(wca_root.join("PATCHES.sha256"));
    inputs.push(layout.obs_versions_manifest.clone());

    if !force && is_output_current(&out_dll, &inputs) {
        println!("Current: {}", out_dir.display());
        return Ok(());
    }

    let upstream_count = verify_hash_manifest(
        &upstream_dir,
        &wca_root.join("MANIFEST.sha256"),
        "the vendored upstream source",
    )?;
    let patch_count = verify_hash_manifest(
        &patch_dir,
        &wca_root.join("PATCHES.sha256"),
        "the patch set",
    )?;
    println!(
        "vendored upstream source verified: {upstream_count} files of commit {UPSTREAM_COMMIT}; patches verified: {patch_count}"
    );

    let msvc_bin = find_vs_build_tools()?;
    let dumpbin = msvc_bin.join("dumpbin.exe");
    let lib_exe = msvc_bin.join("lib.exe");
    let vs_ninja = find_vs_ninja()?;
    let vs_vcvars = find_vs_vcvars()?;
    for tool in [&dumpbin, &lib_exe, &vs_ninja, &vs_vcvars] {
        if !tool.is_file() {
            return Err(format!("build tool not found: {}", tool.display()));
        }
    }
    let obs_line = get_build_line(layout)?;
    let obs_bin_dir = get_obs_binaries(layout, &obs_line)?;
    let obs_dll = obs_bin_dir.join("obs.dll");
    if !obs_dll.is_file() {
        return Err(format!(
            "obs.dll not found in pinned OBS {} binaries ({})",
            obs_line.tested,
            obs_dll.display()
        ));
    }

    fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create {}: {e}", work_dir.display()))?;

    let obs_src_dir = work_dir.join("wca-obs-src");
    if !is_pinned_checkout(&obs_src_dir, OBS_COMMIT) {
        println!("checking out the libobs headers of obs-studio {OBS_TAG}...");
        remove_work_dir(&work_dir, &obs_src_dir)?;
        run_streaming(
            Command::new("git")
                .args([
                    "clone",
                    "-q",
                    "--filter=blob:none",
                    "--no-checkout",
                    "--depth",
                    "1",
                    "--branch",
                    OBS_TAG,
                    "https://github.com/obsproject/obs-studio.git",
                ])
                .arg(&obs_src_dir),
            "OBS header checkout failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&obs_src_dir)
                .args(["config", "core.autocrlf", "false"]),
            "git config failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&obs_src_dir)
                .args(["sparse-checkout", "set", "--no-cone", "libobs"]),
            "OBS sparse checkout failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&obs_src_dir)
                .args(["checkout", "-q", OBS_TAG]),
            "OBS version checkout failed.",
        )?;
        if !is_pinned_checkout(&obs_src_dir, OBS_COMMIT) {
            return Err(format!(
                "obs-studio {OBS_TAG} is not the commit this build is pinned to ({OBS_COMMIT})."
            ));
        }
    }

    let wil_dir = work_dir.join("wca-wil");
    if !is_pinned_checkout(&wil_dir, WIL_COMMIT) {
        println!("fetching microsoft/wil at {WIL_COMMIT}...");
        remove_work_dir(&work_dir, &wil_dir)?;
        fs::create_dir_all(&wil_dir)
            .map_err(|e| format!("Could not create {}: {e}", wil_dir.display()))?;
        run_streaming(
            Command::new("git").arg("-C").arg(&wil_dir).args(["init", "-q"]),
            "wil git init failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&wil_dir)
                .args(["remote", "add", "origin", "https://github.com/microsoft/wil.git"]),
            "wil remote add failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&wil_dir)
                .args(["config", "core.autocrlf", "false"]),
            "wil git config failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&wil_dir)
                .args([
                    "-c",
                    "transfer.fsckObjects=true",
                    "fetch",
                    "-q",
                    "--depth",
                    "1",
                    "origin",
                    WIL_COMMIT,
                ]),
            "wil fetch failed.",
        )?;
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(&wil_dir)
                .args(["checkout", "-q", "--detach", "FETCH_HEAD"]),
            "wil checkout failed.",
        )?;
        if !is_pinned_checkout(&wil_dir, WIL_COMMIT) {
            return Err(format!(
                "wil is not the commit this build is pinned to ({WIL_COMMIT})."
            ));
        }
    }

    // the libobs sdk the sources expect: obs 28 headers, obsconfig.h, and obs.dll exports as an import library
    let sdk_dir = work_dir.join("wca-sdk");
    let obs_meta = fs::metadata(&obs_dll)
        .map_err(|e| format!("Could not stat {}: {e}", obs_dll.display()))?;
    let sdk_stamp = compute_sdk_stamp(
        &obs_line.tested,
        &obs_line.portable.sha256,
        obs_meta.len(),
        obs_meta.last_write_time(),
    );
    let stamp_file = sdk_dir.join("sdk-stamp.txt");
    let sdk_current = !force
        && stamp_file.is_file()
        && fs::read_to_string(&stamp_file)
            .map(|s| s.trim() == sdk_stamp)
            .unwrap_or(false);
    if !sdk_current {
        println!("assembling the libobs sdk...");
        remove_work_dir(&work_dir, &sdk_dir)?;
        let include_dir = sdk_dir.join("include");
        let lib_dir = sdk_dir.join("lib");
        let cmake_dir = sdk_dir.join("lib/cmake/libobs");
        fs::create_dir_all(&cmake_dir)
            .map_err(|e| format!("Could not create {}: {e}", cmake_dir.display()))?;

        let libobs_src = obs_src_dir.join("libobs");
        copy_headers(&libobs_src, &include_dir)?;
        for sub in ["util", "media-io", "graphics", "callback"] {
            copy_headers(&libobs_src.join(sub), &include_dir.join(sub))?;
        }
        fs::write(
            include_dir.join("obsconfig.h"),
            b"#pragma once\r\n\r\n#define OBS_DATA_PATH \"../../data\"\r\n#define OBS_PLUGIN_PATH \"../../obs-plugins/64bit\"\r\n#define OBS_PLUGIN_DESTINATION \"obs-plugins/64bit\"\r\n\r\n#define OBS_RELEASE_CANDIDATE 0\r\n#define OBS_BETA 0\r\n",
        )
        .map_err(|e| format!("Could not write obsconfig.h: {e}"))?;

        let exports = run_capture_stdout(
            Command::new(&dumpbin).arg("/EXPORTS").arg(&obs_dll),
            &format!("Could not inspect exports: {}", obs_dll.display()),
        )?;
        let exp_re = Regex::new(r"^\s+\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]{8}\s+(\S+)")
            .expect("valid dumpbin export regex");
        let mut names = BTreeSet::new();
        for line in exports.lines() {
            if let Some(cap) = exp_re.captures(line) {
                names.insert(cap[1].to_string());
            }
        }
        if names.len() < 100 {
            return Err(format!("Only {} exports found in obs.dll.", names.len()));
        }
        let def_path = lib_dir.join("obs.def");
        let mut def = String::from("LIBRARY obs.dll\r\nEXPORTS\r\n");
        for n in &names {
            def.push_str(n);
            def.push_str("\r\n");
        }
        fs::write(&def_path, def.as_bytes())
            .map_err(|e| format!("Could not write obs.def: {e}"))?;
        let lib_path = lib_dir.join("obs.lib");
        let _ = run_capture_stdout(
            Command::new(&lib_exe)
                .arg("/nologo")
                .arg(format!("/def:{}", def_path.display()))
                .arg("/machine:x64")
                .arg(format!("/out:{}", lib_path.display())),
            "lib.exe failed to produce obs.lib",
        )?;

        let sdk_slash = sdk_dir.to_string_lossy().replace('\\', "/");
        let cmake_cfg = format!(
            "add_library(OBS::libobs SHARED IMPORTED)\r\n\
set_target_properties(OBS::libobs PROPERTIES\r\n\
    IMPORTED_IMPLIB \"{sdk_slash}/lib/obs.lib\"\r\n\
    IMPORTED_LOCATION \"{sdk_slash}/lib/obs.lib\"\r\n\
    INTERFACE_INCLUDE_DIRECTORIES \"{sdk_slash}/include\"\r\n\
    INTERFACE_COMPILE_DEFINITIONS \"HAVE_OBSCONFIG_H\")\r\n"
        );
        fs::write(cmake_dir.join("libobsConfig.cmake"), cmake_cfg.as_bytes())
            .map_err(|e| format!("Could not write libobsConfig.cmake: {e}"))?;
        fs::write(&stamp_file, format!("{sdk_stamp}\r\n").as_bytes())
            .map_err(|e| format!("Could not write sdk-stamp.txt: {e}"))?;
    }

    let variant = if pristine { "pristine" } else { "replaykit" };
    let variant_root = work_dir.join(format!("wca-build-{variant}"));
    let src_dir = variant_root.join("src");
    let build_dir = variant_root.join("out");
    remove_work_dir(&work_dir, &variant_root)?;
    let upstream_norm = normalize_path(&upstream_dir);
    for file in collect_files_recursive(&upstream_dir)? {
        let rel = normalize_path(&file)
            .strip_prefix(&upstream_norm)
            .map_err(|_| format!("File outside upstream dir: {}", file.display()))?
            .to_path_buf();
        copy_file_creating_parents(&file, &src_dir.join(rel))?;
    }
    if !pristine {
        let mut patches: Vec<PathBuf> = fs::read_dir(&patch_dir)
            .map_err(|e| format!("Could not read {}: {e}", patch_dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("patch"))
            })
            .collect();
        patches.sort();
        for patch in patches {
            git_apply(&src_dir, &variant_root, &patch, true)?;
            git_apply(&src_dir, &variant_root, &patch, false)?;
            let patch_name = patch
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| patch.display().to_string());
            println!("applied {patch_name}");
        }
    }

    let mut cfg = Command::new("cmake");
    apply_vs_env(&mut cfg)?;
    cfg.args([
        "-G",
        "Ninja",
        "-S",
        &src_dir.to_string_lossy(),
        "-B",
        &build_dir.to_string_lossy(),
        "-DCMAKE_BUILD_TYPE=RelWithDebInfo",
        &format!("-DCMAKE_PREFIX_PATH={}", sdk_dir.display()),
        &format!("-DWIL_INCLUDE_DIR={}", wil_dir.join("include").display()),
        "-DCMAKE_CXX_FLAGS_RELWITHDEBINFO=/Zi /O2 /Ob1 /DNDEBUG /Brepro",
        "-DCMAKE_MODULE_LINKER_FLAGS_RELWITHDEBINFO=/DEBUG /INCREMENTAL:NO /Brepro /OPT:REF /OPT:ICF",
    ]);
    run_streaming(&mut cfg, "cmake configure failed")?;

    let mut build = Command::new("cmake");
    apply_vs_env(&mut build)?;
    build.arg("--build").arg(&build_dir);
    run_streaming(&mut build, "build failed")?;

    let dll = build_dir.join("win-capture-audio.dll");
    let pdb = build_dir.join("win-capture-audio.pdb");
    if !dll.is_file() {
        return Err("the build produced no dll".to_string());
    }

    // the dll may only import what an audio capture needs: no networking, no shell, no crypto
    let deps = run_capture_stdout(
        Command::new(&dumpbin).arg("/DEPENDENTS").arg(&dll),
        "could not read the dependents of the dll",
    )?;
    let dep_re = Regex::new(r"^\s+(\S+\.dll)\s*$").expect("valid dependents regex");
    let mut modules = BTreeSet::new();
    for line in deps.lines() {
        if let Some(cap) = dep_re.captures(line) {
            modules.insert(cap[1].to_ascii_lowercase());
        }
    }
    let modules_vec: Vec<String> = modules.into_iter().collect();
    for m in &modules_vec {
        if !ALLOWED_IMPORTS.contains(&m.as_str()) && !m.starts_with("api-ms-win-") {
            return Err(format!(
                "the dll imports a module it should not: {m} (all: {})",
                modules_vec.join(", ")
            ));
        }
    }
    println!("imports: {}", modules_vec.join(", "));

    // no address of any kind inside the binary
    let bytes = fs::read(&dll).map_err(|e| format!("Could not read {}: {e}", dll.display()))?;
    let url_re = Regex::new(r"(?i)https?://|ftp://|wss?://").expect("valid url scan regex");
    let latin1: String = bytes.iter().map(|&b| b as char).collect();
    if let Some(m) = url_re.find(&latin1) {
        return Err(format!("the dll holds an address: {}", m.as_str()));
    }
    let u16s: Vec<u16> = bytes
        .as_chunks::<2>().0.iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let wide = String::from_utf16_lossy(&u16s);
    if let Some(m) = url_re.find(&wide) {
        return Err(format!("the dll holds an address: {}", m.as_str()));
    }

    let hash = sha256_bytes(&bytes);
    let build_id = if pristine {
        format!("{UPSTREAM_COMMIT} (no patch)")
    } else {
        format!("{UPSTREAM_COMMIT} + replaykit patches rk12")
    };
    let source_note = format!(
        "win-capture-audio 2.3.4, built by OBS ReplayKit.\n\n\
Upstream: https://github.com/Ayrton09/win-capture-audio, commit {UPSTREAM_COMMIT} (a modernized fork of https://github.com/bozbez/win-capture-audio).\n\
Built from: {build_id}\n\
The unmodified upstream files, the patches and the build script are in {REPO_URL} under ReplayKit/plugins/win-capture-audio/.\n\
Licensed GPL-2.0, see LICENSE. Copyright of the original plugin: bozbez; maintained fork: Ayrton09.\n"
    );

    let output_root = if path_is_inside(&layout.plugins, &out_dir) {
        layout.plugins.clone()
    } else if path_is_inside(&work_dir, &out_dir) {
        work_dir.clone()
    } else {
        return Err(format!(
            "Refusing to write win-capture-audio outside the plugin payload or work directory: {}",
            out_dir.display()
        ));
    };
    remove_work_dir(&output_root, &out_dir)?;
    let locale_dst = out_dir.join("locale");
    fs::create_dir_all(&locale_dst)
        .map_err(|e| format!("Could not create {}: {e}", locale_dst.display()))?;
    let mut locales: Vec<PathBuf> = fs::read_dir(upstream_dir.join("data/locale"))
        .map_err(|e| format!("Could not read upstream locale dir: {e}"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ini"))
        })
        .collect();
    locales.sort();
    for ini in locales {
        let name = ini
            .file_name()
            .ok_or_else(|| format!("Invalid locale path: {}", ini.display()))?;
        copy_file_creating_parents(&ini, &locale_dst.join(name))?;
    }
    copy_file_creating_parents(&upstream_dir.join("LICENSE"), &out_dir.join("LICENSE"))?;
    fs::write(out_dir.join("SOURCE.txt"), source_note.as_bytes())
        .map_err(|e| format!("Could not write SOURCE.txt: {e}"))?;
    fs::write(&out_dll, &bytes).map_err(|e| format!("Could not write {}: {e}", out_dll.display()))?;

    if !pristine {
        let compiler_ver = msvc_bin
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let record = json!({
            "plugin": "win-capture-audio 2.3.4",
            "upstream": "https://github.com/Ayrton09/win-capture-audio",
            "upstreamCommit": UPSTREAM_COMMIT,
            "manifestSha256": sha256_file_lower(&wca_root.join("MANIFEST.sha256"))?,
            "patchesSha256": sha256_file_lower(&wca_root.join("PATCHES.sha256"))?,
            "obsHeaders": format!("obs-studio {OBS_TAG} ({OBS_COMMIT})"),
            "obsImportLine": format!("obs-studio {} ({})", obs_line.tested, obs_line.portable.sha256),
            "wil": format!("microsoft/wil {WIL_COMMIT}"),
            "compiler": format!("msvc {compiler_ver}"),
            "dllSha256": hash,
            "dllBytes": bytes.len(),
            "imports": modules_vec,
        });
        let record_text = serde_json::to_string_pretty(&record)
            .map_err(|e| format!("Could not serialize BUILD-RECORD.json: {e}"))?;
        fs::write(work_dir.join("BUILD-RECORD.json"), record_text.as_bytes())
            .map_err(|e| format!("Could not write BUILD-RECORD.json: {e}"))?;
    }

    println!();
    println!("BUILD OK ({variant}): {}", dll.display());
    println!("  dll sha256 {hash} ({} bytes)", bytes.len());
    println!(
        "  pdb        {} (keep it, it symbolizes any crash dump of this dll)",
        pdb.display()
    );
    println!("  files      {}", out_dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_stamp_is_deterministic_and_tracks_pinned_obs_line() {
        let a = compute_sdk_stamp("33.0.1", "abc123", 1024, 9999);
        let b = compute_sdk_stamp("33.0.1", "abc123", 1024, 9999);
        assert_eq!(a, b);
        assert!(a.contains("33.0.1"));
        assert!(a.contains("abc123"));
        assert_ne!(a, compute_sdk_stamp("33.1.0", "abc123", 1024, 9999));
        assert_ne!(a, compute_sdk_stamp("33.0.1", "def456", 1024, 9999));
        assert_ne!(a, compute_sdk_stamp("33.0.1", "abc123", 2048, 9999));
        assert_ne!(a, compute_sdk_stamp("33.0.1", "abc123", 1024, 10000));
    }
}
