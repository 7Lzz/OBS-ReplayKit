use std::path::PathBuf;

fn parse_version_json(path: &std::path::Path) -> (String, [u16; 4]) {
    let raw = std::fs::read_to_string(path).expect("failed to read ReplayKit/version.json");
    let key = "\"version\"";
    let after = raw
        .find(key)
        .and_then(|i| raw[i + key.len()..].find(':').map(|j| &raw[i + key.len() + j + 1..]))
        .expect("missing version field in ReplayKit/version.json");
    let q1 = after.find('"').expect("missing opening quote in version.json");
    let rest = &after[q1 + 1..];
    let q2 = rest.find('"').expect("missing closing quote in version.json");
    let ver = rest[..q2].trim().to_string();
    let mut parts = [0u16; 4];
    for (idx, seg) in ver.split('.').take(4).enumerate() {
        parts[idx] = seg.parse::<u16>().expect("invalid version number in version.json");
    }
    (ver, parts)
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../helper/obs-replaykit.ico");
    let manifest = manifest_dir.join("app.manifest");
    let version_json = manifest_dir.join("../../version.json");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-changed={}", version_json.display());

    let (ver_str, [maj, min, pat, rev]) = parse_version_json(&version_json);
    // the release version is set only in ReplayKit/version.json and stamped onto this binary here
    println!("cargo:rustc-env=REPLAYKIT_VERSION={ver_str}");

    let four_part = format!("{maj}.{min}.{pat}.{rev}");
    let packed = ((maj as u64) << 48) | ((min as u64) << 32) | ((pat as u64) << 16) | (rev as u64);

    let mut res = winresource::WindowsResource::new();
    if icon.exists() {
        res.set_icon(icon.to_str().unwrap());
    }
    // omit requireAdministrator in debug so `cargo test` runs un-elevated; release and dist installer builds always embed app.manifest
    let profile = std::env::var("PROFILE").unwrap_or_default();
    if profile != "debug" && manifest.exists() {
        res.set_manifest_file(manifest.to_str().unwrap());
    }
    res.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
    res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    res.set("FileVersion", &four_part);
    res.set("ProductVersion", &ver_str);
    res.set("ProductName", "OBS ReplayKit");
    res.set("FileDescription", "OBS ReplayKit installer and updater");
    res.set("CompanyName", "OBS ReplayKit");
    res.set("LegalCopyright", "Copyright (c) OBS ReplayKit contributors");
    if let Err(e) = res.compile() {
        panic!("failed to compile windows resources: {e}");
    }
}
