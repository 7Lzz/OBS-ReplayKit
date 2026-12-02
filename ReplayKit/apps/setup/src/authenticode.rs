// whether a downloaded installer carries an intact authenticode signature that chains to a trusted root, and who signed it: the WinVerifyTrust check windows itself makes, the same one Get-AuthenticodeSignature reports as Valid, without starting powershell for it
use crate::win32;
use std::path::Path;
use windows::Win32::Foundation::{HANDLE, HWND, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Cryptography::{CERT_X500_NAME_STR, CertNameToStrW, CRYPT_INTEGER_BLOB};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
    WinVerifyTrust,
};
use windows::core::PCWSTR;

#[derive(Clone, Debug, Default)]
pub struct CheckResult {
    pub valid: bool,
    pub status: String,
    pub subject: String,
    pub issuer: String,
}

pub fn check(path: &Path) -> CheckResult {
    let wpath = win32::wide_path(path);
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wpath.as_ptr()),
        hFile: HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // INVALID_HANDLE_VALUE as the window: nothing may be shown for the check
    let no_window = HWND(INVALID_HANDLE_VALUE.0);
    // 0 when the signature is intact and trusted, otherwise the error windows gives for it
    let status = unsafe { WinVerifyTrust(no_window, &mut action, &mut data as *mut _ as *mut _) };
    let mut result = CheckResult {
        valid: status == 0,
        status: if status == 0 {
            "Valid".to_string()
        } else {
            format!("0x{:08X}", status as u32)
        },
        subject: String::new(),
        issuer: String::new(),
    };
    // the signer is taken from the state windows has just verified, so the name that is checked is the name on that very signature
    if result.valid && !read_signer(data.hWVTStateData, &mut result) {
        result.valid = false;
        result.status = "no signer certificate".to_string();
    }
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        let _ = WinVerifyTrust(no_window, &mut action, &mut data as *mut _ as *mut _);
    }
    result
}

// a downloaded microsoft installer runs only when windows confirms it is intact and microsoft signed it
pub fn is_microsoft_signed(path: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    let sig = check(path);
    let ok = sig.valid
        && sig.subject.contains("Microsoft Corporation")
        && sig.issuer.contains("Microsoft");
    if !ok
        && let Some(ref mut l) = log
    {
        let sub: String = sig.subject.chars().take(80).collect();
        l(&format!(
            "Microsoft installer signature rejected: status={} subject={sub}",
            sig.status
        ));
    }
    ok
}

// valid means the signature is intact and chains to a trusted root; the subject check is a sanity guard so a differently-signed exe swapped in over a hijacked link still gets rejected
pub fn is_obs_signed(path: &Path, mut log: impl FnMut(&str)) -> bool {
    let sig = check(path);
    let sub_lower = sig.subject.to_ascii_lowercase();
    let ok = sig.valid && (sub_lower.contains("obs") || sub_lower.contains("hugh bailey"));
    if !ok {
        log(&format!(
            "OBS installer signature rejected: status={} subject={}",
            sig.status, sig.subject
        ));
    }
    ok
}

fn read_signer(state: HANDLE, result: &mut CheckResult) -> bool {
    if state.is_invalid() {
        return false;
    }
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return false;
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() {
            return false;
        }
        let chain_entry = WTHelperGetProvCertFromChain(signer, 0);
        if chain_entry.is_null() {
            return false;
        }
        let cert_ctx = (*chain_entry).pCert;
        if cert_ctx.is_null() || (*cert_ctx).pCertInfo.is_null() {
            return false;
        }
        let info = &*(*cert_ctx).pCertInfo;
        result.subject = cert_name_to_string(&info.Subject);
        result.issuer = cert_name_to_string(&info.Issuer);
        true
    }
}

unsafe fn cert_name_to_string(blob: &CRYPT_INTEGER_BLOB) -> String {
    let len = unsafe {
        CertNameToStrW(
            windows::Win32::Security::Cryptography::X509_ASN_ENCODING,
            blob,
            CERT_X500_NAME_STR,
            None,
        )
    };
    if len <= 1 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize];
    let written = unsafe {
        CertNameToStrW(
            windows::Win32::Security::Cryptography::X509_ASN_ENCODING,
            blob,
            CERT_X500_NAME_STR,
            Some(&mut buf),
        )
    };
    if written <= 1 {
        return String::new();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
