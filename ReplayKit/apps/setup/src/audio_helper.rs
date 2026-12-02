// the undocumented shell audio apis (IPolicyConfigVistaClient, IPolicyConfigClient) and IMMDeviceEnumerator, which VbCable uses to read and set the default audio endpoints and to rename and hide the cable endpoints
use crate::win32::wide;
use std::ffi::c_void;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole, eRender};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree,
};
use windows::core::{GUID, HRESULT, IUnknown, PCWSTR};

const CLSID_POLICY_CONFIG_VISTA_CLIENT: GUID =
    GUID::from_u128(0x294935ce_f637_4e7c_a41b_ab255460b862);
const IID_IPOLICY_CONFIG_VISTA_CLIENT: GUID =
    GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);

const CLSID_POLICY_CONFIG_CLIENT: GUID =
    GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG_CLIENT: GUID =
    GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[repr(C)]
struct RawPropertyKey {
    fmtid: GUID,
    pid: u32,
}

#[repr(C)]
struct RawPropVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    psz_val: *mut u16,
    padding: usize,
}

#[repr(C)]
struct IPolicyConfigVistaVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: *const c_void,
    get_device_format: *const c_void,
    set_device_format: *const c_void,
    get_processing_period: *const c_void,
    set_processing_period: *const c_void,
    get_share_mode: *const c_void,
    set_share_mode: *const c_void,
    get_property_value: *const c_void,
    set_property_value: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        i32,
        *const RawPropertyKey,
        *mut RawPropVariant,
    ) -> HRESULT,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

#[repr(C)]
struct IPolicyConfigClientVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: *const c_void,
    get_device_format: *const c_void,
    reset_device_format: *const c_void,
    set_device_format: *const c_void,
    get_processing_period: *const c_void,
    set_processing_period: *const c_void,
    get_share_mode: *const c_void,
    set_share_mode: *const c_void,
    get_property_value: *const c_void,
    set_property_value: *const c_void,
    set_default_endpoint: *const c_void,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

fn ensure_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

unsafe fn query_raw_interface(clsid: &GUID, iid: &GUID) -> Result<*mut c_void, String> {
    ensure_com();
    let unk: IUnknown = unsafe { CoCreateInstance(clsid, None, CLSCTX_ALL) }
        .map_err(|e| e.to_string())?;
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { windows::core::Interface::query(&unk, iid, &mut ptr) };
    if hr.is_err() || ptr.is_null() {
        return Err(format!("QueryInterface failed: 0x{:08x}", hr.0 as u32));
    }
    Ok(ptr)
}

unsafe fn release_raw(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe {
            let vtbl = *(ptr as *const *const IPolicyConfigVistaVtbl);
            ((*vtbl).release)(ptr);
        }
    }
}

fn get_default(capture: bool) -> Result<Option<String>, String> {
    ensure_com();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
        let flow = if capture { eCapture } else { eRender };
        let Ok(dev) = enumerator.GetDefaultAudioEndpoint(flow, eConsole) else {
            return Ok(None);
        };
        let Ok(pw) = dev.GetId() else {
            return Ok(None);
        };
        let s = pw.to_string().ok();
        CoTaskMemFree(Some(pw.0 as _));
        Ok(s)
    }
}

fn set_default(id: &str) -> Result<i32, String> {
    let wid = wide(id);
    unsafe {
        let ptr = query_raw_interface(&CLSID_POLICY_CONFIG_VISTA_CLIENT, &IID_IPOLICY_CONFIG_VISTA_CLIENT)?;
        let vtbl = *(ptr as *const *const IPolicyConfigVistaVtbl);
        let rc0 = ((*vtbl).set_default_endpoint)(ptr, PCWSTR(wid.as_ptr()), 0).0;
        let rc1 = ((*vtbl).set_default_endpoint)(ptr, PCWSTR(wid.as_ptr()), 1).0;
        let rc2 = ((*vtbl).set_default_endpoint)(ptr, PCWSTR(wid.as_ptr()), 2).0;
        release_raw(ptr);
        Ok(rc0 | rc1 | rc2)
    }
}

pub fn get_default_render() -> Result<Option<String>, String> {
    get_default(false)
}

pub fn get_default_capture() -> Result<Option<String>, String> {
    get_default(true)
}

pub fn set_default_render(id: &str) -> Result<i32, String> {
    set_default(id)
}

pub fn set_default_capture(id: &str) -> Result<i32, String> {
    set_default(id)
}

pub fn set_endpoint_visible(id: &str, visible: bool) -> Result<i32, String> {
    let wid = wide(id);
    unsafe {
        let ptr = query_raw_interface(&CLSID_POLICY_CONFIG_CLIENT, &IID_IPOLICY_CONFIG_CLIENT)?;
        let vtbl = *(ptr as *const *const IPolicyConfigClientVtbl);
        let hr = ((*vtbl).set_endpoint_visibility)(ptr, PCWSTR(wid.as_ptr()), if visible { 1 } else { 0 });
        release_raw(ptr);
        Ok(hr.0)
    }
}

pub fn rename_endpoint(device_id: &str, new_name: &str) -> Result<i32, String> {
    let wid = wide(device_id);
    let wname = wide(new_name);
    let byte_len = wname.len() * std::mem::size_of::<u16>();
    unsafe {
        let ptr = query_raw_interface(&CLSID_POLICY_CONFIG_VISTA_CLIENT, &IID_IPOLICY_CONFIG_VISTA_CLIENT)?;
        let vtbl = *(ptr as *const *const IPolicyConfigVistaVtbl);
        let key = RawPropertyKey {
            fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
            pid: 2,
        };
        let str_ptr = CoTaskMemAlloc(byte_len) as *mut u16;
        if str_ptr.is_null() {
            release_raw(ptr);
            return Err("CoTaskMemAlloc failed".into());
        }
        std::ptr::copy_nonoverlapping(wname.as_ptr(), str_ptr, wname.len());
        let mut pv = RawPropVariant {
            vt: 31,
            r1: 0,
            r2: 0,
            r3: 0,
            psz_val: str_ptr,
            padding: 0,
        };
        let hr = ((*vtbl).set_property_value)(ptr, PCWSTR(wid.as_ptr()), 0, &key, &mut pv);
        CoTaskMemFree(Some(str_ptr as _));
        release_raw(ptr);
        Ok(hr.0)
    }
}
