// Win32 and COM interop split by domain: process, window, shell, and imaging
pub mod imaging;
pub mod process;
pub mod shell;
pub mod window;

pub use imaging::*;
pub use process::*;
pub use shell::*;
pub use window::*;

pub fn to_wide(s: &str) -> Vec<u16> {
    replaykit_shared::win32_common::to_wide_null(s)
}

pub fn from_wide_null(buf: &[u16]) -> String {
    replaykit_shared::win32_common::from_wide_nul(buf)
}