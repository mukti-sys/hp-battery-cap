//! Hardened Overlapped Win32 Named Pipe server and unprivileged client (`\\.\pipe\VictusChargeCap`).

use crate::acl::{PIPE_SDDL, PipeSecurity, to_wide_null};
use crate::com::WmiError;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use victus_charge_cap_core::{
    IpcRequest, IpcResponse, MAX_IPC_FRAME_BYTES, PIPE_NAME, decode_response_frame,
    encode_request_frame,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_core::PCWSTR;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT_MS: u32 = 2_000;

/// Errors returned by the unprivileged Named Pipe client.
#[derive(Debug, Error)]
pub enum PipeClientError {
    #[error("service is not running or pipe `{PIPE_NAME}` is unavailable ({0})")]
    Unavailable(String),
    #[error("IPC request/response failed: {0}")]
    Protocol(String),
    #[error("IPC timed out waiting for service response")]
    Timeout,
}

/// RAII wrapper around a Win32 `HANDLE` that closes it on drop.
struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Cloneable, thread-safe shutdown signal for unblocking `ConnectNamedPipe`.
#[derive(Clone)]
pub struct PipeStopToken {
    event: Arc<OwnedHandle>,
}

impl PipeStopToken {
    pub fn new() -> Result<Self, WmiError> {
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| WmiError::from_win("CreateEventW(pipe stop)", e))?;
        Ok(Self {
            event: Arc::new(OwnedHandle(handle)),
        })
    }

    pub fn trigger(&self) {
        unsafe {
            let _ = SetEvent(self.event.raw());
        }
    }

    fn raw(&self) -> HANDLE {
        self.event.raw()
    }
}

/// Runs the hardened Named Pipe server loop on the calling thread until `stop` is triggered.
///
/// Uses `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, `nMaxInstances = 1`,
/// and `PIPE_SDDL` continuously so no unprivileged process can squat or hijack the pipe.
pub fn serve_pipe<F>(stop: &PipeStopToken, handler: F) -> Result<(), WmiError>
where
    F: FnMut(&[u8]) -> Vec<u8>,
{
    serve_pipe_named(PIPE_NAME, stop, handler)
}

/// Internal testable pipe server parameterized by `pipe_name`.
pub(crate) fn serve_pipe_named<F>(
    pipe_name_str: &str,
    stop: &PipeStopToken,
    mut handler: F,
) -> Result<(), WmiError>
where
    F: FnMut(&[u8]) -> Vec<u8>,
{
    let security = PipeSecurity::from_sddl(PIPE_SDDL)?;
    let pipe_name = to_wide_null(OsStr::new(pipe_name_str));

    let raw_pipe = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            MAX_IPC_FRAME_BYTES as u32,
            MAX_IPC_FRAME_BYTES as u32,
            IO_TIMEOUT_MS,
            Some(security.as_ptr()),
        )
    };
    if raw_pipe == INVALID_HANDLE_VALUE || raw_pipe.0.is_null() {
        return Err(WmiError::from_win(
            "CreateNamedPipeW",
            windows_core::Error::from_thread(),
        ));
    }
    let pipe = OwnedHandle(raw_pipe);
    let io_event = create_manual_event("CreateEventW(pipe io)")?;

    loop {
        unsafe {
            let _ = ResetEvent(io_event.raw());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.raw(),
            ..Default::default()
        };

        let conn_res = unsafe { ConnectNamedPipe(pipe.raw(), Some(&mut overlapped)) };
        let connected = match conn_res {
            Ok(()) => true,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_CONNECTED {
                    true
                } else if err == ERROR_IO_PENDING {
                    let handles = [io_event.raw(), stop.raw()];
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        let mut dummy = 0u32;
                        unsafe { GetOverlappedResult(pipe.raw(), &overlapped, &mut dummy, false) }
                            .is_ok()
                    } else {
                        unsafe {
                            let _ = CancelIoEx(pipe.raw(), Some(&overlapped));
                        }
                        break;
                    }
                } else {
                    false
                }
            }
        };

        if connected {
            if let Ok(req_frame) = read_line_timeout(pipe.raw(), io_event.raw(), IO_TIMEOUT) {
                let resp = handler(&req_frame);
                let _ = write_all_timeout(pipe.raw(), io_event.raw(), &resp, IO_TIMEOUT);
                unsafe {
                    let _ = FlushFileBuffers(pipe.raw());
                }
            }
            unsafe {
                let _ = DisconnectNamedPipe(pipe.raw());
            }
        } else if unsafe { WaitForSingleObject(stop.raw(), 0) == WAIT_OBJECT_0 } {
            break;
        }
    }

    Ok(())
}

