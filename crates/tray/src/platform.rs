//! Unprivileged Win32 helpers: single-instance mutex, HKCU Run key, logs launcher, and message window.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, GetLastError, HANDLE,
    HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSEXW, WNDPROC,
};
use windows_core::{HRESULT, PCWSTR};

pub const WM_TRAY_MENU: u32 = WM_APP + 1;
pub const WM_TRAY_UPDATE: u32 = WM_APP + 2;
pub const WM_TRAY_QUIT: u32 = WM_APP + 3;
pub const TIMER_ID_POLL: usize = 1;

const MUTEX_NAME: &str = r"Local\VictusChargeCapTray";
const HKCU_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const HKCU_RUN_VALUE: &str = "VictusChargeCapTray";
const INSTALLED_TRAY_EXE: &str = r"C:\Program Files\VictusChargeCap\victus-cap-tray.exe";

/// Thread-safe handle wrapper for posting custom messages to the hidden UI window.
#[derive(Clone, Copy)]
pub struct UiWindowHandle(isize);

impl UiWindowHandle {
    pub fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }

    pub fn post(&self, msg: u32) {
        let hwnd = HWND(self.0 as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Per-user single-instance named mutex guard.
pub struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    /// Returns `Ok(Some(guard))` if this process is the first instance,
    /// or `Ok(None)` if another tray instance is already running.
    pub fn acquire() -> Result<Option<Self>, String> {
        let name = to_wide_null(OsStr::new(MUTEX_NAME));
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
            .map_err(|e| format!("CreateMutexW failed: {e}"))?;
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Checks whether `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\VictusChargeCapTray` exists.
pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide_null(OsStr::new(HKCU_RUN_SUBKEY));
    let val_name = to_wide_null(OsStr::new(HKCU_RUN_VALUE));
    let mut hkey = HKEY::default();

    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return false;
    }

    let mut val_type = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    let query_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    query_err == ERROR_SUCCESS && size > 0
}

/// Sets or removes the per-user HKCU Run startup entry (no Admin required).
pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let subkey = to_wide_null(OsStr::new(HKCU_RUN_SUBKEY));
    let val_name = to_wide_null(OsStr::new(HKCU_RUN_VALUE));

    if enabled {
        let exe_path = preferred_tray_exe_path()?;
        let quoted = format!("\"{}\"", exe_path.display());
        let wide_val = to_wide_null(OsStr::new(&quoted));
        let byte_slice = unsafe {
            std::slice::from_raw_parts(wide_val.as_ptr().cast::<u8>(), wide_val.len() * 2)
        };

        let mut hkey = HKEY::default();
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(format!(
                "RegCreateKeyExW failed: {}",
                windows_core::Error::from_hresult(HRESULT::from_win32(err.0))
            ));
        }

        let set_err = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                None,
                REG_SZ,
                Some(byte_slice),
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if set_err != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW failed: {}",
                windows_core::Error::from_hresult(HRESULT::from_win32(set_err.0))
            ));
        }
        Ok(())
    } else {
        let mut hkey = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open_err != ERROR_SUCCESS {
            return Err(format!(
                "RegOpenKeyExW failed: {}",
                windows_core::Error::from_hresult(HRESULT::from_win32(open_err.0))
            ));
        }

        let del_err = unsafe { RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr())) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if del_err != ERROR_SUCCESS && del_err != ERROR_FILE_NOT_FOUND {
            return Err(format!(
                "RegDeleteValueW failed: {}",
                windows_core::Error::from_hresult(HRESULT::from_win32(del_err.0))
            ));
        }
        Ok(())
    }
}

fn preferred_tray_exe_path() -> Result<PathBuf, String> {
    let installed = PathBuf::from(INSTALLED_TRAY_EXE);
    if installed.is_file() {
        return Ok(installed);
    }
    std::env::current_exe().map_err(|e| format!("failed resolving tray executable path: {e}"))
}

/// Resolves `%ProgramData%\VictusChargeCap\logs` (or its parent if `logs` does not exist yet).
pub fn logs_folder_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let logs_dir = base.join("VictusChargeCap").join("logs");
    if logs_dir.exists() {
        logs_dir
    } else {
        base.join("VictusChargeCap")
    }
}

/// Opens the logs folder in Windows Explorer without pumping UI-thread COM/Shell messages.
pub fn open_logs_folder() {
    let target = logs_folder_path();
    let _ = Command::new("explorer.exe").arg(target).spawn();
}

/// Creates a hidden `HWND_MESSAGE` window for running the tray event loop cleanly.
pub fn create_message_window(wndproc: WNDPROC) -> Result<HWND, String> {
    let hmodule = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
    let hinstance = HINSTANCE(hmodule.0);
    let class_name = to_wide_null(OsStr::new("VictusChargeCapTrayMsgWnd"));

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: wndproc,
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(format!(
            "RegisterClassExW failed: {}",
            windows_core::Error::from_thread()
        ));
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_ID_POLL, 250, None);
    }
    Ok(hwnd)
}

/// Runs the standard Win32 message loop until `WM_QUIT`.
pub fn run_message_loop() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn cleanup_window(hwnd: HWND) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_ID_POLL);
        let _ = DestroyWindow(hwnd);
    }
}

pub unsafe fn default_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn timer_msg() -> u32 {
    WM_TIMER
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}
