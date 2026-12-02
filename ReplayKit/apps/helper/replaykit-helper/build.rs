use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rnnoise = manifest_dir.join("rnnoise/rnnoise_model.bin");
    let version_json = manifest_dir.join("../../../version.json");

    println!("cargo:rerun-if-changed={}", rnnoise.display());
    println!("cargo:rerun-if-changed={}", version_json.display());
}
