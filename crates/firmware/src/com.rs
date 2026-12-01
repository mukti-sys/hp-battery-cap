//! COM initialization and WMI namespace/object helpers for Windows.

use crate::variant::OwnedVariant;
use std::sync::Once;
use thiserror::Error;
use windows::Win32::Foundation::{E_ACCESSDENIED, RPC_E_CHANGED_MODE, RPC_E_TOO_LATE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WBEM_E_ACCESS_DENIED,
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_FLAG_RETURN_WBEM_COMPLETE,
    WBEM_S_FALSE, WbemLocator,
};
use windows_core::{BSTR, HRESULT, PCWSTR};

const WBEM_INFINITE: i32 = -1;
static SECURITY_INIT: Once = Once::new();

/// Errors produced by COM/WMI initialization, queries, or method execution.
#[derive(Debug, Error)]
pub enum WmiError {
    #[error(
        "access denied while accessing `{context}` (run from an elevated Administrator terminal)"
    )]
    AccessDenied { context: String },
    #[error("WMI call failed ({context}): {source}")]
    Windows {
        context: String,
        #[source]
        source: windows_core::Error,
    },
    #[error("firmware rejected command {command} (rwReturnCode={rw_return_code}: {desc})")]
    FirmwareRejected {
        command: u32,
        rw_return_code: u32,
        desc: String,
    },
    #[error("post-write readback mismatch (expected {expected}, got {actual})")]
    ReadbackMismatch {
        expected: String,
        actual: victus_charge_cap_core::FirmwareChargeState,
    },
    #[error("{0}")]
    Protocol(String),
}

impl WmiError {
    pub fn from_win(context: impl Into<String>, err: windows_core::Error) -> Self {
        let context = context.into();
        if is_access_denied_hr(err.code()) {
            Self::AccessDenied { context }
        } else {
            Self::Windows {
                context,
                source: err,
            }
        }
    }

    pub fn is_access_denied(&self) -> bool {
        matches!(self, Self::AccessDenied { .. })
    }
}

fn is_access_denied_hr(hr: HRESULT) -> bool {
    hr == E_ACCESSDENIED || hr.0 == WBEM_E_ACCESS_DENIED.0
}

/// RAII guard for per-thread COM initialization.
///
/// Only calls `CoUninitialize` when this guard actually initialized COM on the current thread
/// (never when `CoInitializeEx` returned `RPC_E_CHANGED_MODE`).
pub struct ComApartment {
    should_uninitialize: bool,
}

impl ComApartment {
    /// Ensures COM is initialized on the calling thread and process proxy security is set once.
    pub fn enter() -> Result<Self, WmiError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninitialize = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(WmiError::from_win(
                "CoInitializeEx",
                windows_core::Error::from(hr),
            ));
        };

        let mut sec_err: Option<windows_core::Error> = None;
        SECURITY_INIT.call_once(|| unsafe {
            if let Err(err) = CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            ) && err.code() != RPC_E_TOO_LATE
            {
                sec_err = Some(err);
            }
        });
        if let Some(err) = sec_err {
            if should_uninitialize {
                unsafe { CoUninitialize() };
            }
            return Err(WmiError::from_win("CoInitializeSecurity", err));
        }

        Ok(Self {
            should_uninitialize,
        })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

/// Connected WMI namespace proxy with impersonation blanket applied.
pub struct WmiNamespace {
    services: IWbemServices,
}

impl WmiNamespace {
    /// Connects to a WMI namespace such as `root\wmi` or `root\cimv2`.
    pub fn connect(namespace: &str) -> Result<Self, WmiError> {
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| WmiError::from_win("CoCreateInstance(WbemLocator)", e))?;

        let empty = BSTR::new();
        let ns_bstr = BSTR::from(namespace);
        let services =
            unsafe { locator.ConnectServer(&ns_bstr, &empty, &empty, &empty, 0, &empty, None) }
                .map_err(|e| WmiError::from_win(format!("ConnectServer({namespace})"), e))?;

        unsafe {
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
        }
        .map_err(|e| WmiError::from_win(format!("CoSetProxyBlanket({namespace})"), e))?;

