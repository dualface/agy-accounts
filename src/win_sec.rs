//! Windows security helpers: SID queries, explicit current-user DACLs,
//! and reparse-point-safe file identity inspection.

#![cfg(windows)]

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GetSecurityInfo, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, EqualSid, GetLengthSid, GetTokenInformation,
    InitializeSecurityDescriptor, NO_INHERITANCE, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Encode an `OsStr` as a NUL-terminated UTF-16 vector for Win32 `*W` APIs.
pub fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct LocalMemGuard(*mut c_void);

impl Drop for LocalMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// Copy raw bytes of a valid Win32 SID pointer.
///
/// # Safety
/// `sid` must point to a valid Win32 `SID`.
unsafe fn copy_sid_bytes(sid: PSID) -> Vec<u8> {
    let len = unsafe { GetLengthSid(sid) } as usize;
    let mut out = vec![0u8; len];
    unsafe {
        ptr::copy_nonoverlapping(sid.cast::<u8>(), out.as_mut_ptr(), len);
    }
    out
}

/// Return the raw SID bytes of the current process's `TokenUser`.
pub fn current_user_sid_bytes() -> Result<Vec<u8>> {
    let mut token: HANDLE = ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("OpenProcessToken");
    }
    let _token_guard = HandleGuard(token);

    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(io::Error::last_os_error()).context("GetTokenInformation(TokenUser) size");
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("GetTokenInformation(TokenUser)");
    }
    let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    Ok(unsafe { copy_sid_bytes(user.User.Sid) })
}

/// Return the string form (`S-1-5-...`) of the current process's `TokenUser` SID.
pub fn current_user_sid_string() -> Result<String> {
    let sid = current_user_sid_bytes()?;
    sid_bytes_to_string(&sid)
}

/// Convert raw SID bytes into string form (`S-1-5-...`).
pub fn sid_bytes_to_string(sid: &[u8]) -> Result<String> {
    let mut wide_ptr: *mut u16 = ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut wide_ptr) };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("ConvertSidToStringSidW");
    }
    let _mem = LocalMemGuard(wide_ptr.cast());
    let mut len = 0usize;
    unsafe {
        while *wide_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(wide_ptr, len);
        Ok(String::from_utf16_lossy(slice))
    }
}

fn well_known_sid_bytes(well_known: i32) -> Result<Vec<u8>> {
    let mut size: u32 = 68;
    let mut buf = vec![0u8; size as usize];
    let ok = unsafe { CreateWellKnownSid(well_known, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("CreateWellKnownSid");
    }
    buf.truncate(size as usize);
    Ok(buf)
}

/// Compare two raw SID byte buffers using Win32 `EqualSid`.
pub fn equal_sid(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    unsafe { EqualSid(a.as_ptr() as PSID, b.as_ptr() as PSID) != 0 }
}

/// Windows `%USERPROFILE%` may be owned by the current user, `NT AUTHORITY\SYSTEM`,
/// or `BUILTIN\Administrators`. Reject any other local user SID.
pub fn is_trusted_home_owner(owner_sid: &[u8]) -> Result<bool> {
    let user = current_user_sid_bytes()?;
    if equal_sid(owner_sid, &user) {
        return Ok(true);
    }
    let system = well_known_sid_bytes(WinLocalSystemSid)?;
    if equal_sid(owner_sid, &system) {
        return Ok(true);
    }
    let admins = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;
    Ok(equal_sid(owner_sid, &admins))
}

/// Private files and directories created by this user may be owned by the
/// current `TokenUser` SID or, when created in an elevated session,
/// `BUILTIN\Administrators`. Reject any other local user SID.
pub fn is_trusted_private_owner(owner_sid: &[u8]) -> Result<bool> {
    let user = current_user_sid_bytes()?;
    if equal_sid(owner_sid, &user) {
        return Ok(true);
    }
    let admins = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;
    Ok(equal_sid(owner_sid, &admins))
}

/// Owned `SECURITY_ATTRIBUTES` with a protected DACL granting access only to the
/// current `TokenUser` SID.
pub struct OwnedSecurityAttributes {
    _sid: Vec<u8>,
    acl: *mut ACL,
    sd: Box<SECURITY_DESCRIPTOR>,
    sa: SECURITY_ATTRIBUTES,
}

impl OwnedSecurityAttributes {
    /// Build a protected DACL granting `access_mask` exclusively to the current `TokenUser` SID.
    pub fn current_user_only(access_mask: u32, inheritance: u32) -> Result<Self> {
        let sid = current_user_sid_bytes()?;
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: access_mask,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid.as_ptr() as *mut u16,
            },
        };
        let mut acl: *mut ACL = ptr::null_mut();
        let rc = unsafe { SetEntriesInAclW(1, &ea, ptr::null(), &mut acl) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32)).context("SetEntriesInAclW");
        }
        let mut sd = Box::new(unsafe { std::mem::zeroed::<SECURITY_DESCRIPTOR>() });
        let sd_ptr: PSECURITY_DESCRIPTOR = (&mut *sd as *mut SECURITY_DESCRIPTOR).cast();
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
            unsafe {
                LocalFree(acl.cast());
            }
            return Err(io::Error::last_os_error()).context("InitializeSecurityDescriptor");
        }
        if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl, 0) } == 0 {
            unsafe {
                LocalFree(acl.cast());
            }
            return Err(io::Error::last_os_error()).context("SetSecurityDescriptorDacl");
        }
        if unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) }
            == 0
        {
            unsafe {
                LocalFree(acl.cast());
            }
            return Err(io::Error::last_os_error()).context("SetSecurityDescriptorControl");
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        Ok(Self {
            _sid: sid,
            acl,
            sd,
            sa,
        })
    }

    pub fn current_user_pipe(access_mask: u32) -> Result<Self> {
        Self::current_user_only(access_mask, NO_INHERITANCE)
    }

    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        // Keep `sd` pinned inside the Box; `sa.lpSecurityDescriptor` points to it.
        let _ = &self.sd;
        &self.sa
    }

    pub fn acl_ptr(&self) -> *mut ACL {
        self.acl
    }
}

impl Drop for OwnedSecurityAttributes {
    fn drop(&mut self) {
        if !self.acl.is_null() {
            unsafe {
                LocalFree(self.acl.cast());
            }
        }
    }
}

/// Metadata and owner SID read from a single non-following Win32 handle.
#[derive(Debug, Clone)]
pub struct FileIdentity {
    pub is_dir: bool,
    pub is_reparse_point: bool,
    pub nlink: u32,
    pub file_index: u64,
    pub owner_sid: Vec<u8>,
}

/// Inspect `path` without following reparse points. Returns `Ok(None)` when missing.
pub fn file_identity(path: &Path) -> Result<Option<FileIdentity>> {
    let wide = to_wide_null(path.as_os_str());
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("open {}", path.display()));
    }
    let _guard = HandleGuard(handle);

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("GetFileInformationByHandle {}", path.display()));
    }

    let mut owner_sid: PSID = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32))
            .with_context(|| format!("GetSecurityInfo {}", path.display()));
    }
    let _sd_guard = LocalMemGuard(sd);
    if owner_sid.is_null() {
        bail!("missing owner SID for {}", path.display());
    }

    Ok(Some(FileIdentity {
        is_dir: (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0,
        is_reparse_point: (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0,
        nlink: info.nNumberOfLinks,
        file_index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        owner_sid: unsafe { copy_sid_bytes(owner_sid) },
    }))
}
