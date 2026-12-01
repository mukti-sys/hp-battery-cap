//! Typed Named Pipe JSON IPC protocol shared by service, CLI, and future tray UI.

use crate::model::{BatteryTelemetry, ControllerPhase, FaultReason, FirmwareChargeState};
use crate::service_config::ServiceConfig;
use serde::{Deserialize, Serialize};

pub const PIPE_NAME: &str = r"\\.\pipe\VictusChargeCap";
pub const MAX_IPC_FRAME_BYTES: usize = 4096;

/// Client-to-service IPC request (single newline-terminated JSON object, <= 4096 bytes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcRequest {
    GetStatus {},
    SetLimits { stop_pct: u8, start_pct: u8 },
    SetBypass { enabled: bool },
    SetLimiterEnabled { enabled: bool },
    SetDebugTelemetry { enabled: bool },
}

/// Live service status snapshot served over IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatusSnapshot {
    pub service_version: String,
    pub uptime_secs: u64,
    pub config: ServiceConfig,
    pub limiter_enabled: bool,
    pub bypass_until_full: bool,
    pub phase: ControllerPhase,
    pub firmware_state: FirmwareChargeState,
    pub telemetry: BatteryTelemetry,
    pub last_write_utc: Option<String>,
    pub drift_count: u64,
    pub consecutive_errors: u32,
    pub fault_reason: Option<FaultReason>,
}

/// Service-to-client IPC response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Status(ServiceStatusSnapshot),
    Ok {
        message: String,
        status: ServiceStatusSnapshot,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Parses a single IPC request frame, enforcing the 4 KiB maximum frame size.
pub fn decode_request_frame(raw: &[u8]) -> Result<IpcRequest, String> {
    if raw.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "request frame size {} exceeds {MAX_IPC_FRAME_BYTES} byte limit",
            raw.len()
        ));
    }
    let text =
        std::str::from_utf8(raw).map_err(|_| "request frame is not valid UTF-8".to_string())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty IPC request".to_string());
    }
    serde_json::from_str::<IpcRequest>(trimmed).map_err(|e| format!("invalid IPC request: {e}"))
}

/// Serializes an IPC request into a newline-terminated JSON frame within 4096 bytes.
pub fn encode_request_frame(req: &IpcRequest) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec(req).map_err(|e| format!("encode request failed: {e}"))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_IPC_FRAME_BYTES {
        return Err("encoded request exceeds 4096 byte limit".to_string());
    }
    Ok(bytes)
}

/// Serializes an IPC response into a newline-terminated JSON frame within 4096 bytes.
pub fn encode_response_frame(resp: &IpcResponse) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec(resp).map_err(|e| format!("encode response failed: {e}"))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_IPC_FRAME_BYTES {
        return Err("encoded response exceeds 4096 byte limit".to_string());
    }
    Ok(bytes)
}

/// Parses an IPC response frame returned by the service, enforcing the 4 KiB cap.
pub fn decode_response_frame(raw: &[u8]) -> Result<IpcResponse, String> {
    if raw.len() > MAX_IPC_FRAME_BYTES {
        return Err(format!(
            "response frame size {} exceeds {MAX_IPC_FRAME_BYTES} byte limit",
            raw.len()
        ));
    }
    serde_json::from_slice::<IpcResponse>(raw).map_err(|e| format!("invalid response JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> ServiceStatusSnapshot {
        ServiceStatusSnapshot {
            service_version: "0.1.0".into(),
            uptime_secs: 42,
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
            last_write_utc: Some("2026-11-30T18:00:00Z".into()),
            drift_count: 0,
            consecutive_errors: 0,
            fault_reason: None,
        }
    }

    #[test]
    fn ipc_request_and_response_roundtrip() {
        for req in [
            IpcRequest::GetStatus {},
            IpcRequest::SetLimits {
                stop_pct: 80,
                start_pct: 75,
            },
            IpcRequest::SetBypass { enabled: true },
            IpcRequest::SetLimiterEnabled { enabled: false },
            IpcRequest::SetDebugTelemetry { enabled: true },
        ] {
            let frame = encode_request_frame(&req).unwrap();
            let decoded = decode_request_frame(&frame).unwrap();
            assert_eq!(req, decoded);
        }

        let resp = IpcResponse::Ok {
            message: "limits updated".into(),
            status: sample_snapshot(),
        };
        let encoded = encode_response_frame(&resp).unwrap();
        let decoded: IpcResponse = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(resp, decoded);
    }

    #[test]
    fn ipc_rejects_unknown_fields_and_oversize_frames() {
        assert!(decode_request_frame(br#"{"op":"get_status","extra":true}"#).is_err());
        assert!(
            decode_request_frame(
                br#"{"op":"set_limits","stop_pct":80,"start_pct":75,"shell":"cmd"}"#
            )
            .is_err()
        );
        assert!(decode_request_frame(br#"{"op":"raw_wmi","code":512}"#).is_err());

        let big = vec![b' '; MAX_IPC_FRAME_BYTES + 1];
        assert!(decode_request_frame(&big).is_err());
    }
}
