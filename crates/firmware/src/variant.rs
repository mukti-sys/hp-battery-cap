//! RAII `VARIANT` and `SAFEARRAY` wrappers with null and integer-coercion handling.

use crate::com::{WmiError, WmiObject};
use std::mem::ManuallyDrop;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetDim,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_EMPTY, VT_I1, VT_I2, VT_I4, VT_I8, VT_INT,
    VT_NULL, VT_UI1, VT_UI2, VT_UI4, VT_UI8, VT_UINT, VT_UNKNOWN, VariantClear,
};
use windows::Win32::System::Wmi::IWbemClassObject;
use windows_core::{IUnknown, Interface};

/// RAII wrapper around Win32 `VARIANT` that calls `VariantClear` on drop.
pub struct OwnedVariant(VARIANT);

impl OwnedVariant {
    pub fn empty() -> Self {
        Self(VARIANT::default())
    }

    pub fn as_ptr(&self) -> *const VARIANT {
        &self.0
    }

    pub fn as_mut_ptr(&mut self) -> *mut VARIANT {
        &mut self.0
    }

    /// Constructs a `VT_I4` variant (the `VARTYPE` WMI uses for CIM `uint32` inputs).
    pub fn from_u32(value: u32) -> Self {
        let mut var = VARIANT::default();
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = value as i32;
        }
        Self(var)
    }

    /// Constructs a `VT_ARRAY | VT_UI1` SAFEARRAY variant from raw bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WmiError> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| WmiError::Protocol("byte array exceeds u32::MAX".into()))?;
        let psa = unsafe { SafeArrayCreateVector(VT_UI1, 0, len) };
        if psa.is_null() {
            return Err(WmiError::Protocol(
                "SafeArrayCreateVector returned null".into(),
            ));
        }

        if !bytes.is_empty() {
            let copy_res = (|| -> Result<(), WmiError> {
                let lock = SafeArrayLock::acquire(psa)?;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        lock.ptr.cast::<u8>(),
                        bytes.len(),
                    );
                }
                Ok(())
            })();
            if let Err(err) = copy_res {
                unsafe {
                    let _ = SafeArrayDestroy(psa);
                }
                return Err(err);
            }
        }

        let mut var = VARIANT::default();
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VARENUM(VT_ARRAY.0 | VT_UI1.0);
            inner.Anonymous.parray = psa;
        }
        Ok(Self(var))
    }

    /// Constructs a `VT_UNKNOWN` embedded-object variant.
    pub fn from_object(obj: &WmiObject) -> Result<Self, WmiError> {
        let unknown: IUnknown = obj
            .0
            .cast()
            .map_err(|e| WmiError::from_win("cast IWbemClassObject to IUnknown", e))?;
        let mut var = VARIANT::default();
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_UNKNOWN;
            inner.Anonymous.punkVal = ManuallyDrop::new(Some(unknown));
        }
        Ok(Self(var))
    }

    fn vt(&self) -> u16 {
        unsafe { self.0.Anonymous.Anonymous.vt.0 }
    }

    fn is_null_or_empty(&self) -> bool {
        let vt = self.vt();
        vt == VT_NULL.0 || vt == VT_EMPTY.0
    }

    /// Decodes a boolean variant, returning `Ok(None)` for `VT_NULL` / `VT_EMPTY`.
    pub fn as_bool(&self, prop: &str) -> Result<Option<bool>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        if vt == VT_BOOL.0 {
            let val = unsafe { self.0.Anonymous.Anonymous.Anonymous.boolVal.as_bool() };
            return Ok(Some(val));
        }
        if let Some(raw) = self.as_raw_u32(prop)? {
            return Ok(Some(raw != 0));
        }
        Ok(None)
    }

    /// Decodes a `VT_BSTR` variant, returning `Ok(None)` for `VT_NULL` / `VT_EMPTY`.
    pub fn as_string(&self, prop: &str) -> Result<Option<String>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        if vt != VT_BSTR.0 {
            return Err(WmiError::Protocol(format!(
                "property `{prop}` expected VT_BSTR, got VARTYPE {vt}"
            )));
        }
        let s = unsafe { self.0.Anonymous.Anonymous.Anonymous.bstrVal.to_string() };
        Ok(Some(s))
    }

    /// Decodes a non-negative `u32` across `VT_UI1/I1/UI2/I2/UI4/I4/UI8/I8/UINT/INT`.
    pub fn as_u32(&self, prop: &str) -> Result<Option<u32>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        let inner = unsafe { &self.0.Anonymous.Anonymous.Anonymous };
        let val = match VARENUM(vt) {
            VT_UI1 => u32::from(unsafe { inner.bVal }),
            VT_I1 => {
                let v = unsafe { inner.cVal };
                u32::try_from(v).map_err(|_| negative_err(prop, i64::from(v)))?
            }
            VT_UI2 => u32::from(unsafe { inner.uiVal }),
            VT_I2 => {
                let v = unsafe { inner.iVal };
                u32::try_from(v).map_err(|_| negative_err(prop, i64::from(v)))?
            }
            VT_UI4 => unsafe { inner.ulVal },
            VT_UINT => unsafe { inner.uintVal },
            VT_I4 => {
                let v = unsafe { inner.lVal };
                u32::try_from(v).map_err(|_| negative_err(prop, i64::from(v)))?
            }
            VT_INT => {
                let v = unsafe { inner.intVal };
                u32::try_from(v).map_err(|_| negative_err(prop, i64::from(v)))?
            }
            VT_UI8 => {
                let v = unsafe { inner.ullVal };
                u32::try_from(v).map_err(|_| overflow_err(prop, v))?
            }
            VT_I8 => {
                let v = unsafe { inner.llVal };
                u32::try_from(v).map_err(|_| negative_err(prop, v))?
            }
            _ => {
                return Err(WmiError::Protocol(format!(
                    "property `{prop}` cannot convert VARTYPE {vt} to u32"
                )));
            }
        };
        Ok(Some(val))
    }

    /// Decodes a 32-bit integer preserving raw bit pattern (used for ACPI sentinel rates).
    pub fn as_raw_u32(&self, prop: &str) -> Result<Option<u32>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        let inner = unsafe { &self.0.Anonymous.Anonymous.Anonymous };
        let raw = match VARENUM(vt) {
            VT_UI1 => u32::from(unsafe { inner.bVal }),
            VT_I1 => (unsafe { inner.cVal } as i32) as u32,
            VT_UI2 => u32::from(unsafe { inner.uiVal }),
            VT_I2 => (unsafe { inner.iVal } as i32) as u32,
            VT_UI4 => unsafe { inner.ulVal },
            VT_UINT => unsafe { inner.uintVal },
            VT_I4 => (unsafe { inner.lVal }) as u32,
            VT_INT => (unsafe { inner.intVal }) as u32,
            _ => {
                return Err(WmiError::Protocol(format!(
                    "property `{prop}` expected 32-bit integer VARTYPE, got {vt}"
                )));
            }
        };
        Ok(Some(raw))
    }

    /// Decodes a `VT_ARRAY | VT_UI1` variant using RAII SAFEARRAY access and bounds checks.
    pub fn as_bytes(&self, prop: &str) -> Result<Option<Vec<u8>>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        if vt != (VT_ARRAY.0 | VT_UI1.0) {
            return Err(WmiError::Protocol(format!(
                "property `{prop}` expected VT_ARRAY|VT_UI1, got VARTYPE {vt}"
            )));
        }

        let psa = unsafe { self.0.Anonymous.Anonymous.Anonymous.parray };
        if psa.is_null() {
            return Ok(Some(Vec::new()));
        }

        let dims = unsafe { SafeArrayGetDim(psa) };
        if dims != 1 {
            return Err(WmiError::Protocol(format!(
                "property `{prop}` SAFEARRAY expected 1 dimension, got {dims}"
            )));
        }

        let lbound = unsafe { SafeArrayGetLBound(psa, 1) }
            .map_err(|e| WmiError::from_win(format!("SafeArrayGetLBound({prop})"), e))?;
        let ubound = unsafe { SafeArrayGetUBound(psa, 1) }
            .map_err(|e| WmiError::from_win(format!("SafeArrayGetUBound({prop})"), e))?;

        if ubound < lbound {
            return Ok(Some(Vec::new()));
        }

        let count = usize::try_from(i64::from(ubound) - i64::from(lbound) + 1).map_err(|_| {
            WmiError::Protocol(format!("property `{prop}` invalid SAFEARRAY bounds"))
        })?;
        let lock = SafeArrayLock::acquire(psa)?;
        let slice = unsafe { std::slice::from_raw_parts(lock.ptr.cast::<u8>(), count) };
        Ok(Some(slice.to_vec()))
    }

    /// Decodes a `VT_UNKNOWN` property into an `IWbemClassObject` wrapper.
    pub fn as_object(&self, prop: &str) -> Result<Option<WmiObject>, WmiError> {
        if self.is_null_or_empty() {
            return Ok(None);
        }
        let vt = self.vt();
        if vt != VT_UNKNOWN.0 {
            return Err(WmiError::Protocol(format!(
                "property `{prop}` expected VT_UNKNOWN, got VARTYPE {vt}"
            )));
        }
        let unk = unsafe {
            self.0
                .Anonymous
                .Anonymous
                .Anonymous
                .punkVal
                .as_ref()
                .ok_or_else(|| WmiError::Protocol(format!("property `{prop}` null IUnknown")))?
        };
        let obj: IWbemClassObject = unk
            .cast()
            .map_err(|e| WmiError::from_win(format!("cast `{prop}` to IWbemClassObject"), e))?;
        Ok(Some(WmiObject(obj)))
    }
}

impl Drop for OwnedVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

/// RAII guard for `SafeArrayAccessData` / `SafeArrayUnaccessData`.
struct SafeArrayLock {
    psa: *const SAFEARRAY,
    ptr: *mut core::ffi::c_void,
}

impl SafeArrayLock {
    fn acquire(psa: *const SAFEARRAY) -> Result<Self, WmiError> {
        let mut ptr = std::ptr::null_mut();
        unsafe { SafeArrayAccessData(psa, &mut ptr) }
            .map_err(|e| WmiError::from_win("SafeArrayAccessData", e))?;
        Ok(Self { psa, ptr })
    }
}

impl Drop for SafeArrayLock {
    fn drop(&mut self) {
        unsafe {
            let _ = SafeArrayUnaccessData(self.psa);
        }
    }
}

fn negative_err(prop: &str, v: i64) -> WmiError {
    WmiError::Protocol(format!(
        "property `{prop}` had unexpected negative value {v}"
    ))
}

fn overflow_err(prop: &str, v: u64) -> WmiError {
    WmiError::Protocol(format!("property `{prop}` value {v} overflows u32"))
}