/// Sends a single typed request over `\\.\pipe\VictusChargeCap` from an unprivileged client.
pub fn send_ipc_request(request: &IpcRequest) -> Result<IpcResponse, PipeClientError> {
    send_ipc_request_named(PIPE_NAME, request)
}

pub(crate) fn send_ipc_request_named(
    pipe_name_str: &str,
    request: &IpcRequest,
) -> Result<IpcResponse, PipeClientError> {
    let payload = encode_request_frame(request).map_err(PipeClientError::Protocol)?;
    let pipe_name = to_wide_null(OsStr::new(pipe_name_str));
    let deadline = Instant::now() + IO_TIMEOUT;

    let pipe_handle = loop {
        let res = unsafe {
            CreateFileW(
                PCWSTR(pipe_name.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match res {
            Ok(h) => break OwnedHandle(h),
            Err(err) => {
                let win_err = unsafe { GetLastError() };
                if win_err == ERROR_PIPE_BUSY {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(PipeClientError::Timeout);
                    }
                    let ms = remaining.as_millis().min(u128::from(IO_TIMEOUT_MS)) as u32;
                    let ok = unsafe { WaitNamedPipeW(PCWSTR(pipe_name.as_ptr()), ms) };
                    if !ok.as_bool() {
                        return Err(PipeClientError::Timeout);
                    }
                    continue;
                }
                return Err(PipeClientError::Unavailable(err.message()));
            }
        }
    };

    let io_event = create_manual_event("CreateEventW(client io)")
        .map_err(|e| PipeClientError::Protocol(e.to_string()))?;

    write_all_timeout(pipe_handle.raw(), io_event.raw(), &payload, IO_TIMEOUT)?;
    let resp_bytes = read_line_timeout(pipe_handle.raw(), io_event.raw(), IO_TIMEOUT)?;
    decode_response_frame(&resp_bytes).map_err(PipeClientError::Protocol)
}

fn create_manual_event(context: &str) -> Result<OwnedHandle, WmiError> {
    let h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|e| WmiError::from_win(context, e))?;
    Ok(OwnedHandle(h))
}

fn read_line_timeout(
    pipe: HANDLE,
    io_event: HANDLE,
    timeout: Duration,
) -> Result<Vec<u8>, PipeClientError> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PipeClientError::Timeout);
        }
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };

        let read_res = unsafe { ReadFile(pipe, Some(&mut chunk), None, Some(&mut overlapped)) };
        let bytes_read = match read_res {
            Ok(()) => {
                let mut n = 0u32;
                unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false) }
                    .map_err(|e| PipeClientError::Protocol(e.message()))?;
                n as usize
            }
            Err(err) => {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    let ms = remaining.as_millis().min(u128::from(IO_TIMEOUT_MS)) as u32;
                    let wait = unsafe { WaitForSingleObject(io_event, ms) };
                    if wait == WAIT_TIMEOUT {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&overlapped));
                        }
                        return Err(PipeClientError::Timeout);
                    }
                    if wait != WAIT_OBJECT_0 {
                        return Err(PipeClientError::Protocol(
                            "WaitForSingleObject failed".into(),
                        ));
                    }
                    let mut n = 0u32;
                    if let Err(e) = unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false) }
                    {
                        let end_code = unsafe { GetLastError() };
                        if end_code == ERROR_BROKEN_PIPE || end_code == ERROR_NO_DATA {
                            break;
                        }
                        return Err(PipeClientError::Protocol(e.message()));
                    }
                    n as usize
                } else if code == ERROR_BROKEN_PIPE || code == ERROR_NO_DATA {
                    break;
                } else {
                    return Err(PipeClientError::Protocol(err.message()));
                }
            }
        };

        if bytes_read == 0 {
            break;
        }
        if out.len() + bytes_read > MAX_IPC_FRAME_BYTES {
            return Err(PipeClientError::Protocol(format!(
                "IPC frame exceeded {MAX_IPC_FRAME_BYTES} bytes"
            )));
        }
        out.extend_from_slice(&chunk[..bytes_read]);
        if let Some(pos) = out.iter().position(|&b| b == b'\n') {
            out.truncate(pos + 1);
            return Ok(out);
        }
    }

    if out.is_empty() {
        Err(PipeClientError::Protocol(
            "pipe closed with empty frame".into(),
        ))
    } else {
        Ok(out)
    }
}

