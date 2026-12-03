// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::error::SetupError;
use crate::setup_locale;
use crate::setup_log;
use crate::win32;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileAttributeTagInfo,
    FileBasicInfo, FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStandardInfo,
    FindClose, FindFirstFileW, FindNextFileW, GetFileInformationByHandleEx,
    OPEN_EXISTING, SetFileInformationByHandle, WIN32_FIND_DATAW,
};
use windows::core::PCWSTR;

#[repr(C)]
pub(super) struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
pub(super) struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}

#[repr(C)]
pub(super) struct IoStatusBlock {
    status: isize,
    information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

use super::*;
use super::archive::*;

pub(super) fn pin_directory(path: &Path) -> Result<(OwnedHandle, bool), SetupError> {
    // deny rename or replacement while a directory is being walked
    let npath = win32::wide(&native_path(path));
    let handle = unsafe {
        CreateFileW(
            PCWSTR(npath.as_ptr()),
            READ_ATTRIBUTES | LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    if let Ok(h) = handle {
        let owned = OwnedHandle(h);
        if let Ok(attrs) = file_attributes_of(owned.raw())
            && is_directory(attrs)
        {
            let is_link = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            return Ok((owned, is_link));
        }
    }
    let pstr = path.display().to_string();
    Err(setup_locale::error(
        "setup.anObsConfigBackupFolderCouldNotBeOpened",
        &[("path", pstr.as_str())],
    ))
}

pub(super) fn file_error(code: u32) -> SetupError {
    SetupError::plain(io::Error::from_raw_os_error(code as i32).to_string())
}

// resolve one name from the directory handle, without reopening its pathname
#[allow(clippy::too_many_arguments)]
pub(super) fn open_child(
    parent: HANDLE,
    name: &str,
    access: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    file_type: u32,
    missing_okay: bool,
    allow_link: bool,
) -> Result<Option<OwnedHandle>, SetupError> {
    if !win32::is_valid_filename_segment(name) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigFileNameIsInvalid",
            &[],
        )));
    }
    let wname: Vec<u16> = name.encode_utf16().collect();
    let byte_len = u16::try_from(wname.len() * 2).map_err(|_| SetupError::plain("name too long"))?;
    let ustr = UnicodeString {
        length: byte_len,
        maximum_length: byte_len,
        buffer: wname.as_ptr(),
    };
    let oa = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: parent,
        object_name: &ustr,
        attributes: CASE_INSENSITIVE | if allow_link { 0 } else { DONT_REPARSE },
        security_descriptor: std::ptr::null(),
        security_quality_of_service: std::ptr::null(),
    };
    let mut handle = INVALID_HANDLE_VALUE;
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            share.0,
            disposition,
            file_type | OPEN_REPARSE_POINT_NT | SYNCHRONOUS_IO_NON_ALERT,
            std::ptr::null(),
            0,
        )
    };
    if status >= 0 && !handle.is_invalid() {
        return Ok(Some(OwnedHandle(handle)));
    }
    if !handle.is_invalid() && !handle.0.is_null() {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
    let err = unsafe { RtlNtStatusToDosError(status) };
    if missing_okay && (err == 2 || err == 3) {
        return Ok(None);
    }
    Err(file_error(err))
}