        Ok(Self { services })
    }

    /// Executes a WQL query and returns all resulting objects (empty `Vec` if zero rows).
    pub fn query(&self, wql: &str) -> Result<Vec<WmiObject>, WmiError> {
        let lang = BSTR::from("WQL");
        let query = BSTR::from(wql);
        let flags = WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY;
        let enumerator: IEnumWbemClassObject =
            unsafe { self.services.ExecQuery(&lang, &query, flags, None) }
                .map_err(|e| WmiError::from_win(format!("ExecQuery({wql})"), e))?;

        let mut results = Vec::new();
        loop {
            let mut row = [None];
            let mut returned: u32 = 0;
            let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut row, &mut returned) };
            if hr.is_err() {
                return Err(WmiError::from_win(
                    format!("IEnumWbemClassObject::Next({wql})"),
                    windows_core::Error::from(hr),
                ));
            }
            if returned == 0 {
                break;
            }
            if let Some(obj) = row[0].take() {
                results.push(WmiObject(obj));
            }
            if hr.0 == WBEM_S_FALSE.0 {
                break;
            }
        }
        Ok(results)
    }

    /// Returns the first object matching `SELECT * FROM <class>`, or `None` if zero rows.
    pub fn first_of(&self, class: &str) -> Result<Option<WmiObject>, WmiError> {
        let rows = self.query(&format!("SELECT * FROM {class}"))?;
        Ok(rows.into_iter().next())
    }

    /// Returns a WMI class definition suitable for `spawn_instance` or `method_input`.
    pub fn class(&self, name: &str) -> Result<WmiObject, WmiError> {
        let name_bstr = BSTR::from(name);
        let mut obj = None;
        unsafe {
            self.services.GetObject(
                &name_bstr,
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                Some(&mut obj),
                None,
            )
        }
        .map_err(|e| WmiError::from_win(format!("GetObject({name})"), e))?;

        obj.map(WmiObject)
            .ok_or_else(|| WmiError::Protocol(format!("WMI class `{name}` returned null object")))
    }

    /// Invokes a WMI method on `object_path` and returns its output parameters object.
    pub fn exec_method(
        &self,
        object_path: &str,
        method: &str,
        input: &WmiObject,
    ) -> Result<WmiObject, WmiError> {
        let path_bstr = BSTR::from(object_path);
        let method_bstr = BSTR::from(method);
        let mut output = None;
        unsafe {
            self.services.ExecMethod(
                &path_bstr,
                &method_bstr,
                Default::default(),
                None,
                &input.0,
                Some(&mut output),
                None,
            )
        }
        .map_err(|e| WmiError::from_win(format!("ExecMethod({object_path}.{method})"), e))?;

        output.map(WmiObject).ok_or_else(|| {
            WmiError::Protocol(format!(
                "ExecMethod({object_path}.{method}) returned no OutParams"
            ))
        })
    }
}

/// Safe wrapper over `IWbemClassObject`.
pub struct WmiObject(pub(crate) IWbemClassObject);

impl WmiObject {
    /// Spawns a new instance from a WMI class definition or signature object.
    pub fn spawn_instance(&self) -> Result<Self, WmiError> {
        let obj = unsafe { self.0.SpawnInstance(0) }
            .map_err(|e| WmiError::from_win("SpawnInstance", e))?;
        Ok(Self(obj))
    }

    /// Spawns a fresh in-parameters instance for `method` on this WMI class definition.
    pub fn method_input(&self, method: &str) -> Result<Self, WmiError> {
        let wide = BSTR::from(method);
        let mut sig = None;
        unsafe {
            self.0
                .GetMethod(PCWSTR(wide.as_ptr()), 0, &mut sig, std::ptr::null_mut())
        }
        .map_err(|e| WmiError::from_win(format!("GetMethod({method})"), e))?;

        let sig = sig.ok_or_else(|| {
            WmiError::Protocol(format!("WMI method `{method}` has no input signature"))
        })?;
        Self(sig).spawn_instance()
    }

    /// Reads a property into an RAII `OwnedVariant`.
    pub fn get(&self, name: &str) -> Result<OwnedVariant, WmiError> {
        let wide = BSTR::from(name);
        let mut var = OwnedVariant::empty();
        unsafe {
            self.0
                .Get(PCWSTR(wide.as_ptr()), 0, var.as_mut_ptr(), None, None)
        }
        .map_err(|e| WmiError::from_win(format!("Get({name})"), e))?;
        Ok(var)
    }

    /// Writes a property from an `OwnedVariant`.
    pub fn put(&self, name: &str, value: &OwnedVariant) -> Result<(), WmiError> {
        let wide = BSTR::from(name);
        unsafe { self.0.Put(PCWSTR(wide.as_ptr()), 0, value.as_ptr(), 0) }
            .map_err(|e| WmiError::from_win(format!("Put({name})"), e))
    }

    pub fn get_bool(&self, name: &str) -> Result<Option<bool>, WmiError> {
        self.get(name)?.as_bool(name)
    }

    pub fn get_string(&self, name: &str) -> Result<Option<String>, WmiError> {
        self.get(name)?.as_string(name)
    }

    pub fn get_u32(&self, name: &str) -> Result<Option<u32>, WmiError> {
        self.get(name)?.as_u32(name)
    }

    pub fn get_raw_u32(&self, name: &str) -> Result<Option<u32>, WmiError> {
        self.get(name)?.as_raw_u32(name)
    }

    pub fn get_bytes(&self, name: &str) -> Result<Option<Vec<u8>>, WmiError> {
        self.get(name)?.as_bytes(name)
    }

    pub fn get_object(&self, name: &str) -> Result<Option<WmiObject>, WmiError> {
        self.get(name)?.as_object(name)
    }
}
