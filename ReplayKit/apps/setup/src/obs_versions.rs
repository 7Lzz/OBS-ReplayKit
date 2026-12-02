// the obs versions replaykit supports, read from assets/obs-versions.json bundled in this exe: per line of obs releases (from its first version up to where the next line starts) the build it was tested on and where it loads plugins from. every bundled plugin is one build for all lines, and verify_obs_versions.ps1 checks that at build time, so a new obs release is supported by adding its line there, never by code here
use crate::config;
use crate::error::SetupError;
use crate::setup_locale;
use crate::win32;
use regex::Regex;
use serde_json::{Map, Value};
use std::fmt;
use std::fs;
use std::sync::OnceLock;

pub const MANIFEST_NAME: &str = "obs-versions.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObsVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl fmt::Display for ObsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Clone, Debug)]
pub struct ObsDownload {
    pub url: String,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct ObsLine {
    pub from: ObsVersion,
    pub tested: ObsVersion,
    pub installer: ObsDownload,
    #[allow(dead_code)]
    pub portable: ObsDownload,
    // legacy obs loads a plugin from plugins\<name>\bin\64bit, obs 33 first from plugins\<name> itself and marks the other one legacy
    pub modern_plugins: bool,
}

struct LoadedManifest {
    lines: Vec<ObsLine>,
    install: ObsLine,
}

static MANIFEST: OnceLock<Result<LoadedManifest, SetupError>> = OnceLock::new();

fn load() -> Result<&'static LoadedManifest, SetupError> {
    MANIFEST
        .get_or_init(|| {
            let path = config::assets_dir()?.join(MANIFEST_NAME);
            let raw = fs::read_to_string(&path).map_err(|e| {
                SetupError::new(
                    setup_locale::message("setup.theObsVersionListCouldNotBeRead", &[]),
                    format!("The bundled {MANIFEST_NAME} could not be read: {e}"),
                )
            })?;
            let val: Value = serde_json::from_str(&raw).map_err(|e| {
                SetupError::new(
                    setup_locale::message("setup.theObsVersionListCouldNotBeRead", &[]),
                    format!("The bundled {MANIFEST_NAME} could not be read: {e}"),
                )
            })?;
            let Some(root) = val.as_object() else {
                return Err(bad("root is not an object"));
            };
            read_manifest(root)
        })
        .as_ref()
        .map_err(Clone::clone)
}

// every line, oldest first
pub fn lines() -> Result<&'static [ObsLine], SetupError> {
    Ok(&load()?.lines)
}

// the newest line, whose tested version a new install gets and an older obs is updated to
pub fn install_line() -> Result<&'static ObsLine, SetupError> {
    Ok(&load()?.install)
}

// the line the installed obs belongs to, None when there is no obs; an obs older than every line counts as the oldest, since the install flow brings it up to install_line first
pub fn current_line() -> Result<Option<&'static ObsLine>, SetupError> {
    let Some(v) = installed_version() else {
        return Ok(None);
    };
    Ok(Some(for_version(v)?))
}

pub fn for_version(version: ObsVersion) -> Result<&'static ObsLine, SetupError> {
    let list = lines()?;
    let mut found = &list[0];
    for line in list {
        if version >= line.from {
            found = line;
        }
    }
    Ok(found)
}

// every plugin and the process host are laid out and built for this one version, so nothing of replaykit is installed into any other
pub fn is_installed_supported() -> Result<bool, SetupError> {
    Ok(installed_version() == Some(install_line()?.tested))
}

// the version of the obs64.exe of the obs install, as major.minor.patch
pub fn installed_version() -> Option<ObsVersion> {
    let exe = config::obs_exe_from_root(config::programfiles_obs_dir());
    if !exe.is_file() {
        return None;
    }
    let raw = win32::file_version_string(&exe)?;
    parse_version(&raw, true).ok()
}

