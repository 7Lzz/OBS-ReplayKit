// build the native rust helper (OBSReplayKit.exe stub + replaykit_helper.dll, static CRT + static WebView2Loader); the cargo profile is release for a development build and dist for a release build

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, copy_file_to_dir, find_cargo,
    sha256_file_upper,
};
use crate::vs::run_streaming;

const TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";
const REQUIRED_FILES: &[&str] = &["OBSReplayKit.exe", "replaykit_helper.dll"];

#[derive(Serialize, Deserialize)]
struct HelperStamp {
    inputs: String,
    outputs: String,
}

fn fingerprint(paths: &[PathBuf]) -> Result<String, String> {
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

fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|want| e.eq_ignore_ascii_case(want)))
}

pub fn run(layout: &BuildLayout, cargo_profile: &str) -> Result<(), String> {
    if cargo_profile != "release" && cargo_profile != "dist" {
        return Err(format!(
            "Invalid helper cargo profile '{cargo_profile}' (expected 'release' or 'dist')."
        ));
    }

    let manifest = layout.kit_root.join("Cargo.toml");
    let helper_dir = layout.kit_root.join("apps").join("helper");
    let shared_dir = layout.kit_root.join("shared");
    let out_dir = layout.payload.join("helper");
    let release_dir = layout
        .cache
        .join("rust")
        .join("target")
        .join(TARGET_TRIPLE)
        .join(cargo_profile);
    let stamp_path = layout.cache.join("helper").join("helper-build.json");
    assert_build_path(&out_dir)?;
    assert_build_path(&stamp_path)?;

    let mut inputs: Vec<PathBuf> = collect_files_recursive(&helper_dir)?
        .into_iter()
        .filter(|p| {
            let s = p.to_string_lossy();
            !s.contains("\\target\\") && has_ext(p, &["rs", "toml", "ico", "manifest", "bin"])
        })
        .collect();
    inputs.extend(
        collect_files_recursive(&shared_dir)?
            .into_iter()
            .filter(|p| has_ext(p, &["rs", "toml"])),
    );
    inputs.push(layout.kit_root.join("Cargo.toml"));
    inputs.push(layout.kit_root.join("Cargo.lock"));
    inputs.push(layout.kit_root.join(".cargo").join("config.toml"));
    inputs.push(layout.kit_root.join("version.json"));
    inputs.push(layout.kit_root.join("xtask/src/build_helper.rs"));

    let outputs: Vec<PathBuf> = REQUIRED_FILES.iter().map(|f| out_dir.join(f)).collect();

    // the profile is part of the input, so switching between a development and a release build always builds again
    let input_hash = format!("profile:{cargo_profile}\n{}", fingerprint(&inputs)?);
    let output_hash = fingerprint(&outputs)?;

    if stamp_path.is_file()
        && let Ok(raw) = fs::read_to_string(&stamp_path)
        && let Ok(stamp) = serde_json::from_str::<HelperStamp>(&raw)
        && stamp.inputs == input_hash
        && stamp.outputs == output_hash
    {
        println!("Current: rust helper and all dependencies -- skipping rebuild.");
        return Ok(());
    }

    let cargo = find_cargo()?;
    // link the CRT statically so the helper stub and dll have zero VCRUNTIME140.dll dependency and share the same target cache as setup
    let rustflags = match std::env::var("RUSTFLAGS") {
        Ok(prev) if !prev.trim().is_empty() => format!("{prev} -C target-feature=+crt-static"),
        _ => "-C target-feature=+crt-static".to_string(),
    };
    let mut cmd = Command::new(&cargo);
    cmd.current_dir(&layout.kit_root)
        .env("RUSTFLAGS", rustflags)
        .args([
            "build",
            "--profile",
            cargo_profile,
            "--target",
            TARGET_TRIPLE,
            "-p",
            "replaykit-helper",
            "-p",
            "obs-replaykit",
            "--manifest-path",
        ])
        .arg(&manifest);
    run_streaming(&mut cmd, "Rust helper build failed.")?;

    let exe_src = release_dir.join("OBSReplayKit.exe");
    let dll_src = release_dir.join("replaykit_helper.dll");
    if !exe_src.is_file() {
        return Err("Rust helper build is missing OBSReplayKit.exe.".to_string());
    }
    if !dll_src.is_file() {
        return Err("Rust helper build is missing replaykit_helper.dll.".to_string());
    }

    copy_file_to_dir(&exe_src, &out_dir)?;
    copy_file_to_dir(&dll_src, &out_dir)?;

    if let Some(parent) = stamp_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let stamp = HelperStamp {
        inputs: input_hash,
        outputs: fingerprint(&outputs)?,
    };
    let json = serde_json::to_string_pretty(&stamp)
        .map_err(|e| format!("Could not serialize helper stamp: {e}"))?;
    fs::write(&stamp_path, json.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", stamp_path.display()))?;
    println!("Built: rust helper (OBSReplayKit.exe + replaykit_helper.dll).");
    Ok(())
}
