// the optional virtual display driver older releases could install (device "Virtual Display Driver", driver package MttVDD.inf): its device and its driver package are removed through the setup api of windows, so nothing depends on the language of the output of a tool
use crate::win32::wide;
use replaykit_shared::windows_env;
use std::fs;
use std::path::Path;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_ALLCLASSES, HDEVINFO, INFINFO_INF_NAME_IS_ABSOLUTE, SP_DEVINFO_DATA,
    SP_ORIGINAL_FILE_INFO_W, SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
    SetupGetInfInformationW, SetupUninstallOEMInfW,
};
use windows::Win32::Foundation::{GetLastError, HWND};
use windows::core::{BOOL, PCWSTR};

#[link(name = "setupapi")]
unsafe extern "system" {
    fn SetupQueryInfOriginalFileInformationW(
        inf_information: *const std::ffi::c_void,
        inf_index: u32,
        alternate_platform_info: *const std::ffi::c_void,
        original_file_info: *mut SP_ORIGINAL_FILE_INFO_W,
    ) -> BOOL;
}

const DEVICE_NAME: &str = "Virtual Display Driver";
const DRIVER_INF: &str = "MttVDD.inf";
const SAMPLE_FOLDER: &str = r"C:\IddSampleDriver";
const SUOI_FORCEDELETE: u32 = 1;

#[link(name = "newdev")]
unsafe extern "system" {
    fn DiUninstallDevice(
        hwnd_parent: HWND,
        device_info_set: HDEVINFO,
        device_info_data: *mut SP_DEVINFO_DATA,
        flags: u32,
        need_reboot: *mut BOOL,
    ) -> BOOL;
}

pub fn remove(log: &mut dyn FnMut(&str)) -> bool {
    let (mut ok, devices) = remove_devices(log);
    let (pkg_ok, packages) = remove_driver_packages(log);
    ok &= pkg_ok;
    let sample = Path::new(SAMPLE_FOLDER);
    if sample.is_dir() {
        match fs::remove_dir_all(sample) {
            Ok(()) => log(&format!("removed {SAMPLE_FOLDER}")),
            Err(e) => {
                log(&format!("warn: could not remove {SAMPLE_FOLDER}: {e}"));
                ok = false;
            }
        }
    }
    log(&format!(
        "virtual display driver: checked {devices} device(s) and {packages} driver package(s)"
    ));
    ok
}

fn remove_devices(log: &mut dyn FnMut(&str)) -> (bool, i32) {
    let mut checked_count = 0i32;
    let Ok(set) = (unsafe { SetupDiGetClassDevsW(None, None, None, DIGCF_ALLCLASSES) }) else {
        log(&format!(
            "warn: the device list could not be read ({})",
            unsafe { GetLastError().0 }
        ));
        return (false, 0);
    };
    if set.is_invalid() {
        log(&format!(
            "warn: the device list could not be read ({})",
            unsafe { GetLastError().0 }
        ));
        return (false, 0);
    }

    let mut ok = true;
    let mut buffer = [0u8; 1024];
    let mut index = 0u32;
    loop {
        let mut device = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(set, index, &mut device) }.is_err() {
            break;
        }
        index += 1;
        checked_count += 1;
        // the name device manager shows: the friendly name, or the description from the inf for a device that has none, which is how this driver names its device
        let name = device_text(set, &device, SPDRP_FRIENDLYNAME.0, &mut buffer)
            .or_else(|| device_text(set, &device, SPDRP_DEVICEDESC.0, &mut buffer));
        if name.as_deref() != Some(DEVICE_NAME) {
            continue;
        }
        let mut need_reboot = BOOL(0);
        if unsafe { DiUninstallDevice(HWND::default(), set, &mut device, 0, &mut need_reboot) }
            .as_bool()
        {
            log(&format!("removed device: {DEVICE_NAME}"));
        } else {
            log(&format!(
                "warn: could not remove device {DEVICE_NAME} ({})",
                unsafe { GetLastError().0 }
            ));
            ok = false;
        }
    }
    unsafe {
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    (ok, checked_count)
}

fn device_text(set: HDEVINFO, device: &SP_DEVINFO_DATA, property: u32, buffer: &mut [u8]) -> Option<String> {
    let mut size = 0u32;
    let ok = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            set,
            device,
            windows::Win32::Devices::DeviceAndDriverInstallation::SETUP_DI_REGISTRY_PROPERTY(property),
            None,
            Some(buffer),
            Some(&mut size),
        )
    };
    if ok.is_err() || size < 2 {
        return None;
    }
    let byte_len = (size as usize).min(buffer.len());
    let u16s: Vec<u16> = buffer[..byte_len]
        .as_chunks::<2>().0.iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
    Some(String::from_utf16_lossy(&u16s[..end]))
}

// the driver store keeps each third-party package as oemNN.inf; the name it was installed under is in its original file information
fn remove_driver_packages(log: &mut dyn FnMut(&str)) -> (bool, i32) {
    let mut checked_count = 0i32;
    let inf_dir = windows_env::system_windows_dir().join("INF");
    let entries = match fs::read_dir(&inf_dir) {
        Ok(e) => e,
        Err(e) => {
            log(&format!("warn: driver packages could not be listed: {e}"));
            return (false, 0);
        }
    };
    let mut ok = true;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = fname.to_ascii_lowercase();
        if !lower.starts_with("oem") || !lower.ends_with(".inf") {
            continue;
        }
        checked_count += 1;
        let orig = original_name(&path);
        if !orig
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(DRIVER_INF))
        {
            continue;
        }
        let wpub = wide(fname);
        if unsafe { SetupUninstallOEMInfW(PCWSTR(wpub.as_ptr()), SUOI_FORCEDELETE, None) }.as_bool() {
            log(&format!("removed driver package {fname} ({DRIVER_INF})"));
        } else {
            log(&format!(
                "warn: could not remove driver package {fname} ({})",
                unsafe { GetLastError().0 }
            ));
            ok = false;
        }
    }
    (ok, checked_count)
}

fn original_name(inf_path: &Path) -> Option<String> {
    let winf = wide(&inf_path.to_string_lossy());
    let mut size = 0u32;
    if unsafe {
        SetupGetInfInformationW(
            winf.as_ptr() as *const _,
            INFINFO_INF_NAME_IS_ABSOLUTE,
            None,
            0,
            Some(&mut size),
        )
    }
    .is_err()
        || size == 0
    {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe {
        SetupGetInfInformationW(
            winf.as_ptr() as *const _,
            INFINFO_INF_NAME_IS_ABSOLUTE,
            Some(buf.as_mut_ptr() as *mut _),
            size,
            None,
        )
    }
    .is_err()
    {
        return None;
    }
    let mut original = SP_ORIGINAL_FILE_INFO_W {
        cbSize: std::mem::size_of::<SP_ORIGINAL_FILE_INFO_W>() as u32,
        ..Default::default()
    };
    if !unsafe {
        SetupQueryInfOriginalFileInformationW(
            buf.as_ptr() as *const _,
            0,
            std::ptr::null(),
            &mut original,
        )
    }
    .as_bool()
    {
        return None;
    }
    let end = original
        .OriginalInfName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(original.OriginalInfName.len());
    Some(String::from_utf16_lossy(&original.OriginalInfName[..end]))
}
