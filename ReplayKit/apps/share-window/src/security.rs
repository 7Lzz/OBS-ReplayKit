// the security every kernel object of the share window gets: the signed in user and the system only, so no other account can read the frames or drive the window
use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

pub struct UserOnlySecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

impl UserOnlySecurity {
    pub fn new() -> Self {
        let mut this = Self {
            descriptor: PSECURITY_DESCRIPTOR::default(),
            attributes: SECURITY_ATTRIBUTES::default(),
        };
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return this;
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            let mut buf = vec![0u8; needed as usize];
            let ok = needed > 0
                && GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buf.as_mut_ptr() as *mut c_void),
                    needed,
                    &mut needed,
                )
                .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return this;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_ptr = PWSTR::null();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr).is_err() || sid_ptr.is_null() {
                return this;
            }
            let sid = sid_ptr.to_string().unwrap_or_default();
            let _ = LocalFree(Some(HLOCAL(sid_ptr.0 as *mut c_void)));
            // an admin obs runs as the same user, so the user entry also covers it
            let sddl = format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)");
            let sddl_w = crate::wide_null(&sddl);
            let mut sd = PSECURITY_DESCRIPTOR::default();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_err()
                || sd.0.is_null()
            {
                return this;
            }
            this.descriptor = sd;
            this.attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
        }
        this
    }

    pub fn ok(&self) -> bool {
        !self.descriptor.0.is_null()
    }

    pub fn attributes(&self) -> Option<*const SECURITY_ATTRIBUTES> {
        if self.ok() {
            Some(&self.attributes as *const SECURITY_ATTRIBUTES)
        } else {
            None
        }
    }
}

impl Drop for UserOnlySecurity {
    fn drop(&mut self) {
        if !self.descriptor.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.descriptor.0)));
            }
            self.descriptor = PSECURITY_DESCRIPTOR::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_user_and_system_security_descriptor() {
        let sec = UserOnlySecurity::new();
        assert!(sec.ok());
        assert!(sec.attributes().is_some());
    }
}
