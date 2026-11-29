// Windows file and folder dialogs via COM IFileOpenDialog: each runs on a one-shot STA thread
// and is raised above OBS, since the helper is a separate process
use crate::locales;
use crate::log;
use crate::win32;
use std::path::Path;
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
    FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::{PCWSTR, PWSTR};

const PICK_TIMEOUT: Duration = Duration::from_secs(180);

pub fn folder_picker_title() -> String {
    locales::message("picker.recordingFolder", &[])
}

pub fn file_picker_title() -> String {
    locales::message("picker.iconImage", &[])
}

pub fn audio_picker_title() -> String {
    locales::message("picker.importAudio", &[])
}

pub fn media_picker_title() -> String {
    locales::message("picker.importMedia", &[])
}

pub fn video_picker_title() -> String {
    locales::message("picker.importVideo", &[])
}

fn all_files_filter() -> String {
    format!("{}|*.*", locales::message("helper.allFiles", &[]))
}

// video containers are listed too, since audio can be extracted from a video file
pub fn audio_filter() -> String {
    format!(
        "{}|*.mp3;*.wav;*.ogg;*.oga;*.opus;*.flac;*.m4a;*.aac;*.wma;*.aif;*.aiff;*.mka;*.mp2;*.ac3;*.amr;*.au;*.caf;*.webm;*.mp4;*.mov;*.mkv|{}",
        locales::message("helper.audioFiles", &[]),
        all_files_filter()
    )
}

pub fn media_filter() -> String {
    format!(
        "{}|*.gif;*.png;*.jpg;*.jpeg|{}",
        locales::message("common.gifsAndImages", &[]),
        all_files_filter()
    )
}

pub fn images_filter() -> String {
    format!(
        "{}|*.png;*.jpg;*.jpeg;*.bmp;*.gif|{}",
        locales::message("common.images", &[]),
        all_files_filter()
    )
}

pub fn icon_filter() -> String {
    format!(
        "{}|*.ico;*.png;*.jpg;*.jpeg;*.bmp|{}",
        locales::message("helper.imagesIcoPngJpgBmp", &[]),
        all_files_filter()
    )
}

pub fn video_filter() -> String {
    format!(
        "{}|*.mp4;*.m4v;*.mov;*.mkv;*.webm|{}",
        locales::message("common.videos", &[]),
        all_files_filter()
    )
}

pub fn images_and_videos_filter() -> String {
    format!(
        "{}|*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.mp4;*.m4v;*.mov;*.mkv;*.webm|{}",
        locales::message("common.imagesAndVideos", &[]),
        all_files_filter()
    )
}

fn parse_filter_pairs(filter: &str) -> Vec<(Vec<u16>, Vec<u16>)> {
    let parts: Vec<&str> = filter.split('|').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < parts.len() {
        let name = parts[i].trim();
        let spec = parts[i + 1].trim();
        if !name.is_empty() && !spec.is_empty() {
            out.push((win32::to_wide(name), win32::to_wide(spec)));
        }
        i += 2;
    }
    out
}

unsafe fn shell_item_path(item: &IShellItem) -> Option<String> {
    let pw: PWSTR = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    if pw.0.is_null() {
        return None;
    }
    let s = unsafe { pw.to_string().ok() };
    unsafe { CoTaskMemFree(Some(pw.0 as _)) };
    s
}

unsafe fn set_initial_folder(dlg: &IFileOpenDialog, dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    let wide = win32::to_wide(&dir.to_string_lossy());
    if let Ok(seed) = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None) } {
        let _ = unsafe { dlg.SetFolder(&seed) };
    }
}

