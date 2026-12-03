// a hardware input of voicemeeter as SnapshotVoicemeeterInputs saved it, so it can be put back after the audio driver install moved it
use crate::win32::wide;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{PCSTR, PCWSTR};

#[derive(Clone, Debug)]
pub struct VoicemeeterDeviceChoice {
    pub name: String,
    pub driver: String,
}

#[derive(Clone, Debug)]
pub struct VoicemeeterStripDevice {
    pub index: i32,
    pub name: String,
    pub choices: Vec<VoicemeeterDeviceChoice>,
}

#[derive(Clone, Debug)]
pub struct VoicemeeterSnapshot {
    pub dll_path: PathBuf,
    pub strips: Vec<VoicemeeterStripDevice>,
}

// the voicemeeter remote api; the vb-audio sdk header declares every function long, which is 32 bits on windows, and __stdcall
type LoginFn = unsafe extern "system" fn() -> i32;
type LogoutFn = unsafe extern "system" fn() -> i32;
type IsParametersDirtyFn = unsafe extern "system" fn() -> i32;
type GetVoicemeeterTypeFn = unsafe extern "system" fn(*mut i32) -> i32;
type GetParameterStringWFn = unsafe extern "system" fn(*const u8, *mut u16) -> i32;
type SetParameterStringWFn = unsafe extern "system" fn(*const u8, *const u16) -> i32;
type SetParameterFloatFn = unsafe extern "system" fn(*const u8, f32) -> i32;
type GetParameterFloatFn = unsafe extern "system" fn(*const u8, *mut f32) -> i32;
type InputGetDeviceNumberFn = unsafe extern "system" fn() -> i32;
type InputGetDeviceDescWFn = unsafe extern "system" fn(i32, *mut i32, *mut u16, *mut u16) -> i32;

const RESTORE_DRIVER_ORDER: &[&str] = &["wdm", "ks", "mme"];
const PREFIX_MATCH_MIN_CHARS: usize = 12;

const DLL_CANDIDATES: &[&str] = &[
    r"C:\Program Files (x86)\VB\Voicemeeter\VoicemeeterRemote64.dll",
    r"C:\Program Files\VB\Voicemeeter\VoicemeeterRemote64.dll",
];

const DEVICE_SETTLE_TIMEOUT_SECS: f64 = 10.0;

enum LoginError {
    NotRunning,
    Other(String),
}

struct VoicemeeterRemote {
    h_module: HMODULE,
    login_fn: LoginFn,
    logout_fn: LogoutFn,
    is_parameters_dirty_fn: IsParametersDirtyFn,
    get_voicemeeter_type_fn: GetVoicemeeterTypeFn,
    get_parameter_string_w_fn: GetParameterStringWFn,
    set_parameter_string_w_fn: SetParameterStringWFn,
    set_parameter_float_fn: SetParameterFloatFn,
    get_parameter_float_fn: GetParameterFloatFn,
    input_get_device_number_fn: InputGetDeviceNumberFn,
    input_get_device_desc_w_fn: InputGetDeviceDescWFn,
    logged_in: bool,
}

