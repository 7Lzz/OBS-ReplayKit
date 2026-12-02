// active displays as OBS Display Capture knows them: monitor_device_path is the \\?\DISPLAY#...
// path OBS keeps as monitor_id, and the friendly name is what its own list shows
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

#[derive(Clone, Debug)]
pub struct DisplayEntry {
    pub id: String,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

const QDC_ONLY_ACTIVE_PATHS: u32 = 0x2;
const DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME: i32 = 2;
const DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Luid {
    low_part: u32,
    high_part: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigPathSourceInfo {
    adapter_id: Luid,
    id: u32,
    mode_info_idx: u32,
    status_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigRational {
    numerator: u32,
    denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigPathTargetInfo {
    adapter_id: Luid,
    id: u32,
    mode_info_idx: u32,
    output_technology: u32,
    rotation: u32,
    scaling: u32,
    refresh_rate: DisplayConfigRational,
    scan_line_ordering: u32,
    target_available: i32,
    status_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigPathInfo {
    source_info: DisplayConfigPathSourceInfo,
    target_info: DisplayConfigPathTargetInfo,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PointL {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigSourceMode {
    width: u32,
    height: u32,
    pixel_format: u32,
    position: PointL,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayConfigModeInfo {
    info_type: i32,
    id: u32,
    adapter_id: Luid,
    source_mode: DisplayConfigSourceMode,
    _union_pad: [u8; 28],
}

impl Default for DisplayConfigModeInfo {
    fn default() -> Self {
        Self {
            info_type: 0,
            id: 0,
            adapter_id: Luid::default(),
            source_mode: DisplayConfigSourceMode::default(),
            _union_pad: [0u8; 28],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayConfigDeviceInfoHeader {
    info_type: i32,
    size: u32,
    adapter_id: Luid,
    id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayConfigTargetDeviceName {
    header: DisplayConfigDeviceInfoHeader,
    flags: u32,
    output_technology: u32,
    edid_manufacture_id: u16,
    edid_product_code_id: u16,
    connector_instance: u32,
    monitor_friendly_device_name: [u16; 64],
    monitor_device_path: [u16; 128],
}

impl Default for DisplayConfigTargetDeviceName {
    fn default() -> Self {
        Self {
            header: DisplayConfigDeviceInfoHeader::default(),
            flags: 0,
            output_technology: 0,
            edid_manufacture_id: 0,
            edid_product_code_id: 0,
            connector_instance: 0,
            monitor_friendly_device_name: [0u16; 64],
            monitor_device_path: [0u16; 128],
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDisplayConfigBufferSizes(
        flags: u32,
        num_path_array_elements: *mut u32,
        num_mode_info_array_elements: *mut u32,
    ) -> i32;
    fn QueryDisplayConfig(
        flags: u32,
        num_path_array_elements: *mut u32,
        path_array: *mut DisplayConfigPathInfo,
        num_mode_info_array_elements: *mut u32,
        mode_info_array: *mut DisplayConfigModeInfo,
        current_topology_id: *mut core::ffi::c_void,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(request_packet: *mut DisplayConfigTargetDeviceName) -> i32;
}

fn wide_slice_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..end]).to_string_lossy().into_owned()
}

pub fn active() -> Vec<DisplayEntry> {
    let mut list = Vec::new();
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) };
    if rc != 0 || path_count == 0 {
        return list;
    }
    let mut paths = vec![DisplayConfigPathInfo::default(); path_count as usize];
    let mut modes = vec![DisplayConfigModeInfo::default(); mode_count as usize];
    let rc = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return list;
    }
    let mut seen: HashSet<String> = HashSet::new();
    for path in paths.iter().take(path_count as usize) {
        let mut name = DisplayConfigTargetDeviceName::default();
        name.header.info_type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        name.header.size = std::mem::size_of::<DisplayConfigTargetDeviceName>() as u32;
        name.header.adapter_id = path.target_info.adapter_id;
        name.header.id = path.target_info.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut name) } != 0 {
            continue;
        }
        let dev_path = wide_slice_to_string(&name.monitor_device_path);
        if dev_path.trim().is_empty() {
            continue;
        }
        if !seen.insert(dev_path.to_ascii_lowercase()) {
            continue;
        }
        let friendly = wide_slice_to_string(&name.monitor_friendly_device_name);
        let label = if friendly.trim().is_empty() {
            format!("Display {}", list.len() + 1)
        } else {
            friendly
        };
        let mut entry = DisplayEntry {
            id: dev_path,
            name: label,
            width: 0,
            height: 0,
            primary: false,
        };
        let mode_idx = path.source_info.mode_info_idx as usize;
        if mode_idx < mode_count as usize && modes[mode_idx].info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            let sm = modes[mode_idx].source_mode;
            entry.width = sm.width as i32;
            entry.height = sm.height as i32;
            // the primary display is the one whose desktop starts at 0,0
            entry.primary = sm.position.x == 0 && sm.position.y == 0;
        }
        list.push(entry);
    }
    list
}

pub fn primary() -> Option<DisplayEntry> {
    active().into_iter().find(|e| e.primary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_config_struct_sizes_match_win32_abi() {
        assert_eq!(std::mem::size_of::<DisplayConfigPathInfo>(), 72);
        assert_eq!(std::mem::size_of::<DisplayConfigModeInfo>(), 64);
        assert_eq!(std::mem::size_of::<DisplayConfigTargetDeviceName>(), 420);
    }
}
