// Windows Action Center toast notifications and Start Menu AUMID shortcut registration
use crate::log;
use crate::shared_values::TOAST_IDENTITY_APP_ID;
use crate::state::constants;
use crate::upload::profile_picture;
use crate::win32;
use std::ffi::c_void;
use std::fs;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HGDIOBJ, SelectObject,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemAlloc, CoTaskMemFree, CoUninitialize, IPersistFile, STGM,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, IShellLinkW, KF_FLAG_DONT_VERIFY,
    SHGetKnownFolderPath, SetCurrentProcessExplicitAppUserModelID, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, HICON, ICONINFO, IMAGE_ICON, LR_LOADFROMFILE, LoadImageW,
};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PWSTR};

pub const AUMID: &str = TOAST_IDENTITY_APP_ID;
const DISPLAY_NAME: &str = "OBS ReplayKit";
const LEGACY_SHORTCUT_NAME: &str = "OBS ReplayKit.lnk";
const STGM_READWRITE_VAL: u32 = 0x0000_0002;

const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};

fn app_logo_png_path() -> PathBuf {
    constants::temp_root().join("toast-icon.png")
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let pw = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None).ok()?;
        let s = pw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(pw.0 as _));
        if s.is_empty() { None } else { Some(PathBuf::from(s)) }
    }
}

fn wide_os(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub fn ensure_registered(icon_path: Option<&Path>) {
    let aumid_w = win32::to_wide(AUMID);
    unsafe {
        if let Err(e) = SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid_w.as_ptr())) {
            log::write_area(&format!("ToastNotify: SetAUMID: {e}"), "upload", "");
        }
    }

    let logo_png = ensure_app_logo_png(icon_path);

    let user_programs = known_folder(&FOLDERID_Programs);
    let common_programs = known_folder(&FOLDERID_CommonPrograms);

    if let Some(ref dir) = user_programs {
        let _ = fs::remove_file(dir.join(LEGACY_SHORTCUT_NAME));
    }
    if let Some(ref dir) = common_programs {
        let _ = fs::remove_file(dir.join(LEGACY_SHORTCUT_NAME));
    }

    let mut stamped = false;
    for progs in [common_programs.as_ref(), user_programs.as_ref()] {
        let Some(dir) = progs else { continue };
        let obs_lnk = dir.join("OBS Studio.lnk");
        if obs_lnk.is_file() && try_stamp_aumid(&obs_lnk) {
            stamped = true;
            break;
        }
    }

    if !stamped
        && let Some(ref dir) = user_programs
    {
        let target = constants::resolve_obs_exe()
            .filter(|p| p.is_file())
            .or_else(|| std::env::current_exe().ok());
        if let Some(t) = target {
            write_launcher_shortcut(&dir.join("OBS Studio.lnk"), &t);
        }
    }

    let subkey = win32::to_wide(&format!(r"Software\Classes\AppUserModelId\{AUMID}"));
    unsafe {
        let mut hkey = HKEY::default();
        let err = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if err.is_ok() {
            let name_k = win32::to_wide("DisplayName");
            let name_v = win32::to_wide(DISPLAY_NAME);
            let name_bytes =
                std::slice::from_raw_parts(name_v.as_ptr() as *const u8, name_v.len() * 2);
            let _ = RegSetValueExW(hkey, PCWSTR(name_k.as_ptr()), None, REG_SZ, Some(name_bytes));

            let icon_k = win32::to_wide("IconUri");
            if let Some(ref png) = logo_png
                && png.is_file()
            {
                let icon_v = wide_os(png);
                let icon_bytes =
                    std::slice::from_raw_parts(icon_v.as_ptr() as *const u8, icon_v.len() * 2);
                let _ = RegSetValueExW(hkey, PCWSTR(icon_k.as_ptr()), None, REG_SZ, Some(icon_bytes));
            } else {
                let _ = RegDeleteValueW(hkey, PCWSTR(icon_k.as_ptr()));
            }
            let _ = RegCloseKey(hkey);
        } else {
            log::write_area(&format!("ToastNotify: aumid key error {}", err.0), "upload", "");
        }
    }
}

