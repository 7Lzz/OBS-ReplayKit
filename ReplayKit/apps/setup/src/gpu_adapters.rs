// the setup half of shared gpu detection: where the adapter rows come from in the installer. one row per installed display adapter, read from the registry via active display adapter paths. DriverDesc is the same marketing string wmis Name returns; qwMemorySize (REG_QWORD, newer drivers) or MemorySize (older) is the vram. returns [] on any failure.
use crate::display;
use crate::win32;
use replaykit_shared::gpu_encoder::{self, GpuInfo};
use std::collections::HashSet;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

pub fn query_video_controllers() -> Vec<(String, i64, String)> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for path in display::adapter_registry_paths() {
        if !seen.insert(path.to_ascii_lowercase()) {
            continue;
        }
        let Some(h) = win32::reg_open_read(HKEY_LOCAL_MACHINE, &path, 0) else {
            continue;
        };
        let _g = win32::RegKeyGuard(h);
        let Some(name) = gpu_encoder::reg_query_string(h, "DriverDesc") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let ram = gpu_encoder::reg_query_vram(h);
        let driver = gpu_encoder::reg_query_string(h, "DriverVersion").unwrap_or_default();
        result.push((name, ram, driver));
    }
    result
}

pub fn list_gpus() -> Vec<GpuInfo> {
    gpu_encoder::list_gpus_from_rows(query_video_controllers())
}

pub fn primary_gpu() -> Option<GpuInfo> {
    list_gpus().into_iter().next()
}
