use std::path::PathBuf;

fn parse_version_parts(ver: &str) -> [u16; 4] {
    let mut parts = [0u16; 4];
    for (idx, seg) in ver.split('.').take(4).enumerate() {
        if let Ok(n) = seg.parse::<u16>() {
            parts[idx] = n;
        }
    }
    parts
}

fn main() {
    println!("cargo:rerun-if-env-changed=REPLAYKIT_OBS_HOST_VERSION");
    println!("cargo:rerun-if-env-changed=REPLAYKIT_OBS_BROWSER_ROLE_PATH");
    println!("cargo:rerun-if-env-changed=REPLAYKIT_OBS_ICON");
    println!("cargo:rerun-if-changed=host.manifest");

    let host_version =
        std::env::var("REPLAYKIT_OBS_HOST_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let role_path = std::env::var("REPLAYKIT_OBS_BROWSER_ROLE_PATH")
        .unwrap_or_else(|_| "../../../core/obs-browser/obs-browser-role.dll".to_string());

    println!("cargo:rustc-env=OBS_HOST_VERSION={host_version}");
    println!("cargo:rustc-env=OBS_BROWSER_ROLE_PATH={role_path}");
    println!("cargo:rustc-link-arg=/EXPORT:ProcessHostVersion");

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let manifest = manifest_dir.join("host.manifest");
    let fallback_icon = manifest_dir.join("../../resources/icons/replaykit.ico");
    let icon_path = std::env::var("REPLAYKIT_OBS_ICON")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| fallback_icon.is_file().then_some(fallback_icon));

    let [maj, min, pat, rev] = parse_version_parts(&host_version);
    let packed = ((maj as u64) << 48) | ((min as u64) << 32) | ((pat as u64) << 16) | (rev as u64);

    let mut res = winresource::WindowsResource::new();
    if let Some(ref icon) = icon_path {
        println!("cargo:rerun-if-changed={}", icon.display());
        res.set_icon(icon.to_str().unwrap());
    }
    if manifest.is_file() {
        res.set_manifest_file(manifest.to_str().unwrap());
    }
    res.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
    res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    res.set("CompanyName", "OBS");
    res.set("FileDescription", "OBS Studio");
    res.set("FileVersion", &host_version);
    res.set("InternalName", "obs");
    res.set("OriginalFilename", "obs");
    res.set("ProductName", "OBS Studio");
    res.set("ProductVersion", &host_version);
    res.set(
        "Comments",
        "Free and open source software for video recording and live streaming",
    );
    res.set("LegalCopyright", "(C) Lain Bailey");

    if let Err(e) = res.compile() {
        panic!("failed to compile process-host windows resources: {e}");
    }
}
