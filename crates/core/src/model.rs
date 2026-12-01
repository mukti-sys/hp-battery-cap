//! Domain types shared across core policy, firmware diagnostics, and CLI output.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Firmware charge state reported by `hpqBIntM` (`Command = 1, CommandType = 0x2B`, `Data[0]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "code", rename_all = "snake_case")]
pub enum FirmwareChargeState {
    AutoIdle,
    AutoCharging,
    Discharging,
    Hold,
    Inhibit,
    Unknown(u8),
}

impl FirmwareChargeState {
    /// Decodes `OutData.Data[0]` from `hpqBIOSInt4` (`GBCC`).
    pub fn from_gbcc_byte(byte: u8) -> Self {
        match byte {
            0 => Self::AutoIdle,
            1 => Self::AutoCharging,
            2 => Self::Discharging,
            3 => Self::Hold,
            4 => Self::Inhibit,
            other => Self::Unknown(other),
        }
    }

    /// Raw firmware byte value.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::AutoIdle => 0,
            Self::AutoCharging => 1,
            Self::Discharging => 2,
            Self::Hold => 3,
            Self::Inhibit => 4,
            Self::Unknown(code) => code,
        }
    }

    /// Returns true if firmware is in stock auto mode (idle or actively charging).
    pub fn is_auto(self) -> bool {
        matches!(self, Self::AutoIdle | Self::AutoCharging)
    }

    /// Returns true if firmware is actively inhibiting charge (`SBIS`).
    pub fn is_inhibit(self) -> bool {
        matches!(self, Self::Inhibit)
    }

    /// Returns true if firmware is in slow-charge hold mode (`SBTC`).
    pub fn is_hold(self) -> bool {
        matches!(self, Self::Hold)
    }

    /// Returns true if firmware returned an unrecognized mode byte.
    pub fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown(_))
    }
}

impl fmt::Display for FirmwareChargeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AutoIdle => write!(f, "auto (0)"),
            Self::AutoCharging => write!(f, "auto / charging (1)"),
            Self::Discharging => write!(f, "discharging (2)"),
            Self::Hold => write!(f, "hold / SBTC (3)"),
            Self::Inhibit => write!(f, "inhibit / SBIS (4)"),
            Self::Unknown(code) => write!(f, "unknown ({code})"),
        }
    }
}

/// Closed allowlist of writable firmware modes (no raw opcodes accepted anywhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredChargeMode {
    Auto,
    Inhibit,
}

impl DesiredChargeMode {
    /// Returns the verified little-endian `u32` payload word for `SBCC` (`Command = 2, Type = 0x2B`).
    pub fn to_sbcc_dword(self) -> u32 {
        match self {
            Self::Auto => 0x0000,
            Self::Inhibit => 0x0500,
        }
    }
}

/// Snapshot of system battery telemetry normalized from WMI/Win32 battery classes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryTelemetry {
    pub ac_online: bool,
    pub charging: bool,
    pub discharging: bool,
    pub soc_pct: u8,
    pub windows_soc_pct: Option<u8>,
    pub remaining_mwh: Option<u32>,
    pub full_charged_mwh: Option<u32>,
    pub voltage_mv: Option<u32>,
    pub charge_rate_mw: Option<u32>,
    pub discharge_rate_mw: Option<u32>,
    pub cycle_count: Option<u32>,
    pub temperature_deci_k: Option<u32>,
}

impl BatteryTelemetry {
    /// Computes state-of-charge % from `remaining_mwh / full_charged_mwh` when valid,
    /// falling back to `Win32_Battery.EstimatedChargeRemaining`.
    pub fn compute_soc_pct(
        remaining_mwh: Option<u32>,
        full_charged_mwh: Option<u32>,
        windows_soc_pct: Option<u8>,
    ) -> u8 {
        if let (Some(rem), Some(full)) = (remaining_mwh, full_charged_mwh)
            && full > 0
        {
            let pct = (u64::from(rem) * 100 + u64::from(full) / 2) / u64::from(full);
            return pct.min(100) as u8;
        }
        windows_soc_pct.unwrap_or(0).min(100)
    }
}

/// Current operating phase of the charge-cap state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerPhase {
    IdleOnBattery,
    ChargingAuto,
    LimitingInhibit,
    BypassUntilFull,
    Paused,
    SafeFault,
}

/// Command emitted by `Controller::step` for the service/daemon to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "mode", rename_all = "snake_case")]
pub enum Action {
    None,
    Write(DesiredChargeMode),
}

/// Reason the controller tripped into `ControllerPhase::SafeFault`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", content = "detail", rename_all = "snake_case")]
pub enum FaultReason {
    UnknownFirmwareState(u8),
    ExcessiveFirmwareDrift { count: usize, window_secs: u64 },
    ConsecutiveWriteErrors(u32),
}

/// Deterministic output produced by a single `Controller::step` evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepOutput {
    pub phase: ControllerPhase,
    pub action: Action,
    pub drift_detected: bool,
    pub bypass_until_full: bool,
    pub fault_reason: Option<FaultReason>,
}
