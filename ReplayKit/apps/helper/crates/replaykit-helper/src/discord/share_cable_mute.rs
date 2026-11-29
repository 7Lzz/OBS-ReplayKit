// unmutes obs and share window sessions on the share cable render device
use crate::discord::share_window;
use crate::log;
use crate::state::constants;
use crate::win32;
use windows::Win32::Media::Audio::{
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{Interface, PCWSTR};

// returns number of unmuted obs/share-window streams on device_id, or -1 if cable could not be read
pub fn unmute_obs(device_id: &str) -> i32 {
    let Some(obs_path) = constants::resolve_obs_exe() else {
        return -1;
    };
    if device_id.is_empty() {
        return -1;
    }
    let obs_str = obs_path.to_string_lossy().into_owned();
    let share_str = share_window::exe_path().to_string_lossy().into_owned();
    let id_w = win32::to_wide(device_id);

    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let res = (|| -> Result<i32, String> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
            let device = enumerator
                .GetDevice(PCWSTR(id_w.as_ptr()))
                .map_err(|e| e.to_string())?;
            let manager: IAudioSessionManager2 =
                device.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
            let sessions = manager.GetSessionEnumerator().map_err(|e| e.to_string())?;
            let count = sessions.GetCount().map_err(|e| e.to_string())?;
            let mut unmuted = 0i32;
            for i in 0..count {
                let Ok(session) = sessions.GetSession(i) else {
                    continue;
                };
                let Ok(ctrl2) = session.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = ctrl2.GetProcessId() else {
                    continue;
                };
                let Some(path) = win32::process_image_path(pid) else {
                    continue;
                };
                let path_str = path.to_string_lossy();
                if !path_str.eq_ignore_ascii_case(&obs_str)
                    && !path_str.eq_ignore_ascii_case(&share_str)
                {
                    continue;
                }
                let Ok(volume) = session.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                let Ok(muted) = volume.GetMute() else {
                    continue;
                };
                if !muted.as_bool() {
                    continue;
                }
                if volume.SetMute(false, std::ptr::null()).is_ok() {
                    unmuted += 1;
                }
            }
            if unmuted > 0 {
                log::write(&format!(
                    "share cable: took a Windows mixer mute off {unmuted} OBS or share window stream(s)"
                ));
            }
            Ok(unmuted)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        match res {
            Ok(n) => n,
            Err(e) => {
                log::write(&format!("share cable mute check failed: {e}"));
                -1
            }
        }
    }
}
