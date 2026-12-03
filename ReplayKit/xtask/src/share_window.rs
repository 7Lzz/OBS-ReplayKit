// builds ReplayKitShare.exe, the native rust share window that outlives obs, with static CRT into build/payload/share-window/

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::layout::{
    BuildLayout, BuildStamp, RUST_TARGET_TRIPLE, assert_build_path, collect_files_recursive,
    copy_file_creating_parents, find_cargo, fingerprint_files, has_ext, rustflags_with_static_crt,
};
use crate::vs::{apply_vs_env, run_streaming};

pub fn run(
    layout: &BuildLayout,
    cargo_profile: &str,
    out_dir_override: Option<&Path>,
) -> Result<(), String> {
    if cargo_profile != "release" && cargo_profile != "dist" {
        return Err(format!(
            "Invalid share-window cargo profile '{cargo_profile}' (expected 'release' or 'dist')."
        ));
    }

    let manifest = layout.kit_root.join("Cargo.toml");
    let share_src = layout.kit_root.join("apps/share-window");
    let shared_dir = layout.kit_root.join("shared");
    let icon_dir = layout.kit_root.join("resources/icons");
    let motion = layout.kit_root.join("ui/partials/_share-motion.html");
    let swirl = icon_dir.join("share/obs-swirl-mask.png");
    let icon = icon_dir.join("replaykit.ico");

    let out_dir = out_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.payload.join("share-window"));
    let out_exe = out_dir.join("ReplayKitShare.exe");
    let stamp_path = layout.cache.join("share-window").join("share-window-build.json");
    let target_exe = layout
        .cache
        .join("rust")
        .join("target")
        .join(RUST_TARGET_TRIPLE)
        .join(cargo_profile)
        .join("ReplayKitShare.exe");

    assert_build_path(&out_exe)?;
    assert_build_path(&stamp_path)?;

    // version.json is intentionally excluded: an update ends a running window whose exe changed, so a release that leaves the window alone keeps the stream
    let mut inputs: Vec<PathBuf> = collect_files_recursive(&share_src)?
        .into_iter()
        .filter(|p| {
            let s = p.to_string_lossy();
            !s.contains("\\target\\") && has_ext(p, &["rs", "toml", "hlsl", "manifest", "hpp"])
        })
        .collect();
    inputs.extend(
        collect_files_recursive(&shared_dir)?
            .into_iter()
            .filter(|p| has_ext(p, &["rs", "toml"])),
    );
    inputs.push(motion);
    inputs.push(swirl);
    inputs.push(icon);
    inputs.push(layout.kit_root.join("Cargo.toml"));
    inputs.push(layout.kit_root.join("Cargo.lock"));
    inputs.push(layout.kit_root.join(".cargo").join("config.toml"));
    inputs.push(layout.kit_root.join("xtask/src/share_window.rs"));

    let outputs = [out_exe.clone()];
    let input_hash = format!("profile:{cargo_profile}\n{}", fingerprint_files(&inputs)?);
    let output_hash = fingerprint_files(&outputs)?;

    if out_dir_override.is_none()
        && stamp_path.is_file()
        && let Ok(raw) = fs::read_to_string(&stamp_path)
        && let Ok(stamp) = serde_json::from_str::<BuildStamp>(&raw)
        && stamp.inputs == input_hash
        && stamp.outputs == output_hash
    {
        println!("Current: {}", out_exe.display());
        return Ok(());
    }

    let cargo = find_cargo()?;
    // static CRT so the window needs nothing beside it; /Brepro so identical sources produce an identical exe
    let rustflags = rustflags_with_static_crt(Some("-C link-arg=/Brepro"));

    let mut cmd = Command::new(&cargo);
    apply_vs_env(&mut cmd)?;
    cmd.current_dir(&layout.kit_root)
        .env("RUSTFLAGS", rustflags)
        .args([
            "build",
            "--profile",
            cargo_profile,
            "--target",
            RUST_TARGET_TRIPLE,
            "-p",
            "replaykit-share-window",
            "--manifest-path",
        ])
        .arg(&manifest);
    run_streaming(&mut cmd, "share window rust build failed")?;

    if !target_exe.is_file() {
        return Err(format!(
            "share window build left no exe at {}",
            target_exe.display()
        ));
    }
    copy_file_creating_parents(&target_exe, &out_exe)?;

    if out_dir_override.is_none() {
        if let Some(parent) = stamp_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        let stamp = BuildStamp {
            inputs: input_hash,
            outputs: fingerprint_files(&outputs)?,
        };
        let json = serde_json::to_string_pretty(&stamp)
            .map_err(|e| format!("Could not serialize share window stamp: {e}"))?;
        fs::write(&stamp_path, json.as_bytes())
            .map_err(|e| format!("Could not write {}: {e}", stamp_path.display()))?;
    }
    println!("bundled -> {}", out_exe.display());
    Ok(())
}