fn ensure_app_logo_png(icon_path: Option<&Path>) -> Option<PathBuf> {
    let src = icon_path.filter(|p| p.is_file())?;
    let dest = app_logo_png_path();
    if let Some(parent) = dest.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let (Ok(dm), Ok(sm)) = (fs::metadata(&dest), fs::metadata(src))
        && let (Ok(dt), Ok(st)) = (dm.modified(), sm.modified())
        && dt >= st
    {
        return Some(dest);
    }
    let (bgra, w, h) = load_icon_or_image_bgra(src)?;
    let resized = resize_bgra(&bgra, w, h, 256, 256);
    let tmp = PathBuf::from(format!(
        "{}.{}.tmp",
        dest.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let ok = unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = win32::encode_bgra_wic(&resized, 256, 256, &tmp, false);
        if init.is_ok() {
            CoUninitialize();
        }
        r.is_ok() && win32::move_file_replace(&tmp, &dest).is_ok()
    };
    let _ = fs::remove_file(&tmp);
    if ok { Some(dest) } else { None }
}

fn load_icon_or_image_bgra(path: &Path) -> Option<(Vec<u8>, usize, usize)> {
    let is_ico = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ico"));
    if is_ico
        && let Some(res) = load_ico_bgra(path)
    {
        return Some(res);
    }
    let bytes = fs::read(path).ok()?;
    let (px, w, h, _) = profile_picture::decode_image_bgra(&bytes).ok()?;
    Some((px, w, h))
}

fn load_ico_bgra(path: &Path) -> Option<(Vec<u8>, usize, usize)> {
    let wide = wide_os(path);
    unsafe {
        let h = LoadImageW(None, PCWSTR(wide.as_ptr()), IMAGE_ICON, 256, 256, LR_LOADFROMFILE).ok()?;
        let hicon = HICON(h.0);
        let mut info = ICONINFO::default();
        let res = if GetIconInfo(hicon, &mut info).is_ok() {
            let bmp_res = if !info.hbmColor.is_invalid() {
                let mut bm = BITMAP::default();
                if GetObjectW(
                    HGDIOBJ(info.hbmColor.0),
                    std::mem::size_of::<BITMAP>() as i32,
                    Some(&mut bm as *mut _ as *mut _),
                ) != 0
                {
                    let w = bm.bmWidth.max(1) as usize;
                    let h = bm.bmHeight.unsigned_abs().max(1) as usize;
                    let mut bi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: w as i32,
                            biHeight: -(h as i32),
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let mut buf = vec![0u8; w * h * 4];
                    let hdc = CreateCompatibleDC(None);
                    let old = SelectObject(hdc, HGDIOBJ(info.hbmColor.0));
                    let lines = GetDIBits(
                        hdc,
                        info.hbmColor,
                        0,
                        h as u32,
                        Some(buf.as_mut_ptr() as *mut _),
                        &mut bi,
                        DIB_RGB_COLORS,
                    );
                    SelectObject(hdc, old);
                    let _ = DeleteDC(hdc);
                    if lines > 0 { Some((buf, w, h)) } else { None }
                } else {
                    None
                }
            } else {
                None
            };
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
            }
            if !info.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
            }
            bmp_res
        } else {
            None
        };
        let _ = DestroyIcon(hicon);
        res
    }
}

fn resize_bgra(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut dst = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let sy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f64;
        for x in 0..dw {
            let sx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f64;
            let di = (y * dw + x) * 4;
            for c in 0..4 {
                let p00 = src[(y0 * sw + x0) * 4 + c] as f64;
                let p10 = src[(y0 * sw + x1) * 4 + c] as f64;
                let p01 = src[(y1 * sw + x0) * 4 + c] as f64;
                let p11 = src[(y1 * sw + x1) * 4 + c] as f64;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                dst[di + c] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

unsafe fn set_aumid_prop(link: &IShellLinkW) -> Result<(), String> {
    let store: IPropertyStore = link.cast().map_err(|e| e.to_string())?;
    let wide = win32::to_wide(AUMID);
    let byte_len = wide.len() * 2;
    let raw = unsafe { CoTaskMemAlloc(byte_len) } as *mut u16;
    if raw.is_null() {
        return Err("CoTaskMemAlloc failed".into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());
    }
    let mut pv = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_LPWSTR,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { pwszVal: PWSTR(raw) },
            }),
        },
    };
    let res = unsafe {
        store
            .SetValue(&PKEY_APP_USER_MODEL_ID, &pv)
            .and_then(|_| store.Commit())
            .map_err(|e| e.to_string())
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    res
}

