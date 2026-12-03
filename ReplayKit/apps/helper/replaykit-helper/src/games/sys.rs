// the windows reads the game finders share: registry keys in either view, the known folders and the fixed drives
use std::path::PathBuf;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_EXPAND_SZ, REG_SAM_FLAGS, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
use windows::core::{GUID, PCWSTR, PWSTR};

#[derive(Clone, Copy)]
pub enum Hive {
    LocalMachine,
    CurrentUser,
}

#[derive(Clone, Copy)]
pub enum View {
    Default,
    Bits64,
    Bits32,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn sam(view: View) -> REG_SAM_FLAGS {
    match view {
        View::Default => KEY_READ,
        View::Bits64 => KEY_READ | KEY_WOW64_64KEY,
        View::Bits32 => KEY_READ | KEY_WOW64_32KEY,
    }
}

pub fn open(hive: Hive, view: View, path: &str) -> Option<Key> {
    let root = match hive {
        Hive::LocalMachine => HKEY_LOCAL_MACHINE,
        Hive::CurrentUser => HKEY_CURRENT_USER,
    };
    let mut out = HKEY::default();
    let w = wide(path);
    let rc = unsafe { RegOpenKeyExW(root, PCWSTR(w.as_ptr()), Some(0), sam(view), &mut out) };
    if rc == ERROR_SUCCESS { Some(Key(out)) } else { None }
}

impl Key {
    pub fn sub(&self, name: &str, view: View) -> Option<Key> {
        let mut out = HKEY::default();
        let w = wide(name);
        let rc = unsafe { RegOpenKeyExW(self.0, PCWSTR(w.as_ptr()), Some(0), sam(view), &mut out) };
        if rc == ERROR_SUCCESS { Some(Key(out)) } else { None }
    }

    // a string value, or none when it is missing or not text
    pub fn string(&self, name: &str) -> Option<String> {
        let w = wide(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        let rc = unsafe { RegQueryValueExW(self.0, PCWSTR(w.as_ptr()), None, Some(&mut kind), None, Some(&mut size)) };
        if rc != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) || size > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; size as usize + 2];
        let mut size2 = size;
        let rc = unsafe { RegQueryValueExW(self.0, PCWSTR(w.as_ptr()), None, Some(&mut kind), Some(buf.as_mut_ptr()), Some(&mut size2)) };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let units: Vec<u16> = buf[..size2 as usize].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        Some(if kind == REG_EXPAND_SZ { expand_env_vars(&text) } else { text })
    }

    pub fn sub_key_names(&self, limit: usize) -> Vec<String> {
        let mut names = Vec::new();
        let mut index = 0u32;
        loop {
            if names.len() >= limit {
                break;
            }
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            let rc = unsafe { RegEnumKeyExW(self.0, index, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None) };
            if rc != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        }
        names
    }
}

fn expand_env_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty()
                && let Ok(val) = std::env::var(var)
            {
                out.push_str(&val);
                rest = &after[end + 1..];
                continue;
            }
            out.push('%');
            out.push_str(var);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

// the roots of the fixed drives, without their trailing separator
pub fn fixed_drives() -> Vec<String> {
    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let w = wide(&root);
        if unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) } == DRIVE_FIXED && std::fs::metadata(&root).is_ok() {
            out.push(format!("{letter}:"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_vars_replaces_known_and_keeps_unknown() {
        let expanded = expand_env_vars(r"%SystemRoot%\__NO_SUCH_VAR_RK_123%\bin");
        assert!(expanded.ends_with(r"\__NO_SUCH_VAR_RK_123%\bin") || expanded.contains("__NO_SUCH_VAR_RK_123%"));
        if let Ok(sr) = std::env::var("SystemRoot") {
            assert!(expanded.starts_with(&sr));
        }
        assert_eq!(expand_env_vars("plain%unterminated"), "plain%unterminated");
    }
}
