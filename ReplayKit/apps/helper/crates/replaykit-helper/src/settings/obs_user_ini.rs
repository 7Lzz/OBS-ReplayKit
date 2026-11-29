// reads and writes single keys of OBS's user.ini (%APPDATA%\obs-studio\user.ini) through obs_ini,
// keeping every other line as OBS wrote it
use crate::shared::obs_ini;
use crate::state::constants;
use std::fs;
use std::io;
use std::path::PathBuf;

pub fn path() -> PathBuf {
    constants::obs_config_dir().join("user.ini")
}

// returns the value of section/key, or None when the file, section, or key is missing
pub fn read(section: &str, key: &str) -> Option<String> {
    let ini = path();
    if !ini.is_file() {
        return None;
    }
    let text = fs::read_to_string(&ini).ok()?;
    obs_ini::get(&text, section, key)
}

// sets section/key, or removes the key when value is empty; a missing section is added at the end
pub fn set(section: &str, key: &str, value: &str) -> io::Result<()> {
    let ini = path();
    let text = if ini.is_file() {
        fs::read_to_string(&ini).unwrap_or_default()
    } else {
        String::new()
    };
    let next = if value.is_empty() {
        obs_ini::remove(&text, section, key)
    } else {
        obs_ini::set(&text, section, key, value)
    };
    if next != text {
        if let Some(parent) = ini.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&ini, next.as_bytes())?;
    }
    Ok(())
}