fn run_dialog_sta(
    folder: bool,
    multiselect: bool,
    title: String,
    filter: String,
    initial: String,
) -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("file-picker-sta".into())
        .spawn(move || {
            let mut results = Vec::new();
            let owner_raw = win32::find_replaykit_settings_window();
            let title_for_raiser = title.clone();
            let _ = std::thread::Builder::new()
                .name("picker-raise".into())
                .spawn(move || win32::raise_own_dialog(&title_for_raiser, 3000));

            unsafe {
                let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let run = (|| -> Result<Vec<String>, String> {
                    let dlg: IFileOpenDialog =
                        CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                            .map_err(|e| e.to_string())?;
                    let mut opts = dlg.GetOptions().map_err(|e| e.to_string())?;
                    opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
                    if folder {
                        opts |= FOS_PICKFOLDERS;
                    } else {
                        opts |= FOS_FILEMUSTEXIST;
                        if multiselect {
                            opts |= FOS_ALLOWMULTISELECT;
                        }
                    }
                    dlg.SetOptions(opts).map_err(|e| e.to_string())?;
                    let title_w = win32::to_wide(&title);
                    let _ = dlg.SetTitle(PCWSTR(title_w.as_ptr()));

                    let wide_filters = if !folder && !filter.is_empty() {
                        parse_filter_pairs(&filter)
                    } else {
                        Vec::new()
                    };
                    if !wide_filters.is_empty() {
                        let specs: Vec<COMDLG_FILTERSPEC> = wide_filters
                            .iter()
                            .map(|(n, s)| COMDLG_FILTERSPEC {
                                pszName: PCWSTR(n.as_ptr()),
                                pszSpec: PCWSTR(s.as_ptr()),
                            })
                            .collect();
                        let _ = dlg.SetFileTypes(&specs);
                    }

                    if !initial.is_empty() {
                        let p = Path::new(&initial);
                        if folder {
                            set_initial_folder(&dlg, p);
                        } else if p.is_file() {
                            if let Some(parent) = p.parent() {
                                set_initial_folder(&dlg, parent);
                            }
                            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                                let fw = win32::to_wide(fname);
                                let _ = dlg.SetFileName(PCWSTR(fw.as_ptr()));
                            }
                        } else if p.is_dir() {
                            set_initial_folder(&dlg, p);
                        }
                    }

                    let owner = if owner_raw != 0 {
                        Some(HWND(owner_raw as *mut _))
                    } else {
                        None
                    };
                    if dlg.Show(owner).is_err() {
                        return Ok(Vec::new());
                    }

                    let mut out = Vec::new();
                    if multiselect {
                        let arr = dlg.GetResults().map_err(|e| e.to_string())?;
                        let count = arr.GetCount().map_err(|e| e.to_string())?;
                        for i in 0..count {
                            if let Ok(item) = arr.GetItemAt(i)
                                && let Some(s) = shell_item_path(&item)
                            {
                                out.push(s);
                            }
                        }
                    } else if let Ok(item) = dlg.GetResult()
                        && let Some(s) = shell_item_path(&item)
                    {
                        out.push(s);
                    }
                    Ok(out)
                })();
                match run {
                    Ok(v) => results = v,
                    Err(e) => log::write(&format!("FilePickers: {e}")),
                }
                if init.is_ok() {
                    CoUninitialize();
                }
            }
            let _ = tx.send(results);
        });
    rx.recv_timeout(PICK_TIMEOUT).unwrap_or_default()
}

pub fn pick_path(folder: bool, filter: &str, initial: &str) -> String {
    let title = if folder {
        folder_picker_title()
    } else {
        file_picker_title()
    };
    run_dialog_sta(folder, false, title, filter.to_string(), initial.to_string())
        .into_iter()
        .next()
        .unwrap_or_default()
}

pub fn pick_files(title: &str, filter: &str) -> Vec<String> {
    run_dialog_sta(false, true, title.to_string(), filter.to_string(), String::new())
}

pub fn pick_audio_files() -> Vec<String> {
    pick_files(&audio_picker_title(), &audio_filter())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pipe_delimited_filter_strings() {
        let pairs = parse_filter_pairs("Images|*.png;*.jpg|All Files|*.*");
        assert_eq!(pairs.len(), 2);
        assert_eq!(win32::from_wide_null(&pairs[0].0), "Images");
        assert_eq!(win32::from_wide_null(&pairs[0].1), "*.png;*.jpg");
        assert_eq!(win32::from_wide_null(&pairs[1].1), "*.*");
    }
}
