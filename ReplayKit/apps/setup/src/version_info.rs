// the release version is set only in ReplayKit/version.json: build.rs reads it and stamps it onto this binary as REPLAYKIT_VERSION
pub const VERSION: &str = env!("REPLAYKIT_VERSION");

pub fn version() -> &'static str {
    assert!(!VERSION.is_empty(), "setup was built without its version");
    VERSION
}