pub(super) fn open_regular(
    path: &Path,
    access: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    missing_okay: bool,
) -> Result<Option<OwnedHandle>, SetupError> {
    let full = win32::full_path(path);
    let Some(parent) = full.parent() else {
        return Err(SetupError::plain("missing parent path"));
    };
    let pinned = PinnedPath::new(parent, false)?;
    let fname = full.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let Some(handle) = open_child(
        pinned.directory(parent)?,
        fname,
        access,
        share,
        disposition,
        NON_DIRECTORY_FILE,
        missing_okay,
        false,
    )?
    else {
        return Ok(None);
    };
    require_plain(path, file_attributes_of(handle.raw())?)?;
    let mut standard = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle.raw(),
            FileStandardInfo,
            &mut standard as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    if standard.NumberOfLinks != 1 {
        let pstr = path.display().to_string();
        return Err(setup_locale::error(
            "setup.obsConfigBackupsCannotUseAHardLink",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(Some(handle))
}

pub(super) fn open_stream(
    path: &Path,
    rights: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    missing_okay: bool,
) -> Result<Option<File>, SetupError> {
    let Some(handle) = open_regular(path, rights, share, disposition, missing_okay)? else {
        return Ok(None);
    };
    Ok(Some(handle.into_file()))
}

pub(super) fn file_raw_handle(f: &File) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    HANDLE(f.as_raw_handle())
}

pub(super) fn rename_file_handle(file: HANDLE, path: &Path) -> Result<(), SetupError> {
    let npath = native_path(path);
    let wide_name: Vec<u16> = npath.encode_utf16().chain(std::iter::once(0)).collect();
    let name_bytes_len = (wide_name.len() - 1) * 2;
    let header_size = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<u32>();
    let total_size = header_size + wide_name.len() * 2;
    let mut buf = vec![0u8; total_size];
    let len_offset = 2 * std::mem::size_of::<usize>();
    buf[len_offset..len_offset + 4].copy_from_slice(&(name_bytes_len as u32).to_ne_bytes());
    for (i, ch) in wide_name.iter().enumerate() {
        let off = header_size + i * 2;
        buf[off..off + 2].copy_from_slice(&ch.to_ne_bytes());
    }
    unsafe {
        SetFileInformationByHandle(
            file,
            FileRenameInfo,
            buf.as_ptr() as *const c_void,
            total_size as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(())
}

pub(super) fn mark_for_deletion(file: HANDLE) -> Result<(), SetupError> {
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            file,
            FileDispositionInfo,
            &disp as *const _ as *const c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(())
}

pub(super) fn file_attributes_of(file: HANDLE) -> Result<u32, SetupError> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(info.FileAttributes)
}

pub(super) fn file_identity(file: HANDLE) -> Result<FileIdentity, SetupError> {
    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileIdInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        id: info.FileId.Identifier,
    })
}

pub(super) fn copy_permissions(source: HANDLE, destination: HANDLE) -> Result<(), SetupError> {
    let mut dacl = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let err = unsafe {
        GetSecurityInfo(
            source,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    if err.is_err() {
        return Err(file_error(err.0));
    }
    let res = (|| -> Result<(), SetupError> {
        let mut control = 0u16;
        let mut revision = 0u32;
        unsafe {
            GetSecurityDescriptorControl(sd, &mut control, &mut revision)
                .map_err(|_| file_error(GetLastError().0))?;
        }
        let inheritance = if (control & SE_DACL_PROTECTED.0) != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        let err2 = unsafe {
            SetSecurityInfo(
                destination,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                None,
                None,
                Some(dacl),
                None,
            )
        };
        if err2.is_err() {
            return Err(file_error(err2.0));
        }
        Ok(())
    })();
    if !sd.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
    }
    res
}

pub(super) fn discard(file: HANDLE, path: &Path) {
    if let Err(e) = mark_for_deletion(file) {
        setup_log::line(&format!(
            "could not remove temporary OBS config file {}: {}",
            path.display(),
            e.english()
        ));
    }
}

pub(super) fn native_path(path: &Path) -> String {
    let full = if path.is_absolute() {
        path.to_string_lossy().replace('/', "\\")
    } else {
        win32::full_path_str(path).replace('/', "\\")
    };
    if full.starts_with(r"\\?\") {
        full
    } else if let Some(rest) = full.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{full}")
    }
}

pub(super) fn children(path: &Path) -> Result<Vec<PathBuf>, SetupError> {
    let mut out = Vec::new();
    let pattern = win32::wide(&format!("{}\\*", native_path(path)));
    let mut data = WIN32_FIND_DATAW::default();
    let find = unsafe { FindFirstFileW(PCWSTR(pattern.as_ptr()), &mut data) };
    let Ok(handle) = find else {
        let err = unsafe { GetLastError().0 };
        if err == 2 {
            return Ok(out);
        }
        return Err(file_error(err));
    };
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..len]);
        if name != "." && name != ".." {
            out.push(path.join(&name));
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            let err = unsafe { GetLastError().0 };
            unsafe {
                let _ = FindClose(handle);
            }
            if err != 18 {
                return Err(file_error(err));
            }
            break;
        }
    }
    Ok(out)
}

pub(super) struct PinnedPath {
    order: Vec<String>,
    directories: HashMap<String, OwnedHandle>,
}

impl PinnedPath {
    pub(super) fn empty() -> Self {
        Self {
            order: Vec::new(),
            directories: HashMap::new(),
        }
    }

    pub(super) fn new(path: &Path, create: bool) -> Result<Self, SetupError> {
        let mut p = Self::empty();
        p.pin(path, create)?;
        Ok(p)
    }

