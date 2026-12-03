use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_version_json(path: &Path) -> (String, [u16; 4]) {
    let raw = fs::read_to_string(path).expect("failed to read ReplayKit/version.json");
    let key = "\"version\"";
    let after = raw
        .find(key)
        .and_then(|i| {
            raw[i + key.len()..]
                .find(':')
                .map(|j| &raw[i + key.len() + j + 1..])
        })
        .expect("missing version field in ReplayKit/version.json");
    let q1 = after
        .find('"')
        .expect("missing opening quote in version.json");
    let rest = &after[q1 + 1..];
    let q2 = rest
        .find('"')
        .expect("missing closing quote in version.json");
    let ver = rest[..q2].trim().to_string();
    let mut parts = [0u16; 4];
    for (idx, seg) in ver.split('.').take(4).enumerate() {
        parts[idx] = seg
            .parse::<u16>()
            .expect("invalid version number in version.json");
    }
    (ver, parts)
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> &'a str {
    let needle = format!(" {name}=\"");
    let start = tag
        .find(&needle)
        .unwrap_or_else(|| panic!("_share-motion.html shader script is missing {name}"));
    let rest = &tag[start + needle.len()..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("_share-motion.html attribute {name} has no closing quote"));
    &rest[..end]
}

fn parse_positive_int(value: &str, name: &str) -> u64 {
    if value.is_empty() || value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        panic!("_share-motion.html needs a whole number of seconds in {name}, got '{value}'");
    }
    value
        .parse::<u64>()
        .unwrap_or_else(|_| panic!("invalid integer in {name}: '{value}'"))
}

fn generate_share_motion(motion_path: &Path, out_dir: &Path) -> u64 {
    let html = fs::read_to_string(motion_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", motion_path.display()));
    let open = html
        .find("<script")
        .expect("_share-motion.html holds no <script> tag");
    let after_open = &html[open + "<script".len()..];
    let tag_end = after_open
        .find('>')
        .expect("_share-motion.html <script> tag is not closed");
    let tag = &after_open[..tag_end];
    let body_rest = &after_open[tag_end + 1..];
    let close = body_rest
        .find("</script>")
        .expect("_share-motion.html holds no closing </script>");
    let body = &body_rest[..close];

    let turn = parse_positive_int(
        extract_attr(tag, "data-turn-seconds"),
        "data-turn-seconds",
    );
    let shine = parse_positive_int(
        extract_attr(tag, "data-shine-seconds"),
        "data-shine-seconds",
    );
    let loop_secs = parse_positive_int(
        extract_attr(tag, "data-loop-seconds"),
        "data-loop-seconds",
    );
    let mask_range = extract_attr(tag, "data-mask-range");
    if !mask_range.starts_with("0.")
        || mask_range.len() < 3
        || !mask_range[2..].bytes().all(|b| b.is_ascii_digit())
    {
        panic!(
            "_share-motion.html needs the swirl mask range as a fraction in data-mask-range, got '{mask_range}'"
        );
    }
    if !loop_secs.is_multiple_of(turn) || !loop_secs.is_multiple_of(shine) {
        panic!(
            "data-loop-seconds must hold a whole number of turns and of shine slots, or the motion jumps where the clock wraps"
        );
    }

    // static, since a global hlsl const without it is a constant buffer value that nothing fills and reads as 0
    let generated = format!(
        "static const float SwirlTurnSeconds = {turn}.0;\n\
         static const float ShineInterval = {shine}.0;\n\
         static const float SwirlLoopSeconds = {loop_secs}.0;\n\
         static const float SwirlMaskRange = {mask_range};\n\
         {body}"
    );
    let out_file = out_dir.join("share_motion.hlsl");
    fs::write(&out_file, generated.as_bytes())
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_file.display()));
    loop_secs
}

fn find_fxc() -> PathBuf {
    if let Ok(output) = Command::new("where").arg("fxc.exe").output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(first) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
            let p = PathBuf::from(first);
            if p.is_file() {
                return p;
            }
        }
    }
    // fall back to the newest Windows 10/11 SDK on disk so `cargo test` works outside vcvars
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_bin) {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("fxc.exe"))
            .filter(|p| p.is_file())
            .collect();
        candidates.sort();
        if let Some(newest) = candidates.pop() {
            return newest;
        }
    }
    panic!("fxc.exe not found on PATH or under Windows Kits 10; install the Windows SDK");
}

fn compile_shaders(fxc: &Path, shader_src: &Path, out_dir: &Path) {
    // compiled with warnings as errors so a shader mistake fails the build instead of drawing wrong on the stream
    for (entry, profile) in [
        ("VsMain", "vs_4_0"),
        ("PsMain", "ps_4_0"),
        ("PsGround", "ps_4_0"),
    ] {
        let out_cso = out_dir.join(format!("{entry}.cso"));
        let status = Command::new(fxc)
            .args(["/nologo", "/WX", "/O3", "/T", profile, "/E", entry, "/I"])
            .arg(out_dir)
            .arg("/Fo")
            .arg(&out_cso)
            .arg(shader_src)
            .status()
            .unwrap_or_else(|e| panic!("failed to run fxc.exe for {entry}: {e}"));
        if !status.success() {
            panic!("fxc.exe failed compiling {entry} ({profile})");
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let shader_src = manifest_dir.join("src/share.hlsl");
    let motion_html = manifest_dir.join("../../ui/partials/_share-motion.html");
    let icon = manifest_dir.join("../../resources/icons/replaykit.ico");
    let swirl = manifest_dir.join("../../resources/icons/share/obs-swirl-mask.png");
    let manifest = manifest_dir.join("share-window.manifest");
    let version_json = manifest_dir.join("../../version.json");

    // version.json is intentionally not a rerun trigger: a release that leaves the share window alone keeps the previous exe so updates do not cut the stream
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", shader_src.display());
    println!("cargo:rerun-if-changed={}", motion_html.display());
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", swirl.display());
    println!("cargo:rerun-if-changed={}", manifest.display());

    let loop_secs = generate_share_motion(&motion_html, &out_dir);
    println!("cargo:rustc-env=SHARE_MOTION_LOOP_SECONDS={loop_secs}.0");

    let fxc = find_fxc();
    compile_shaders(&fxc, &shader_src, &out_dir);

    let (ver_str, [maj, min, pat, rev]) = parse_version_json(&version_json);
    println!("cargo:rustc-env=REPLAYKIT_VERSION={ver_str}");

    let four_part = format!("{maj}.{min}.{pat}.{rev}");
    let packed = ((maj as u64) << 48) | ((min as u64) << 32) | ((pat as u64) << 16) | (rev as u64);

    let mut res = winresource::WindowsResource::new();
    if icon.exists() {
        res.set_icon_with_id(icon.to_str().unwrap(), "1");
    }
    if manifest.exists() {
        res.set_manifest_file(manifest.to_str().unwrap());
    }
    res.set_version_info(winresource::VersionInfo::FILEVERSION, packed);
    res.set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed);
    res.set("CompanyName", "OBS ReplayKit");
    res.set("FileDescription", "OBS ReplayKit Share Window");
    res.set("FileVersion", &four_part);
    res.set("InternalName", "ReplayKitShare");
    res.set("OriginalFilename", "ReplayKitShare.exe");
    res.set("ProductName", "OBS ReplayKit");
    res.set("ProductVersion", &ver_str);
    if let Err(e) = res.compile() {
        panic!("failed to compile windows resources: {e}");
    }
}
