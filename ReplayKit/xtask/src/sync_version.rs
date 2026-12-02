// writes build/payload/version.json from ReplayKit/version.json, the one place the release version is set

use std::fs;

use regex::Regex;

use crate::layout::{BuildLayout, assert_build_path};

pub fn read_version(layout: &BuildLayout) -> Result<String, String> {
    let source_path = layout.kit_root.join("version.json");
    if !source_path.is_file() {
        return Err(format!("Missing version source: {}", source_path.display()));
    }
    let raw = fs::read_to_string(&source_path)
        .map_err(|e| format!("Could not read {}: {e}", source_path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid JSON in {}: {e}", source_path.display()))?;
    let version = val
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // up to four numbers, the most a windows file version holds
    let re = Regex::new(r"^\d{1,5}(\.\d{1,5}){0,3}$").unwrap();
    if !re.is_match(&version) {
        return Err(format!(
            "The version in {} must be numbers joined by dots, like 1.4.3 (it is '{version}').",
            source_path.display()
        ));
    }
    Ok(version)
}

pub fn run(layout: &BuildLayout) -> Result<String, String> {
    let version = read_version(layout)?;
    let out_path = layout.payload.join("version.json");
    assert_build_path(&out_path)?;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let json = format!("{{\r\n  \"version\": \"{version}\"\r\n}}\r\n");
    fs::write(&out_path, json.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", out_path.display()))?;
    println!("    ReplayKit version {version}");
    Ok(version)
}