fn write_all_timeout(
    pipe: HANDLE,
    io_event: HANDLE,
    mut buf: &[u8],
    timeout: Duration,
) -> Result<(), PipeClientError> {
    let deadline = Instant::now() + timeout;
    while !buf.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PipeClientError::Timeout);
        }
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };

        let write_res = unsafe { WriteFile(pipe, Some(buf), None, Some(&mut overlapped)) };
        let written = match write_res {
            Ok(()) => {
                let mut n = 0u32;
                unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false) }
                    .map_err(|e| PipeClientError::Protocol(e.message()))?;
                n as usize
            }
            Err(err) => {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    let ms = remaining.as_millis().min(u128::from(IO_TIMEOUT_MS)) as u32;
                    let wait = unsafe { WaitForSingleObject(io_event, ms) };
                    if wait == WAIT_TIMEOUT {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&overlapped));
                        }
                        return Err(PipeClientError::Timeout);
                    }
                    if wait != WAIT_OBJECT_0 {
                        return Err(PipeClientError::Protocol(
                            "WaitForSingleObject failed".into(),
                        ));
                    }
                    let mut n = 0u32;
                    unsafe { GetOverlappedResult(pipe, &overlapped, &mut n, false) }
                        .map_err(|e| PipeClientError::Protocol(e.message()))?;
                    n as usize
                } else {
                    return Err(PipeClientError::Protocol(err.message()));
                }
            }
        };

        if written == 0 {
            return Err(PipeClientError::Protocol("WriteFile wrote 0 bytes".into()));
        }
        buf = &buf[written..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use victus_charge_cap_core::{
        BatteryTelemetry, ControllerPhase, FirmwareChargeState, ServiceConfig,
        ServiceStatusSnapshot, decode_request_frame, encode_response_frame,
    };

    #[test]
    fn named_pipe_roundtrip_and_clean_stop() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let test_pipe = format!(
            r"\\.\pipe\VictusChargeCapTest_{}_{}",
            std::process::id(),
            nanos
        );
        let stop = PipeStopToken::new().unwrap();
        let stop_srv = stop.clone();
        let pipe_srv = test_pipe.clone();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = ready_tx.send(());
            serve_pipe_named(&pipe_srv, &stop_srv, |raw| {
                let req = decode_request_frame(raw).unwrap();
                assert_eq!(req, IpcRequest::GetStatus {});
                let resp = IpcResponse::Status(ServiceStatusSnapshot {
                    service_version: "0.1.0".into(),
                    uptime_secs: 7,
                    config: ServiceConfig::default(),
                    limiter_enabled: true,
                    bypass_until_full: false,
                    phase: ControllerPhase::LimitingInhibit,
                    firmware_state: FirmwareChargeState::Inhibit,
                    telemetry: BatteryTelemetry {
                        ac_online: true,
                        charging: false,
                        discharging: false,
                        soc_pct: 80,
                        windows_soc_pct: Some(80),
                        remaining_mwh: Some(51_520),
                        full_charged_mwh: Some(64_402),
                        voltage_mv: Some(16_100),
                        charge_rate_mw: Some(0),
                        discharge_rate_mw: Some(0),
                        cycle_count: Some(154),
                        temperature_deci_k: None,
                    },
                    last_write_utc: None,
                    drift_count: 0,
                    consecutive_errors: 0,
                    fault_reason: None,
                });
                encode_response_frame(&resp).unwrap()
            })
        });

        ready_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let resp = send_ipc_request_named(&test_pipe, &IpcRequest::GetStatus {}).unwrap();
        match resp {
            IpcResponse::Status(snap) => {
                assert_eq!(snap.uptime_secs, 7);
                assert_eq!(snap.telemetry.soc_pct, 80);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        stop.trigger();
        handle.join().unwrap().unwrap();
    }
}
