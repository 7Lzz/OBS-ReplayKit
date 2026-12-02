// build the native rust setup installer (OBSReplayKit.exe) and embed assets.bundle.zip as the Win32 RCDATA resource ASSETS_BUNDLE_ZIP

use std::fs;
use std::path::Path;
use std::process::Command;

use windows::Win32::Foundation::FreeLibrary;
use windows::Win32::System::LibraryLoader::{
    BeginUpdateResourceW, EndUpdateResourceW, FindResourceW, LOAD_LIBRARY_AS_DATAFILE,
    LoadLibraryExW, SizeofResource, UpdateResourceW,
};
use windows::core::PCWSTR;

use crate::layout::{BuildLayout, assert_build_path, copy_file_creating_parents, find_cargo, to_wide_null};
use crate::vs::run_streaming;

const TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";
const RT_RCDATA: PCWSTR = PCWSTR(10usize as *const u16);

fn embed_and_verify_rcdata(exe_path: &Path, bundle_path: &Path, resource_name: &str) -> Result<(), String> {
    let data = fs::read(bundle_path)
        .map_err(|e| format!("Could not read {}: {e}", bundle_path.display()))?;
    let data_len = u32::try_from(data.len())
        .map_err(|_| format!("Asset bundle exceeds 4 GiB: {}", bundle_path.display()))?;

    let exe_w = to_wide_null(&exe_path.to_string_lossy());
    let name_w = to_wide_null(resource_name);

    unsafe {
        let handle = BeginUpdateResourceW(PCWSTR(exe_w.as_ptr()), false)
            .map_err(|e| format!("BeginUpdateResourceW failed: {e}"))?;
        let update_res = UpdateResourceW(
            handle,
            RT_RCDATA,
            PCWSTR(name_w.as_ptr()),
            0,
            Some(data.as_ptr().cast()),
            data_len,
        );
        if let Err(e) = update_res {
            let _ = EndUpdateResourceW(handle, true);
            return Err(format!("UpdateResourceW failed: {e}"));
        }
        EndUpdateResourceW(handle, false)
            .map_err(|e| format!("EndUpdateResourceW failed: {e}"))?;

        let module = LoadLibraryExW(PCWSTR(exe_w.as_ptr()), None, LOAD_LIBRARY_AS_DATAFILE)
            .map_err(|e| format!("LoadLibraryExW verification failed: {e}"))?;
        let verify = (|| -> Result<(), String> {
            let hres = FindResourceW(Some(module), PCWSTR(name_w.as_ptr()), RT_RCDATA);
            if hres.is_invalid() {
                return Err(format!(
                    "Embedded resource {resource_name} not found after update."
                ));
            }
            let size = SizeofResource(Some(module), hres);
            if size != data_len {
                return Err(format!(
                    "Embedded resource size mismatch: expected {data_len}, got {size}."
                ));
            }
            Ok(())
        })();
        let _ = FreeLibrary(module);
        verify
    }
}

pub fn run(
    layout: &BuildLayout,
    cargo_profile: &str,
    bundle_zip: &Path,
    out_exe: &Path,
) -> Result<(), String> {
    if cargo_profile != "release" && cargo_profile != "dist" {
        return Err(format!(
            "Invalid setup cargo profile '{cargo_profile}' (expected 'release' or 'dist')."
        ));
    }
    assert_build_path(out_exe)?;
    assert_build_path(bundle_zip)?;

    let bundle_len = fs::metadata(bundle_zip).map(|m| m.len()).unwrap_or(0);
    if !bundle_zip.is_file() || bundle_len < 4 * 1024 * 1024 {
        return Err(format!(
            "Asset bundle zip is missing or too small: {}",
            bundle_zip.display()
        ));
    }

    let cargo = find_cargo()?;
    let manifest = layout.kit_root.join("Cargo.toml");
    // link the CRT statically so the installer runs on a fresh Windows PC before the VC++ redistributable is installed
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
            "replaykit-setup",
            "--manifest-path",
        ])
        .arg(&manifest);
    run_streaming(&mut cmd, "Rust setup build failed.")?;

    let exe_src = layout
        .cache
        .join("rust")
        .join("target")
        .join(TARGET_TRIPLE)
        .join(cargo_profile)
        .join("OBSReplayKit.exe");
    if !exe_src.is_file() {
        return Err("Rust setup build is missing OBSReplayKit.exe.".to_string());
    }

    copy_file_creating_parents(&exe_src, out_exe)?;
    embed_and_verify_rcdata(out_exe, bundle_zip, "ASSETS_BUNDLE_ZIP")?;
    println!("    Embedded ASSETS_BUNDLE_ZIP into {}.", out_exe.display());
    Ok(())
}
