use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir.join("../../../../..");
    let generated = repo_root.join("build/cache/generated/helper_shared_values.rs");
    let rnnoise = manifest_dir.join("../../Rnnoise/rnnoise_model.bin");
    let version_json = repo_root.join("ReplayKit/version.json");

    println!("cargo:rerun-if-changed={}", generated.display());
    println!("cargo:rerun-if-changed={}", rnnoise.display());
    println!("cargo:rerun-if-changed={}", version_json.display());

    if !generated.exists() {
        panic!(
            "Missing generated file {}. Run ReplayKit/scripts/sync_shared.ps1 first.",
            generated.display()
        );
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::copy(&generated, out_dir.join("helper_shared_values.rs"))
        .expect("failed to copy helper_shared_values.rs into OUT_DIR");
}