impl VoicemeeterRemote {
    fn open(dll_path: &Path) -> Result<Self, String> {
        let wpath = wide(&dll_path.to_string_lossy());
        let h_module = unsafe { LoadLibraryW(PCWSTR(wpath.as_ptr())) }
            .map_err(|_| format!("could not load {}", dll_path.display()))?;
        if h_module.is_invalid() {
            return Err(format!("could not load {}", dll_path.display()));
        }

        macro_rules! load_fn {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = unsafe { GetProcAddress(h_module, PCSTR(cname.as_ptr() as *const u8)) };
                match ptr {
                    Some(p) => unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(p) },
                    None => {
                        unsafe {
                            let _ = FreeLibrary(h_module);
                        }
                        return Err(format!("missing export {}", $name));
                    }
                }
            }};
        }

        Ok(Self {
            h_module,
            login_fn: load_fn!("VBVMR_Login", LoginFn),
            logout_fn: load_fn!("VBVMR_Logout", LogoutFn),
            is_parameters_dirty_fn: load_fn!("VBVMR_IsParametersDirty", IsParametersDirtyFn),
            get_voicemeeter_type_fn: load_fn!("VBVMR_GetVoicemeeterType", GetVoicemeeterTypeFn),
            get_parameter_string_w_fn: load_fn!("VBVMR_GetParameterStringW", GetParameterStringWFn),
            set_parameter_string_w_fn: load_fn!("VBVMR_SetParameterStringW", SetParameterStringWFn),
            set_parameter_float_fn: load_fn!("VBVMR_SetParameterFloat", SetParameterFloatFn),
            get_parameter_float_fn: load_fn!("VBVMR_GetParameterFloat", GetParameterFloatFn),
            input_get_device_number_fn: load_fn!("VBVMR_Input_GetDeviceNumber", InputGetDeviceNumberFn),
            input_get_device_desc_w_fn: load_fn!("VBVMR_Input_GetDeviceDescW", InputGetDeviceDescWFn),
            logged_in: false,
        })
    }

    fn login(&mut self) -> Result<(), LoginError> {
        let rc = unsafe { (self.login_fn)() };
        if rc == 1 {
            return Err(LoginError::NotRunning);
        }
        if rc != 0 {
            return Err(LoginError::Other(format!(
                "Voicemeeter is not running or not reachable (login={rc})"
            )));
        }
        self.logged_in = true;
        unsafe {
            let _ = (self.is_parameters_dirty_fn)();
        }
        Ok(())
    }

    fn voicemeeter_type(&self) -> Result<i32, String> {
        let mut value = 0i32;
        let rc = unsafe { (self.get_voicemeeter_type_fn)(&mut value) };
        if rc != 0 {
            return Err(format!("Voicemeeter type query failed ({rc})"));
        }
        Ok(value)
    }

    fn ascii_param(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len() + 1);
        for ch in s.chars() {
            out.push(if ch.is_ascii() { ch as u8 } else { b'?' });
        }
        out.push(0);
        out
    }

    fn get_strip_device_name(&self, index: i32) -> String {
        let mut buf = [0u16; 512];
        let param = Self::ascii_param(&format!("Strip[{index}].device.name"));
        let rc = unsafe { (self.get_parameter_string_w_fn)(param.as_ptr(), buf.as_mut_ptr()) };
        if rc != 0 {
            return String::new();
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_string()
    }

    fn get_strip_device_type(&self, index: i32) -> i32 {
        let mut value = 0.0f32;
        let param = Self::ascii_param(&format!("Strip[{index}].device.type"));
        let rc = unsafe { (self.get_parameter_float_fn)(param.as_ptr(), &mut value) };
        if rc != 0 { 0 } else { value as i32 }
    }

    fn input_device_type_name(device_type: i32) -> Option<&'static str> {
        match device_type {
            1 => Some("mme"),
            3 => Some("wdm"),
            4 => Some("ks"),
            _ => None,
        }
    }

    fn driver_to_device_type(driver: &str) -> Option<i32> {
        match driver {
            "mme" => Some(1),
            "wdm" => Some(3),
            "ks" => Some(4),
            _ => None,
        }
    }

    fn input_devices_by_name(&self) -> HashMap<String, HashSet<String>> {
        let mut devices: HashMap<String, HashSet<String>> = HashMap::new();
        let count = unsafe { (self.input_get_device_number_fn)() };
        if count <= 0 {
            return devices;
        }
        for index in 0..count {
            let mut device_type = 0i32;
            let mut name = [0u16; 512];
            let mut hardware_id = [0u16; 512];
            let rc = unsafe {
                (self.input_get_device_desc_w_fn)(
                    index,
                    &mut device_type,
                    name.as_mut_ptr(),
                    hardware_id.as_mut_ptr(),
                )
            };
            if rc != 0 {
                continue;
            }
            let Some(driver) = Self::input_device_type_name(device_type) else {
                continue;
            };
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let clean_name = String::from_utf16_lossy(&name[..len]).trim().to_string();
            if !clean_name.is_empty() {
                devices
                    .entry(clean_name)
                    .or_default()
                    .insert(driver.to_string());
            }
        }
        devices
    }

    fn set_strip_device_choice(&self, strip: &VoicemeeterStripDevice, choice: &VoicemeeterDeviceChoice) -> bool {
        let param = Self::ascii_param(&format!("Strip[{}].Device.{}", strip.index, choice.driver));
        let val = wide(&choice.name);
        let rc = unsafe { (self.set_parameter_string_w_fn)(param.as_ptr(), val.as_ptr()) };
        rc == 0
    }

    fn set_strip_device(&self, strip: &VoicemeeterStripDevice) -> Option<VoicemeeterDeviceChoice> {
        for choice in &strip.choices {
            self.clear_strip_device(strip);
            thread::sleep(Duration::from_millis(200));
            if !self.set_strip_device_choice(strip, choice) {
                continue;
            }
            thread::sleep(Duration::from_millis(500));
            if self.strip_device_matches(strip.index, choice) {
                return Some(choice.clone());
            }
        }
        None
    }

    fn clear_strip_device(&self, strip: &VoicemeeterStripDevice) -> bool {
        let mut cleared = false;
        let empty = wide("");
        for driver in RESTORE_DRIVER_ORDER {
            let param = Self::ascii_param(&format!("Strip[{}].Device.{driver}", strip.index));
            if unsafe { (self.set_parameter_string_w_fn)(param.as_ptr(), empty.as_ptr()) } == 0 {
                cleared = true;
            }
        }
        cleared
    }

    fn wait_for_input_device(&self, strip: &VoicemeeterStripDevice, timeout_seconds: f64) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_seconds);
        while Instant::now() <= deadline {
            let devices = self.input_devices_by_name();
            let any = strip.choices.iter().any(|choice| {
                devices
                    .get(&choice.name)
                    .is_some_and(|drivers| drivers.contains(&choice.driver))
            });
            if any {
                return true;
            }
            thread::sleep(Duration::from_millis(350));
        }
        false
    }

    fn restart_audio_engine(&self) -> bool {
        let param = Self::ascii_param("Command.Restart");
        let rc = unsafe { (self.set_parameter_float_fn)(param.as_ptr(), 1.0f32) };
        rc == 0
    }

    fn strip_device_matches(&self, index: i32, choice: &VoicemeeterDeviceChoice) -> bool {
        let Some(expected_type) = Self::driver_to_device_type(&choice.driver) else {
            return false;
        };
        self.get_strip_device_type(index) == expected_type
            && device_names_match(&self.get_strip_device_name(index), &choice.name)
    }
}

