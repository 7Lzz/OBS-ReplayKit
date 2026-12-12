// packs the release payload into build/cache/setup/assets.bundle.zip; the bundle layout is what the installer and the updater of every earlier release read (obs-studio\ mirrors %APPDATA%\obs-studio\), so only the source side of this map ever changes

use std::fs;
use std::path::{Path, PathBuf};

use replaykit_shared::values as v;

use crate::i18n;
use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, copy_file_creating_parents,
    copy_file_to_dir, normalize_path, remove_work_dir,
};
use crate::process_host;
use crate::zip_util::{ZipPreset, create_zip_with_preset};

// additional non-state secrets/cookies that must never ship; state files are derived from replaykit_shared::values
const EXTRA_PRIVATE_NAMES: &[&str] = &[
    v::STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE,
    v::STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE,
    v::STATE_LAYOUT_ROLE_HOST_STOPPED_FILE,
    v::STATE_LAYOUT_UPDATE_PENDING_FILE,
    "cookies.txt",
    "auth.jar",
    ".env",
];

fn is_private_state_name(name: &str) -> bool {
    if EXTRA_PRIVATE_NAMES.iter().any(|p| p.eq_ignore_ascii_case(name)) {
        return true;
    }
    // replaykit_settings.json ships as an empty starter from config/ via copy_file_to_dir (outside tree copies)
    v::STATE_OLD_PLACES
        .iter()
        .any(|(file, _)| !file.eq_ignore_ascii_case(v::STATE_LAYOUT_SETTINGS_FILE) && file.eq_ignore_ascii_case(name))
}

fn is_excluded_file(full_path: &Path, kit_root: &Path) -> bool {
    let name = full_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let ext = full_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if ext.eq_ignore_ascii_case("pdb")
        || ext.eq_ignore_ascii_case("log")
        || ext.eq_ignore_ascii_case("session")
    {
        return true;
    }
    if is_private_state_name(name) {
        return true;
    }
    let name_lower = name.to_ascii_lowercase();
    if name_lower.starts_with("share_cover_") || name_lower.starts_with(".env.") {
        return true;
    }
    let path_lower = normalize_path(full_path)
        .to_string_lossy()
        .to_ascii_lowercase();
    let user_data_seg = format!("\\{}\\", v::STATE_LAYOUT_FOLDER.to_ascii_lowercase());
    if path_lower.contains(&user_data_seg)
        || path_lower.contains("\\themes-user\\")
        || path_lower.contains("\\game-icons\\")
    {
        return true;
    }
    let user_icons = format!(
        "{}\\",
        normalize_path(&kit_root.join("resources/icons/user"))
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    );
    if path_lower.starts_with(&user_icons) {
        return true;
    }
    let rk_theme = normalize_path(&kit_root.join("ui/pages/rk-theme.css"))
        .to_string_lossy()
        .to_ascii_lowercase();
    path_lower == rk_theme || name.eq_ignore_ascii_case("rk-theme.css")
}

fn copy_tree_filtered(
    src_root: &Path,
    dst_root: &Path,
    kit_root: &Path,
    extra_exclude: impl Fn(&Path) -> bool,
) -> Result<usize, String> {
    if !src_root.is_dir() {
        return Ok(0);
    }
    let src_norm = normalize_path(src_root);
    let mut count = 0usize;
    for file in collect_files_recursive(src_root)? {
        if is_excluded_file(&file, kit_root) || extra_exclude(&file) {
            continue;
        }
        let rel = normalize_path(&file)
            .strip_prefix(&src_norm)
            .map_err(|_| format!("File {} outside {}", file.display(), src_norm.display()))?
            .to_path_buf();
        copy_file_creating_parents(&file, &dst_root.join(rel))?;
        count += 1;
    }
    Ok(count)
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    base.join(rel.replace('/', "\\"))
}

