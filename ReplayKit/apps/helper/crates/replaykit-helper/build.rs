use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir.join("../../../../..");
    let rnnoise = manifest_dir.join("../../Rnnoise/rnnoise_model.bin");
    let version_json = repo_root.join("ReplayKit/version.json");

    println!("cargo:rerun-if-changed={}", rnnoise.display());
    println!("cargo:rerun-if-changed={}", version_json.display());
}