    pub(super) fn pin(&mut self, path: &Path, create: bool) -> Result<(), SetupError> {
        let full = win32::full_path(path);
        let mut ancestors = Vec::new();
        let mut cur: Option<&Path> = Some(&full);
        while let Some(c) = cur {
            ancestors.push(c.to_path_buf());
            cur = c.parent();
        }
        ancestors.reverse();
        for ancestor in ancestors {
            let key = win32::full_path_str(&ancestor).to_ascii_lowercase();
            if self.directories.contains_key(&key) {
                continue;
            }
            match ancestor.parent() {
                None => {
                    let (dir, is_link) = pin_directory(&ancestor)?;
                    self.order.push(key.clone());
                    self.directories.insert(key, dir);
                    if is_link {
                        let pstr = ancestor.display().to_string();
                        return Err(setup_locale::error(
                            "setup.obsConfigBackupsCannotFollowALink",
                            &[("path", pstr.as_str())],
                        ));
                    }
                }
                Some(parent) => {
                    let pkey = win32::full_path_str(parent).to_ascii_lowercase();
                    let ph = self.directories.get(&pkey).ok_or_else(|| SetupError::plain("parent not pinned"))?.raw();
                    let name = ancestor.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let dir = open_child(
                        ph,
                        name,
                        LIST_DIRECTORY,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        if create { 3 } else { 1 },
                        DIRECTORY_FILE,
                        false,
                        false,
                    )?
                    .unwrap();
                    let attrs = file_attributes_of(dir.raw())?;
                    self.order.push(key.clone());
                    self.directories.insert(key, dir);
                    require_plain(&ancestor, attrs)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn directory(&self, path: &Path) -> Result<HANDLE, SetupError> {
        let key = win32::full_path_str(path).to_ascii_lowercase();
        self.directories
            .get(&key)
            .map(OwnedHandle::raw)
            .ok_or_else(|| SetupError::plain("directory not pinned"))
    }
}

impl Drop for PinnedPath {
    fn drop(&mut self) {
        for key in self.order.iter().rev() {
            self.directories.remove(key);
        }
    }
}

pub(super) fn delete_tree(parent: HANDLE, path: &Path, log: fn(&str), bytes: &mut u64) -> bool {
    let run = (|| -> Result<bool, SetupError> {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Some(node) = open_child(
            parent,
            fname,
            DELETE_ACCESS | WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            1,
            0,
            true,
            true,
        )?
        else {
            return Ok(true);
        };
        let attrs = file_attributes_of(node.raw())?;
        if is_directory(attrs) {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                let kids: Vec<String> = children(path)?
                    .into_iter()
                    .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
                    .collect();
                if !delete_children(node.raw(), path, &kids, log, bytes) {
                    return Ok(false);
                }
            }
            mark_for_deletion(node.raw())?;
        } else {
            *bytes += delete_file_handle(node.raw(), attrs)?;
        }
        Ok(true)
    })();
    match run {
        Ok(v) => v,
        Err(e) => {
            log(&format!("could not delete {}: {}", path.display(), e.english()));
            false
        }
    }
}

pub(super) fn delete_children(
    directory: HANDLE,
    path: &Path,
    kids: &[String],
    log: fn(&str),
    bytes: &mut u64,
) -> bool {
    let mut complete = true;
    for name in kids {
        if !delete_tree(directory, &path.join(name), log, bytes) {
            complete = false;
        }
    }
    complete
}

pub(super) fn delete_file_handle(file: HANDLE, attrs: u32) -> Result<u64, SetupError> {
    if is_directory(attrs) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigBackupFileIsAFolder",
            &[],
        )));
    }
    let mut size = 0u64;
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        let mut standard = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                file,
                FileStandardInfo,
                &mut standard as *mut _ as *mut c_void,
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
            .map_err(|_| file_error(GetLastError().0))?;
        }
        if standard.NumberOfLinks == 1 {
            size = standard.EndOfFile.max(0) as u64;
        }
        if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
            if standard.NumberOfLinks > 1 {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.aReadOnlyHardLinkWasNotRemoved",
                    &[],
                )));
            }
            let mut next_attrs = attrs & !FILE_ATTRIBUTE_READONLY.0;
            if next_attrs == 0 {
                next_attrs = FILE_ATTRIBUTE_NORMAL.0;
            }
            let basic = FILE_BASIC_INFO {
                FileAttributes: next_attrs,
                ..Default::default()
            };
            unsafe {
                SetFileInformationByHandle(
                    file,
                    FileBasicInfo,
                    &basic as *const _ as *const c_void,
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
                .map_err(|_| file_error(GetLastError().0))?;
            }
        }
    }
    mark_for_deletion(file)?;
    Ok(size)
}