pub fn run(layout: &BuildLayout, bundle_zip: Option<&Path>, release_mode: bool) -> Result<(), String> {
    let rk_folder = v::REPLAYKIT_FOLDER_NAME;
    let stage_dir = layout.cache.join("setup").join("assets-bundle");
    let zip_stage_dir = layout.cache.join("setup").join("assets-zips");
    let default_bundle = layout.cache.join("setup").join("assets.bundle.zip");
    let bundle_path = bundle_zip.unwrap_or(&default_bundle);

    assert_build_path(&stage_dir)?;
    assert_build_path(&zip_stage_dir)?;
    assert_build_path(bundle_path)?;

    let required_payload = [
        layout.payload.join("version.json"),
        layout.plugins.join("replaykit.dll"),
        layout.payload.join("helper/OBSReplayKit.exe"),
        layout.payload.join("helper/replaykit_helper.dll"),
        layout.payload.join("share-window/ReplayKitShare.exe"),
    ];
    for f in &required_payload {
        if !f.is_file() {
            return Err(format!(
                "A built part of the payload is missing from build/payload ({}) -- run build.bat so the release exe does not ship without it.",
                f.display()
            ));
        }
    }

    let required_overlay = [
        layout.plugins.join("input-overlay/input-overlay.dll"),
        layout.plugins.join("input-overlay/SDL3.dll"),
        layout.plugins.join("input-overlay/uiohook.dll"),
        layout.plugins.join("input-overlay/data/LICENSE"),
    ];
    for f in &required_overlay {
        if !f.is_file() {
            return Err(format!(
                "The input-overlay build is missing its plugin, runtime dependencies, or data ({}).",
                f.display()
            ));
        }
    }

    let wca_dll_path = layout
        .plugins
        .join("win-capture-audio")
        .join(v::BUNDLE_WIN_CAPTURE_AUDIO_DLL);
    let vb_cable_path = layout
        .kit_root
        .join("vendor/vb-cable")
        .join(v::BUNDLE_VB_CABLE_PACK);
    let shaderfilter_path = layout
        .kit_root
        .join("plugins/obs-shaderfilter")
        .join(v::BUNDLE_SHADERFILTER_ZIP);
    for f in [&wca_dll_path, &vb_cable_path, &shaderfilter_path] {
        if !f.is_file() {
            return Err(format!(
                "A plugin file the release bundles is missing ({}) -- the release exe would ship without it.",
                f.display()
            ));
        }
    }

    remove_work_dir(&layout.cache, &stage_dir)?;
    remove_work_dir(&layout.cache, &zip_stage_dir)?;
    fs::create_dir_all(&stage_dir)
        .map_err(|e| format!("Could not create {}: {e}", stage_dir.display()))?;

    let result = (|| -> Result<(), String> {
        let rk_stage = stage_dir.join("obs-studio").join(rk_folder);
        let dock_stage = rk_stage.join("obs-custom-dock");
        // ui/ is split into pages/, partials/, and assets/ in the repo, and flattened into obs-custom-dock/ here so runtime dock URLs, #include partials, and updates from earlier releases stay identical
        for ui_dir in ["ui/pages", "ui/partials", "ui/assets"] {
            copy_tree_filtered(
                &layout.kit_root.join(ui_dir),
                &dock_stage,
                &layout.kit_root,
                |p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("helper-endpoint.js"))
                },
            )?;
        }
        copy_file_to_dir(&layout.generated.join("helper-endpoint.js"), &dock_stage)?;

        let helper_dst = rk_stage.join("scripts/helper");
        copy_file_to_dir(&layout.payload.join("helper/OBSReplayKit.exe"), &helper_dst)?;
        copy_file_to_dir(&layout.payload.join("helper/replaykit_helper.dll"), &helper_dst)?;

        copy_file_to_dir(
            &layout.payload.join("share-window/ReplayKitShare.exe"),
            &rk_stage.join("share-window"),
        )?;

        for folder in ["icons", "fonts", "sounds", "data"] {
            copy_tree_filtered(
                &layout.kit_root.join("resources").join(folder),
                &rk_stage.join(folder),
                &layout.kit_root,
                |_| false,
            )?;
        }

        copy_file_to_dir(&layout.kit_root.join("config/replaykit_settings.json"), &rk_stage)?;
        copy_file_to_dir(&layout.payload.join("version.json"), &rk_stage)?;
        copy_tree_filtered(
            &layout.kit_root.join("config/obs"),
            &stage_dir.join("obs-studio"),
            &layout.kit_root,
            |_| false,
        )?;

        copy_file_to_dir(&layout.obs_versions_manifest, &stage_dir)?;
        copy_file_to_dir(&shaderfilter_path, &stage_dir)?;
        copy_file_to_dir(
            &layout.plugins.join("replaykit.dll"),
            &stage_dir.join("obs-plugins/replaykit/bin/64bit"),
        )?;

        i18n::compile_messages(layout, Some(&rk_stage.join("locale/messages")))?;
        i18n::write_dock_scripts(layout, &dock_stage)?;

        // the process host sits flat in build\payload\process-host\<version>\; its manifest says where each file installs, and the bundle keeps that layout
        process_host::stage_into(layout, &stage_dir.join("process-host-roles"))?;

        // plugin files are kept loose in the repo and zipped here by the names and folders of shared/src/values.rs, the same constants the installer reads them back with
        let bango_prefix = format!("{}{}", v::BUNDLE_BANGO_CAT_ZIP_ROOT, v::BUNDLE_BANGO_CAT_PLUGIN_DIR);
        let bango_count = copy_tree_filtered(
            &layout.kit_root.join("plugins/bango-cat"),
            &join_rel(&zip_stage_dir.join("bango-cat"), &bango_prefix),
            &layout.kit_root,
            |_| false,
        )?;

        // the alternative mice are paint.net sources and previews no layout of shared/src/input_overlay_layout.rs uses, so they stay in the vendor folder and out of the release
        let alt_mice_prefix = format!(
            "{}\\",
            normalize_path(&layout.kit_root.join("vendor/input-overlay-presets/mouse/alternative"))
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        );
        let preset_count = copy_tree_filtered(
            &layout.kit_root.join("vendor/input-overlay-presets"),
            &join_rel(&zip_stage_dir.join("presets"), v::BUNDLE_PRESETS_ZIP_ROOT),
            &layout.kit_root,
            |p| {
                normalize_path(p)
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with(&alt_mice_prefix)
            },
        )?;

        let wca_dll_lower = normalize_path(&wca_dll_path)
            .to_string_lossy()
            .to_ascii_lowercase();
        copy_file_to_dir(
            &wca_dll_path,
            &join_rel(&zip_stage_dir.join("wca"), v::BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR),
        )?;
        let wca_data_count = copy_tree_filtered(
            &layout.plugins.join("win-capture-audio"),
            &join_rel(&zip_stage_dir.join("wca"), v::BUNDLE_WIN_CAPTURE_AUDIO_DATA_DIR),
            &layout.kit_root,
            |p| {
                normalize_path(p)
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    == wca_dll_lower
            },
        )?;

        // overlay_render is a browser-source web app ReplayKit never uses; keep input-overlay.dll, SDL3.dll, uiohook.dll, locale and LICENSE
        let overlay_render_prefix = format!(
            "{}\\",
            normalize_path(&layout.plugins.join("input-overlay/data/overlay_render"))
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        );
        let overlay_count = copy_tree_filtered(
            &layout.plugins.join("input-overlay"),
            &join_rel(&zip_stage_dir.join("overlay"), v::BUNDLE_INPUT_OVERLAY_ZIP_ROOT),
            &layout.kit_root,
            |p| {
                normalize_path(p)
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with(&overlay_render_prefix)
            },
        )?;

        copy_file_to_dir(&vb_cable_path, &zip_stage_dir.join("installers"))?;

        if bango_count == 0 || preset_count == 0 || wca_data_count == 0 || overlay_count == 0 {
            return Err(
                "A plugin folder the release zips is missing or empty -- the release exe would ship without it."
                    .to_string(),
            );
        }

        let inner_preset = if release_mode {
            ZipPreset::DeflateBest
        } else {
            ZipPreset::DeflateFast
        };
        let outer_preset = if release_mode {
            ZipPreset::Zstd(19)
        } else {
            ZipPreset::Zstd(3)
        };

        create_zip_with_preset(
            &zip_stage_dir.join("bango-cat"),
            &stage_dir.join(v::BUNDLE_BANGO_CAT_ZIP),
            inner_preset,
        )?;
        create_zip_with_preset(
            &zip_stage_dir.join("presets"),
            &stage_dir.join(v::BUNDLE_PRESETS_ZIP),
            inner_preset,
        )?;
        create_zip_with_preset(
            &zip_stage_dir.join("wca"),
            &stage_dir.join(v::BUNDLE_WIN_CAPTURE_AUDIO_ZIP),
            inner_preset,
        )?;
        create_zip_with_preset(
            &zip_stage_dir.join("overlay"),
            &stage_dir.join(v::BUNDLE_INPUT_OVERLAY_ZIP),
            inner_preset,
        )?;
        create_zip_with_preset(
            &zip_stage_dir.join("installers"),
            &stage_dir.join(v::BUNDLE_INSTALLERS_ZIP),
            inner_preset,
        )?;

        create_zip_with_preset(&stage_dir, bundle_path, outer_preset)?;
        let bundle_size = fs::metadata(bundle_path).map(|m| m.len()).unwrap_or(0);
        if !bundle_path.is_file() || bundle_size < 4 * 1024 * 1024 {
            return Err("Embedded asset bundle is missing or smaller than expected.".to_string());
        }
        println!("    Packed asset bundle ({bundle_size} bytes).");
        Ok(())
    })();

    let _ = remove_work_dir(&layout.cache, &zip_stage_dir);
    let _ = remove_work_dir(&layout.cache, &stage_dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_bundle_and_gitignore_cover_all_state_files() {
        let kit_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let repo_root = kit_root.parent().unwrap();
        let gitignore = fs::read_to_string(repo_root.join(".gitignore"))
            .expect("read .gitignore");
        let lines: Vec<&str> = gitignore
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();

        let gitignore_covers = |name: &str| -> bool {
            let lower = name.to_ascii_lowercase();
            lines.iter().any(|pat| {
                let p = pat.trim_end_matches('/').to_ascii_lowercase();
                if let Some(prefix) = p.strip_suffix('*') {
                    lower.starts_with(prefix)
                } else {
                    p == lower
                }
            })
        };

        assert!(
            gitignore_covers(v::STATE_LAYOUT_FOLDER),
            ".gitignore must ignore {}/",
            v::STATE_LAYOUT_FOLDER
        );
        assert!(is_excluded_file(
            &kit_root.join(v::STATE_LAYOUT_FOLDER).join("anything.json"),
            &kit_root
        ));

        for &(file, _) in v::STATE_OLD_PLACES {
            if file.eq_ignore_ascii_case(v::STATE_LAYOUT_SETTINGS_FILE) {
                continue;
            }
            assert!(
                is_excluded_file(&kit_root.join("config").join(file), &kit_root),
                "pack_bundle must exclude state file {file}"
            );
            assert!(
                gitignore_covers(file),
                ".gitignore must cover state file {file}"
            );
        }

        for extra in [
            v::STATE_LAYOUT_ROLE_HOST_STOPPED_FILE,
            v::STATE_LAYOUT_UPDATE_PENDING_FILE,
            v::STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE,
            v::STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE,
        ] {
            assert!(
                is_excluded_file(&kit_root.join("config").join(extra), &kit_root),
                "pack_bundle must exclude {extra}"
            );
            assert!(
                gitignore_covers(extra),
                ".gitignore must cover {extra}"
            );
        }
    }
}