fn try_stamp_aumid(lnk_path: &Path) -> bool {
    let res = unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let wpath = wide_os(lnk_path);
            pf.Load(PCWSTR(wpath.as_ptr()), STGM(STGM_READWRITE_VAL))
                .map_err(|e| e.to_string())?;
            set_aumid_prop(&link)?;
            pf.Save(PCWSTR(wpath.as_ptr()), true)
                .map_err(|e| e.to_string())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        r
    };
    if let Err(e) = res {
        log::write_area(&format!("ToastNotify: stamp {}: {e}", lnk_path.display()), "upload", "");
        false
    } else {
        true
    }
}

fn write_launcher_shortcut(lnk_path: &Path, target: &Path) {
    let res = unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = (|| -> Result<(), String> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            let wtarget = wide_os(target);
            let wempty = win32::to_wide("");
            let wdir = target.parent().map(wide_os).unwrap_or_else(|| win32::to_wide(""));
            link.SetPath(PCWSTR(wtarget.as_ptr())).map_err(|e| e.to_string())?;
            link.SetArguments(PCWSTR(wempty.as_ptr())).map_err(|e| e.to_string())?;
            link.SetWorkingDirectory(PCWSTR(wdir.as_ptr())).map_err(|e| e.to_string())?;
            link.SetIconLocation(PCWSTR(wtarget.as_ptr()), 0).map_err(|e| e.to_string())?;
            set_aumid_prop(&link)?;
            let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            let wpath = wide_os(lnk_path);
            pf.Save(PCWSTR(wpath.as_ptr()), true).map_err(|e| e.to_string())
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        r
    };
    if let Err(e) = res {
        log::write_area(&format!("ToastNotify: write shortcut: {e}"), "upload", "");
    }
}

fn esc_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let encoded: String = s
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' | b':' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("file:///{encoded}")
}

#[link(name = "runtimeobject")]
unsafe extern "system" {
    fn RoInitialize(init_type: i32) -> HRESULT;
    fn RoUninitialize();
    fn RoActivateInstance(
        activatable_class_id: *mut c_void,
        instance: *mut *mut c_void,
    ) -> HRESULT;
    fn RoGetActivationFactory(
        activatable_class_id: *mut c_void,
        iid: *const GUID,
        factory: *mut *mut c_void,
    ) -> HRESULT;
}

const IID_IXML_DOCUMENT_IO: GUID = GUID::from_u128(0x6cd0e74e_ee65_4489_9ebf_ca43e87ba637);
const IID_ITOAST_NOTIFICATION_FACTORY: GUID =
    GUID::from_u128(0x04124b20_82c6_4229_b109_fd9ed4662b53);
const IID_ITOAST_NOTIFICATION_MANAGER_STATICS: GUID =
    GUID::from_u128(0x50ac103f_d235_4598_bbef_98fe4d1a3ad4);

struct ComRaw(*mut c_void);
impl Drop for ComRaw {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let vtbl = *(self.0 as *const *const usize);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtbl.add(2));
                release(self.0);
            }
        }
    }
}

unsafe fn query_interface(obj: *mut c_void, iid: &GUID) -> Option<ComRaw> {
    let mut out: *mut c_void = std::ptr::null_mut();
    let vtbl = unsafe { *(obj as *const *const usize) };
    let qi: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
        unsafe { std::mem::transmute(*vtbl) };
    if unsafe { qi(obj, iid, &mut out) }.is_ok() && !out.is_null() {
        Some(ComRaw(out))
    } else {
        None
    }
}

// fires a persistent WinRT ToastGeneric notification via ToastNotificationManager
pub fn show(title: &str, body: &str, icon_path: Option<&Path>) -> bool {
    let aumid_w = win32::to_wide(AUMID);
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid_w.as_ptr()));
    }
    let logo_node = match ensure_app_logo_png(icon_path) {
        Some(ref p) if p.is_file() => {
            format!(r#"<image placement="appLogoOverride" src="{}"/>"#, esc_xml(&file_uri(p)))
        }
        _ => String::new(),
    };
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\">{logo_node}<text>{}</text><text>{}</text></binding></visual></toast>",
        esc_xml(title),
        esc_xml(body)
    );

    let ok = unsafe { show_winrt_toast(&xml, AUMID) };
    if let Err(e) = ok {
        log::write_area(&format!("ToastNotify.Show: {e}"), "upload", "");
        false
    } else {
        true
    }
}

