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
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    SET_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, EqualSid, GetLengthSid, GetTokenInformation,
    InitializeSecurityDescriptor, IsValidSid, NO_INHERITANCE, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SetSecurityDescriptorControl, SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SID_REVISION: u8 = 1;
const SID_MAX_SUB_AUTHORITIES: usize = 15;
const SID_HEADER_LEN: usize = 8;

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

/// Validate binary SID structure (`Revision`, `SubAuthorityCount`, exact byte
/// length) before crossing into Win32 FFI, and return a 4-byte-aligned copy.
fn validate_and_align_sid(sid: &[u8]) -> Option<Vec<u32>> {
    if sid.len() < SID_HEADER_LEN || sid[0] != SID_REVISION {
        return None;
    }
    let sub_auth_count = usize::from(sid[1]);
    if sub_auth_count > SID_MAX_SUB_AUTHORITIES {
        return None;
    }
    let expected_len = SID_HEADER_LEN + sub_auth_count * 4;
    if sid.len() != expected_len {
        return None;
    }
    let mut aligned = vec![0u32; expected_len / 4];
    unsafe {
        ptr::copy_nonoverlapping(sid.as_ptr(), aligned.as_mut_ptr().cast::<u8>(), expected_len);
        if IsValidSid(aligned.as_mut_ptr() as PSID) == 0 {
            return None;
        }
    }
    Some(aligned)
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
    let mut aligned = validate_and_align_sid(sid).context("invalid SID bytes")?;
    let mut wide_ptr: *mut u16 = ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(aligned.as_mut_ptr() as PSID, &mut wide_ptr) };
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

pub(crate) fn well_known_sid_bytes(well_known: i32) -> Result<Vec<u8>> {
    let mut size: u32 = 68;
    let mut buf = vec![0u8; size as usize];
    let ok = unsafe {
        CreateWellKnownSid(
            well_known,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("CreateWellKnownSid");
    }
    buf.truncate(size as usize);
    Ok(buf)
}

/// Compare two raw SID byte buffers after validating structure and alignment.
pub fn equal_sid(a: &[u8], b: &[u8]) -> bool {
    let (Some(mut a_aligned), Some(mut b_aligned)) =
        (validate_and_align_sid(a), validate_and_align_sid(b))
    else {
        return false;
    };
    unsafe { EqualSid(a_aligned.as_mut_ptr() as PSID, b_aligned.as_mut_ptr() as PSID) != 0 }
}

/// Windows `%USERPROFILE%` may be owned by the current user, `NT AUTHORITY\SYSTEM`,
/// or `BUILTIN\Administrators`. Reject invalid SIDs and any other local user SID.
pub fn is_trusted_home_owner(owner_sid: &[u8]) -> Result<bool> {
    if validate_and_align_sid(owner_sid).is_none() {
        return Ok(false);
    }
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
/// `BUILTIN\Administrators`. Reject invalid SIDs and any other local user SID.
pub fn is_trusted_private_owner(owner_sid: &[u8]) -> Result<bool> {
    if validate_and_align_sid(owner_sid).is_none() {
        return Ok(false);
    }
    let user = current_user_sid_bytes()?;
    if equal_sid(owner_sid, &user) {
        return Ok(true);
    }
    let admins = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;
    Ok(equal_sid(owner_sid, &admins))
}

/// Query the owner SID of an already-opened kernel object handle (such as a Named Pipe).
///
/// # Safety
/// `handle` must be a valid open Win32 kernel handle with `READ_CONTROL` access.
pub unsafe fn kernel_object_owner_sid(handle: HANDLE) -> Result<Vec<u8>> {
    let mut owner_sid: PSID = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32)).context("GetSecurityInfo(kernel)");
    }
    let _sd_guard = LocalMemGuard(sd);
    if owner_sid.is_null() {
        bail!("missing owner SID on kernel object");
    }
    Ok(unsafe { copy_sid_bytes(owner_sid) })
}

/// Owned `SECURITY_ATTRIBUTES` with an explicit owner and a protected DACL
/// granting access only to the current `TokenUser` SID.
pub struct OwnedSecurityAttributes {
    _sid: Vec<u32>,
    acl: *mut ACL,
    sd: Box<SECURITY_DESCRIPTOR>,
    sa: SECURITY_ATTRIBUTES,
}

impl OwnedSecurityAttributes {
    /// Build a security descriptor with explicit owner `TokenUser` and a
    /// protected DACL granting `access_mask` exclusively to `TokenUser`.
    pub fn current_user_only(access_mask: u32, inheritance: u32) -> Result<Self> {
        let sid_bytes = current_user_sid_bytes()?;
        let mut sid = validate_and_align_sid(&sid_bytes).context("invalid TokenUser SID")?;
        let sid_ptr: PSID = sid.as_mut_ptr().cast();
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: access_mask,
            grfAccessMode: SET_ACCESS,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid_ptr.cast::<u16>(),
            },
        };
        let mut acl: *mut ACL = ptr::null_mut();
        let rc = unsafe { SetEntriesInAclW(1, &ea, ptr::null(), &mut acl) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32)).context("SetEntriesInAclW");
        }
        let mut sd = Box::new(unsafe { std::mem::zeroed::<SECURITY_DESCRIPTOR>() });
        let sd_ptr: PSECURITY_DESCRIPTOR = (&mut *sd as *mut SECURITY_DESCRIPTOR).cast();
        let init_res = (|| -> Result<()> {
            if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
                return Err(io::Error::last_os_error()).context("InitializeSecurityDescriptor");
            }
            if unsafe { SetSecurityDescriptorOwner(sd_ptr, sid_ptr, 0) } == 0 {
                return Err(io::Error::last_os_error()).context("SetSecurityDescriptorOwner");
            }
            if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl, 0) } == 0 {
                return Err(io::Error::last_os_error()).context("SetSecurityDescriptorDacl");
            }
            if unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) }
                == 0
            {
                return Err(io::Error::last_os_error()).context("SetSecurityDescriptorControl");
            }
            Ok(())
        })();
        if let Err(e) = init_res {
            unsafe {
                LocalFree(acl.cast());
            }
            return Err(e);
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
    pub volume_serial: u32,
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
        volume_serial: info.dwVolumeSerialNumber,
        file_index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        owner_sid: unsafe { copy_sid_bytes(owner_sid) },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_and_truncated_sid_bytes_before_ffi() {
        let valid = current_user_sid_bytes().unwrap();
        let truncated_header: &[u8] = &[1, 1, 0, 0];
        let truncated_subauth: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        let bad_revision: &[u8] = &[2, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];

        for bad in [&[][..], truncated_header, truncated_subauth, bad_revision] {
            assert!(sid_bytes_to_string(bad).is_err());
            assert!(!equal_sid(bad, &valid));
            assert!(!equal_sid(&valid, bad));
            assert!(!equal_sid(bad, bad));
            assert!(!is_trusted_home_owner(bad).unwrap());
            assert!(!is_trusted_private_owner(bad).unwrap());
        }

        assert!(equal_sid(&valid, &valid));
        assert!(is_trusted_home_owner(&valid).unwrap());
        assert!(is_trusted_private_owner(&valid).unwrap());
    }
}
