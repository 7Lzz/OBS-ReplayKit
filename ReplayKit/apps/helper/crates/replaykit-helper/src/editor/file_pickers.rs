// native Windows file picker dialogs for importing audio, media, and video files into the clip editor
use crate::locales;
use crate::log;
use crate::win32;
use std::sync::mpsc;
use std::time::Duration;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
    FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::core::PCWSTR;

pub fn audio_picker_title() -> String {
    locales::message("picker.importAudio", &[])
}

pub fn audio_filter() -> String {
    format!(
        "{}|*.mp3;*.wav;*.ogg;*.oga;*.opus;*.flac;*.m4a;*.aac;*.wma;*.aif;*.aiff;*.mka;*.mp2;*.ac3;*.amr;*.au;*.caf;*.webm;*.mp4;*.mov;*.mkv|{}|*.*",
        locales::message("helper.audioFiles", &[]),
        locales::message("helper.allFiles", &[])
    )
}

pub fn media_picker_title() -> String {
    locales::message("picker.importMedia", &[])
}

pub fn media_filter() -> String {
    format!(
        "{}|*.gif;*.png;*.jpg;*.jpeg|{}|*.*",
        locales::message("common.gifsAndImages", &[]),
        locales::message("helper.allFiles", &[])
    )
}

pub fn video_picker_title() -> String {
    locales::message("picker.importVideo", &[])
}

pub fn video_filter() -> String {
    format!(
        "{}|*.mp4;*.m4v;*.mov;*.mkv;*.webm|{}|*.*",
        locales::message("common.videos", &[]),
        locales::message("helper.allFiles", &[])
    )
}

pub fn pick_audio_files() -> Vec<String> {
    pick_files(&audio_picker_title(), &audio_filter(), true)
}

pub fn pick_files(title: &str, filter: &str, multiselect: bool) -> Vec<String> {
    let title_owned = title.to_string();
    let filter_owned = filter.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let picked = pick_files_sta(&title_owned, &filter_owned, multiselect);
        let _ = tx.send(picked);
    });
    rx.recv_timeout(Duration::from_secs(180)).unwrap_or_default()
}

fn pick_files_sta(title: &str, filter: &str, multiselect: bool) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> Result<Vec<String>, String> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let mut opts = dlg.GetOptions().map_err(|e| e.to_string())?;
            opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR;
            if multiselect {
                opts |= FOS_ALLOWMULTISELECT;
            }
            dlg.SetOptions(opts).map_err(|e| e.to_string())?;
            let wtitle = win32::to_wide(title);
            dlg.SetTitle(PCWSTR(wtitle.as_ptr())).map_err(|e| e.to_string())?;

            let parts: Vec<&str> = filter.split('|').collect();
            let mut wide_pairs: Vec<(Vec<u16>, Vec<u16>)> = Vec::new();
            let mut i = 0;
            while i + 1 < parts.len() {
                wide_pairs.push((win32::to_wide(parts[i]), win32::to_wide(parts[i + 1])));
                i += 2;
            }
            if !wide_pairs.is_empty() {
                let specs: Vec<COMDLG_FILTERSPEC> = wide_pairs
                    .iter()
                    .map(|(n, s)| COMDLG_FILTERSPEC {
                        pszName: PCWSTR(n.as_ptr()),
                        pszSpec: PCWSTR(s.as_ptr()),
                    })
                    .collect();
                let _ = dlg.SetFileTypes(&specs);
            }

            let owner_raw = win32::find_replaykit_settings_window();
            let owner = if owner_raw != 0 {
                Some(HWND(owner_raw as *mut _))
            } else {
                None
            };
            let raise_title = title.to_string();
            let _ = std::thread::Builder::new()
                .name("picker-raise".into())
                .spawn(move || {
                    win32::raise_own_dialog(&raise_title, 6000);
                });
            if dlg.Show(owner).is_err() {
                return Ok(Vec::new());
            }
            let results = dlg.GetResults().map_err(|e| e.to_string())?;
            let count = results.GetCount().map_err(|e| e.to_string())?;
            let mut picked = Vec::with_capacity(count as usize);
            for idx in 0..count {
                if let Ok(item) = results.GetItemAt(idx)
                    && let Ok(pw) = item.GetDisplayName(SIGDN_FILESYSPATH)
                {
                    let s = pw.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(pw.0 as _));
                    if !s.is_empty() {
                        picked.push(s);
                    }
                }
            }
            Ok(picked)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        match res {
            Ok(v) => out = v,
            Err(e) => log::write(&format!("FilePickers: {e}")),
        }
    }
    out
}
