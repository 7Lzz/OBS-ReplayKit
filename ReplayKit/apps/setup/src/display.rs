// detect windows displays in the format obss monitor_capture source uses (\\?\DISPLAY#<edid-model>#...#{class-guid}). produced by EnumDisplayDevicesW with EDD_GET_DEVICE_INTERFACE_NAME against the adapter device name from GetMonitorInfoExW.
use crate::win32;
use replaykit_shared::windows_env;
use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
use windows::core::PCWSTR;

const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 0x0000_0001;

#[derive(Clone, Debug)]
pub struct DisplayInfo {
    pub is_primary: bool,
    // e.g. \\.\display1 -- the gdi adapter device name
    #[allow(dead_code)]
    pub adapter: String,
    // e.g. \\?\display#msi3cd7#5&...#{guid} -- obss monitor_id
    pub device_id: String,
    pub width: i32,
    pub height: i32,
}

fn wide_buf_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

pub fn adapter_registry_paths() -> Vec<String> {
    const PREFIX: &str = r"\Registry\Machine\";
    let mut out = Vec::new();
    for index in 0u32.. {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        let key = wide_buf_to_string(&device.DeviceKey);
        if (device.StateFlags.0 & 8) == 0
            && key.len() >= PREFIX.len()
            && key[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
        {
            out.push(key[PREFIX.len()..].to_string());
        }
    }
    out
}

// every active display, primary first.
pub fn list_displays() -> Vec<DisplayInfo> {
    let mut displays = Vec::new();
    for monitor in windows_env::list_monitors().unwrap_or_default() {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let wdev = win32::wide(&monitor.device);
        let identified = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(wdev.as_ptr()),
                0,
                &mut dd,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        }
        .as_bool();
        let dev_id = wide_buf_to_string(&dd.DeviceID);
        let device_id = if identified && !dev_id.trim().is_empty() {
            dev_id
        } else {
            monitor.device.clone()
        };
        displays.push(DisplayInfo {
            is_primary: monitor.primary,
            adapter: monitor.device,
            device_id,
            width: monitor.bounds.width,
            height: monitor.bounds.height,
        });
    }
    displays.sort_by_key(|d| !d.is_primary);
    displays
}

// the users primary monitor, or None if no display is reachable.
pub fn primary_display() -> Option<DisplayInfo> {
    list_displays().into_iter().find(|d| d.is_primary)
}