unsafe fn hstring_abi(s: &HSTRING) -> *mut c_void {
    unsafe { std::mem::transmute_copy(s) }
}

unsafe fn show_winrt_toast(xml: &str, aumid: &str) -> Result<(), String> {
    // RO_INIT_MULTITHREADED = 1; RPC_E_CHANGED_MODE is acceptable if thread already initialized
    let init_hr = unsafe { RoInitialize(1) };
    let need_uninit = init_hr.is_ok();

    let res = (|| -> Result<(), String> {
        let xml_cls = HSTRING::from("Windows.Data.Xml.Dom.XmlDocument");
        let mut xml_raw: *mut c_void = std::ptr::null_mut();
        unsafe { RoActivateInstance(hstring_abi(&xml_cls), &mut xml_raw) }
            .ok()
            .map_err(|e| format!("RoActivateInstance(XmlDocument): {e}"))?;
        let xml_doc = ComRaw(xml_raw);

        let xml_io = unsafe { query_interface(xml_doc.0, &IID_IXML_DOCUMENT_IO) }
            .ok_or_else(|| "QI IXmlDocumentIO failed".to_string())?;
        let xml_hstr = HSTRING::from(xml);
        unsafe {
            let vtbl = *(xml_io.0 as *const *const usize);
            let load_xml: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT =
                std::mem::transmute(*vtbl.add(6));
            load_xml(xml_io.0, hstring_abi(&xml_hstr))
                .ok()
                .map_err(|e| format!("LoadXml: {e}"))?;
        }

        let toast_cls = HSTRING::from("Windows.UI.Notifications.ToastNotification");
        let mut factory_raw: *mut c_void = std::ptr::null_mut();
        unsafe {
            RoGetActivationFactory(
                hstring_abi(&toast_cls),
                &IID_ITOAST_NOTIFICATION_FACTORY,
                &mut factory_raw,
            )
        }
        .ok()
        .map_err(|e| format!("RoGetActivationFactory(ToastNotification): {e}"))?;
        let factory = ComRaw(factory_raw);

        let mut toast_raw: *mut c_void = std::ptr::null_mut();
        unsafe {
            let vtbl = *(factory.0 as *const *const usize);
            let create_toast: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*vtbl.add(6));
            create_toast(factory.0, xml_doc.0, &mut toast_raw)
                .ok()
                .map_err(|e| format!("CreateToastNotification: {e}"))?;
        }
        let toast = ComRaw(toast_raw);

        let mgr_cls = HSTRING::from("Windows.UI.Notifications.ToastNotificationManager");
        let mut mgr_raw: *mut c_void = std::ptr::null_mut();
        unsafe {
            RoGetActivationFactory(
                hstring_abi(&mgr_cls),
                &IID_ITOAST_NOTIFICATION_MANAGER_STATICS,
                &mut mgr_raw,
            )
        }
        .ok()
        .map_err(|e| format!("RoGetActivationFactory(ToastNotificationManager): {e}"))?;
        let mgr = ComRaw(mgr_raw);

        let aumid_hstr = HSTRING::from(aumid);
        let mut notifier_raw: *mut c_void = std::ptr::null_mut();
        unsafe {
            let vtbl = *(mgr.0 as *const *const usize);
            let create_notifier: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *mut *mut c_void,
            ) -> HRESULT = std::mem::transmute(*vtbl.add(7));
            create_notifier(mgr.0, hstring_abi(&aumid_hstr), &mut notifier_raw)
                .ok()
                .map_err(|e| format!("CreateToastNotifierWithId: {e}"))?;
        }
        let notifier = ComRaw(notifier_raw);

        unsafe {
            let vtbl = *(notifier.0 as *const *const usize);
            let show_fn: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT =
                std::mem::transmute(*vtbl.add(6));
            show_fn(notifier.0, toast.0)
                .ok()
                .map_err(|e| format!("IToastNotifier::Show: {e}"))?;
        }
        Ok(())
    })();

    if need_uninit {
        unsafe {
            RoUninitialize();
        }
    }
    res
}
