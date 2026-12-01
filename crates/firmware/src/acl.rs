//! Windows SDDL security descriptors for hardened `%ProgramData%` directories and Named Pipes.

use crate::com::WmiError;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows_core::{BOOL, HRESULT, PCWSTR};

/// Protected DACL for `%ProgramData%\VictusChargeCap` and `logs\`:
/// SYSTEM + Administrators = Full Control (`FA`), Builtin Users = Read & Execute (`FRFX`).
pub const DATA_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";

/// Protected DACL for `\\.\pipe\VictusChargeCap`:
/// SYSTEM + Administrators = Generic All (`GA`), Interactive Users (`IU`) = Generic Read/Write (`GRGW`).
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

/// RAII wrapper around a Win32 security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
pub struct SecurityDescriptor {
    raw: PSECURITY_DESCRIPTOR,
}

impl SecurityDescriptor {
    /// Parses an SDDL string into an owned `PSECURITY_DESCRIPTOR`.
    pub fn from_sddl(sddl: &str) -> Result<Self, WmiError> {
        let wide = to_wide_null(sddl.as_ref());
        let mut raw = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut raw,
                None,
            )
        }
        .map_err(|e| {
            WmiError::from_win("ConvertStringSecurityDescriptorToSecurityDescriptorW", e)
        })?;

        if raw.is_invalid() {
            return Err(WmiError::Protocol(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW returned null descriptor"
                    .into(),
            ));
        }
        Ok(Self { raw })
    }

    pub fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.raw
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        if !self.raw.is_invalid() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.raw.0)));
            }
        }
    }
}

/// Owns a `SecurityDescriptor` alongside a `SECURITY_ATTRIBUTES` pointing to it.
pub struct PipeSecurity {
    _sd: SecurityDescriptor,
    sa: SECURITY_ATTRIBUTES,
}

impl PipeSecurity {
    /// Builds `SECURITY_ATTRIBUTES` for `CreateNamedPipeW` from an SDDL string.
    pub fn from_sddl(sddl: &str) -> Result<Self, WmiError> {
        let sd = SecurityDescriptor::from_sddl(sddl)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.raw().0,
            bInheritHandle: BOOL(0),
        };
        Ok(Self { _sd: sd, sa })
    }

    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.sa
    }
}

/// Applies a protected DACL from `sddl` onto a filesystem directory or file path.
pub fn apply_protected_dacl(path: &Path, sddl: &str) -> Result<(), WmiError> {
    let sd = SecurityDescriptor::from_sddl(sddl)?;
    let mut dacl_present = BOOL(0);
    let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL(0);

    unsafe {
        GetSecurityDescriptorDacl(
            sd.raw(),
            &mut dacl_present,
            &mut dacl_ptr,
            &mut dacl_defaulted,
        )
    }
    .map_err(|e| WmiError::from_win("GetSecurityDescriptorDacl", e))?;

    if !dacl_present.as_bool() || dacl_ptr.is_null() {
        return Err(WmiError::Protocol(
            "SDDL descriptor did not contain a present DACL".into(),
        ));
    }

    let wide_path = to_wide_null(path.as_os_str());
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl_ptr),
            None,
        )
    };

    if status != ERROR_SUCCESS {
        return Err(WmiError::from_win(
            format!("SetNamedSecurityInfoW({})", path.display()),
            windows_core::Error::from_hresult(HRESULT::from_win32(status.0)),
        ));
    }
    Ok(())
}

pub(crate) fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_data_dir_and_pipe_sddl() {
        let dir_sd = SecurityDescriptor::from_sddl(DATA_DIR_SDDL).unwrap();
        assert!(!dir_sd.raw().is_invalid());

        let pipe_sec = PipeSecurity::from_sddl(PIPE_SDDL).unwrap();
        assert!(!unsafe { (*pipe_sec.as_ptr()).lpSecurityDescriptor.is_null() });
    }
}