pub fn parse_version(text: &str, allow_revision: bool) -> Result<ObsVersion, String> {
    let pat = if allow_revision {
        r"^(\d{1,4})\.(\d{1,4})\.(\d{1,4})(?:\.\d{1,6})?$"
    } else {
        r"^(\d{1,4})\.(\d{1,4})\.(\d{1,4})$"
    };
    let re = Regex::new(pat).unwrap();
    let Some(caps) = re.captures(text) else {
        return Err(format!("Not an OBS version: {text}"));
    };
    Ok(ObsVersion {
        major: caps[1].parse().map_err(|_| format!("Not an OBS version: {text}"))?,
        minor: caps[2].parse().map_err(|_| format!("Not an OBS version: {text}"))?,
        patch: caps[3].parse().map_err(|_| format!("Not an OBS version: {text}"))?,
    })
}

fn read_manifest(root: &Map<String, Value>) -> Result<LoadedManifest, SetupError> {
    let Some(arr) = root.get("lines").and_then(Value::as_array) else {
        return Err(bad("it lists no lines"));
    };
    let mut parsed: Vec<ObsLine> = Vec::new();
    for token in arr {
        let Some(entry) = token.as_object() else {
            return Err(bad("a line is not an object"));
        };
        let from = parse_version(&text_field(entry, "from")?, false)
            .map_err(|e| bad(e.trim_end_matches('.')))?;
        let tested = parse_version(&text_field(entry, "tested")?, false)
            .map_err(|e| bad(e.trim_end_matches('.')))?;
        let line = ObsLine {
            from,
            tested,
            installer: read_download(entry, "installer")?,
            portable: read_download(entry, "portable")?,
            modern_plugins: parse_layout(entry.get("pluginLayout").and_then(Value::as_str))?,
        };
        if line.tested < line.from {
            return Err(bad(&format!("line {} was tested on an older version", line.from)));
        }
        if let Some(prev) = parsed.last() {
            if line.from <= prev.from {
                return Err(bad("lines are not in order"));
            }
            if line.from <= prev.tested {
                return Err(bad(&format!(
                    "line {} starts before the previous line was tested",
                    line.from
                )));
            }
        }
        parsed.push(line);
    }
    if parsed.is_empty() {
        return Err(bad("it lists no lines"));
    }
    let install = parsed.last().unwrap().clone();
    Ok(LoadedManifest { lines: parsed, install })
}

// the window says the list is broken, and the setup log keeps what is wrong with it
fn bad(why: &str) -> SetupError {
    SetupError::new(
        setup_locale::message("setup.theObsVersionListIsInvalid", &[]),
        format!("The bundled {MANIFEST_NAME} is invalid: {why}."),
    )
}

fn text_field(entry: &Map<String, Value>, name: &str) -> Result<String, SetupError> {
    let val = entry.get(name).and_then(Value::as_str).unwrap_or("");
    if val.trim().is_empty() {
        return Err(bad(&format!("{name} is missing")));
    }
    Ok(val.to_string())
}

fn sha256_of(entry: &Map<String, Value>) -> Result<String, SetupError> {
    let val = text_field(entry, "sha256")?;
    let ok = val.len() == 64 && val.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(val)
    } else {
        Err(bad("a sha256 is not 64 lowercase hex digits"))
    }
}

fn parse_layout(value: Option<&str>) -> Result<bool, SetupError> {
    match value {
        Some("modern") => Ok(true),
        Some("legacy") => Ok(false),
        _ => Err(bad("a layout is neither legacy nor modern")),
    }
}

// only official obs release downloads are allowed, so the manifest can never point the elevated installer at another host
fn read_download(line: &Map<String, Value>, name: &str) -> Result<ObsDownload, SetupError> {
    let Some(entry) = line.get(name).and_then(Value::as_object) else {
        return Err(bad(&format!("{name} is missing")));
    };
    let url = text_field(entry, "url")?;
    let re = Regex::new(
        r"^https://github\.com/obsproject/obs-studio/releases/download/[0-9A-Za-z.\-]+/[0-9A-Za-z.\-]+\.(exe|zip)$",
    )
    .unwrap();
    if !re.is_match(&url) {
        return Err(bad(&format!("{name} is not an obs release download")));
    }
    Ok(ObsDownload {
        url,
        sha256: sha256_of(entry)?,
    })
}
