// fails the build when a bundled obs plugin imports anything the tested obs of a line in config/obs-versions.json does not export

use std::fs;
use std::path::PathBuf;

use uuid::Uuid;

use crate::layout::{BuildLayout, assert_build_path, remove_work_dir};
use crate::obs_versions::{get_missing_imports, get_obs_binaries, read_obs_versions};
use crate::zip_util::extract_single_entry;

struct PluginCheck {
    name: &'static str,
    path: PathBuf,
}

pub fn run(layout: &BuildLayout) -> Result<(), String> {
    for dep in ["SDL3.dll", "uiohook.dll"] {
        let p = layout.plugins.join("input-overlay").join(dep);
        if !p.is_file() {
            return Err(format!("input-overlay is missing {}", p.display()));
        }
    }

    let work = layout.cache.join("verification");
    let scratch = work.join(format!("plugins-{}", Uuid::new_v4().simple()));
    assert_build_path(&scratch)?;
    fs::create_dir_all(&scratch)
        .map_err(|e| format!("Could not create {}: {e}", scratch.display()))?;

    let result = (|| -> Result<(), String> {
        let shader_out = scratch.join("obs-shaderfilter.dll");
        let shader_zip = layout
            .kit_root
            .join("plugins/obs-shaderfilter/obs-shaderfilter.zip");
        extract_single_entry(
            &shader_zip,
            "obs-plugins/64bit/obs-shaderfilter.dll",
            &shader_out,
        )?;

        let plugins = [
            PluginCheck {
                name: "replaykit.dll",
                path: layout.plugins.join("replaykit.dll"),
            },
            PluginCheck {
                name: "input-overlay.dll",
                path: layout.plugins.join("input-overlay/input-overlay.dll"),
            },
            PluginCheck {
                name: "obs-shaderfilter.dll",
                path: shader_out,
            },
            PluginCheck {
                name: "win-capture-audio.dll",
                path: layout.plugins.join("win-capture-audio/win-capture-audio.dll"),
            },
        ];
        for plugin in &plugins {
            if !plugin.path.is_file() {
                return Err(format!(
                    "{} is not built: {}",
                    plugin.name,
                    plugin.path.display()
                ));
            }
        }

        let manifest = read_obs_versions(layout)?;
        let mut failures = Vec::new();
        for line in &manifest.lines {
            let bin = get_obs_binaries(layout, line)?;
            for plugin in &plugins {
                let missing = get_missing_imports(&plugin.path, &bin)?;
                if !missing.is_empty() {
                    failures.push(format!(
                        "OBS {}: {} imports {} thing(s) it does not have: {}",
                        line.tested,
                        plugin.name,
                        missing.len(),
                        missing.join(", ")
                    ));
                }
            }
            println!("OBS {}: checked {} plugins", line.tested, plugins.len());
        }
        if !failures.is_empty() {
            return Err(format!(
                "A bundled plugin would fail to load:\n{}",
                failures.join("\n")
            ));
        }
        println!("every bundled plugin loads in every OBS line of obs-versions.json");
        Ok(())
    })();

    let _ = remove_work_dir(&work, &scratch);
    result
}