impl Drop for VoicemeeterRemote {
    fn drop(&mut self) {
        if self.logged_in {
            unsafe {
                let _ = (self.logout_fn)();
            }
            self.logged_in = false;
        }
        if !self.h_module.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.h_module);
            }
        }
    }
}

pub fn device_names_match(left: &str, right: &str) -> bool {
    let a = left.trim();
    let b = right.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b
        || (a.chars().count().min(b.chars().count()) >= PREFIX_MATCH_MIN_CHARS
            && (a.starts_with(b) || b.starts_with(a)))
}

fn type_to_physical_strips(vm_type: i32) -> Option<i32> {
    match vm_type {
        1 => Some(2),
        2 => Some(3),
        3 => Some(5),
        _ => None,
    }
}

fn voicemeeter_dll() -> Option<PathBuf> {
    DLL_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

// return verified restore candidates for voicemeeters sometimes truncated device name.
fn input_device_choices(
    selected_name: &str,
    devices: &HashMap<String, HashSet<String>>,
) -> Vec<VoicemeeterDeviceChoice> {
    let name = selected_name.trim();
    let mut result = Vec::new();
    if name.is_empty() {
        return result;
    }

    let mut candidates: Vec<(usize, i32, isize, String, String, String)> = Vec::new();
    for (device_name, drivers) in devices {
        let match_rank = if device_name == name {
            0
        } else if device_names_match(device_name, name) {
            1
        } else {
            continue;
        };

        for (driver_rank, &driver) in RESTORE_DRIVER_ORDER.iter().enumerate() {
            if drivers.contains(driver) {
                candidates.push((
                    driver_rank,
                    match_rank,
                    -(device_name.chars().count() as isize),
                    device_name.to_lowercase(),
                    device_name.clone(),
                    driver.to_string(),
                ));
            }
        }
    }

    candidates.sort_by(|x, y| {
        x.0.cmp(&y.0)
            .then_with(|| x.1.cmp(&y.1))
            .then_with(|| x.2.cmp(&y.2))
            .then_with(|| x.3.cmp(&y.3))
    });

    let mut seen: HashSet<(String, String)> = HashSet::new();
    for c in candidates {
        let key = (c.4.clone(), c.5.clone());
        if !seen.insert(key) {
            continue;
        }
        result.push(VoicemeeterDeviceChoice {
            name: c.4,
            driver: c.5,
        });
    }
    result
}

// capture voicemeeter physical input selections if voicemeeter is running.
pub fn snapshot_voicemeeter_inputs(log: &mut dyn FnMut(&str)) -> Option<VoicemeeterSnapshot> {
    let dll_path = voicemeeter_dll()?;

    let mut strips = Vec::new();
    let mut remote = match VoicemeeterRemote::open(&dll_path) {
        Ok(r) => r,
        Err(e) => {
            log(&format!("warn: Voicemeeter input snapshot skipped: {e}"));
            return None;
        }
    };
    match remote.login() {
        Ok(()) => {}
        Err(LoginError::NotRunning) => return None,
        Err(LoginError::Other(e)) => {
            log(&format!("warn: Voicemeeter input snapshot skipped: {e}"));
            return None;
        }
    }
    let vm_type = match remote.voicemeeter_type() {
        Ok(t) => t,
        Err(e) => {
            log(&format!("warn: Voicemeeter input snapshot skipped: {e}"));
            return None;
        }
    };
    let Some(strip_count) = type_to_physical_strips(vm_type).filter(|&c| c > 0) else {
        log(&format!(
            "warn: unsupported Voicemeeter type {vm_type}; input restore skipped"
        ));
        return None;
    };
    let devices = remote.input_devices_by_name();
    for index in 0..strip_count {
        let name = remote.get_strip_device_name(index);
        if name.is_empty() {
            continue;
        }
        let choices = input_device_choices(&name, &devices);
        if choices.is_empty() {
            log(&format!(
                "warn: Voicemeeter strip {} input '{name}' was not in the device list",
                index + 1
            ));
            continue;
        }
        let first = &choices[0];
        if first.name != name {
            log(&format!(
                "resolved Voicemeeter strip {} input '{name}' -> '{}'",
                index + 1,
                first.name
            ));
        }
        strips.push(VoicemeeterStripDevice {
            index,
            name,
            choices,
        });
    }
    drop(remote);

    if strips.is_empty() {
        return None;
    }
    log(&format!(
        "saved Voicemeeter hardware input selection ({} strip(s))",
        strips.len()
    ));
    Some(VoicemeeterSnapshot { dll_path, strips })
}

// restore previously captured voicemeeter hardware inputs and restart its audio engine.
pub fn restore_voicemeeter_inputs(
    snapshot: Option<&VoicemeeterSnapshot>,
    log: &mut dyn FnMut(&str),
) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    if !snapshot.dll_path.is_file() {
        log("warn: Voicemeeter Remote API DLL disappeared; input restore skipped");
        return false;
    }

    let mut restored = 0usize;
    let mut remote = match VoicemeeterRemote::open(&snapshot.dll_path) {
        Ok(r) => r,
        Err(e) => {
            log(&format!("warn: Voicemeeter input restore failed: {e}"));
            return false;
        }
    };
    match remote.login() {
        Ok(()) => {}
        Err(LoginError::NotRunning) => {
            log("warn: Voicemeeter input restore failed: Voicemeeter is not running");
            return false;
        }
        Err(LoginError::Other(e)) => {
            log(&format!("warn: Voicemeeter input restore failed: {e}"));
            return false;
        }
    }

    for strip in &snapshot.strips {
        if !remote.wait_for_input_device(strip, DEVICE_SETTLE_TIMEOUT_SECS) {
            log(&format!(
                "warn: Voicemeeter input did not reappear in time: {}",
                strip.name
            ));
            continue;
        }
        if let Some(restored_choice) = remote.set_strip_device(strip) {
            restored += 1;
            log(&format!(
                "restored Voicemeeter strip {} -> {}: {}",
                strip.index + 1,
                restored_choice.driver.to_ascii_uppercase(),
                restored_choice.name
            ));
        } else {
            log(&format!(
                "warn: failed to restore Voicemeeter strip {}: {}",
                strip.index + 1,
                strip.name
            ));
        }
    }
    if restored > 0 {
        if remote.restart_audio_engine() {
            log("restarted Voicemeeter audio engine");
        } else {
            log("warn: Voicemeeter audio engine restart request failed");
        }
    }

    restored == snapshot.strips.len()
}
