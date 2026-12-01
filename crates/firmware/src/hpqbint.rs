//! HP WMI mailbox interface (`root\wmi:hpqBIntM`, Command 1/2, CommandType 0x2B).
//!
//! Only `Command = 1` (read via `hpqBIOSInt4`) and `Command = 2` (write via `hpqBIOSInt0`
//! restricted to `DesiredChargeMode::{Auto, Inhibit}`) are exposed.

use crate::com::{ComApartment, WmiError, WmiNamespace};
use crate::variant::OwnedVariant;
use serde::Serialize;
use std::time::Duration;
use victus_charge_cap_core::{DesiredChargeMode, FirmwareChargeState};

const WMI_NAMESPACE: &str = r"root\wmi";
const INTERFACE_CLASS: &str = "hpqBIntM";
const INPUT_CLASS: &str = "hpqBDataIn";
const METHOD_WRITE_0: &str = "hpqBIOSInt0";
const METHOD_READ_4: &str = "hpqBIOSInt4";
const SIGN_SECU: &[u8; 4] = b"SECU";
const SIGN_PASS: &[u8; 4] = b"PASS";
const CMD_READ: u32 = 1;
const CMD_WRITE: u32 = 2;
const CMD_TYPE_BATTERY: u32 = 0x2B;
const RW_ERR_INVALID_PARAMS: u32 = 5;

const FIRST_SETTLE_DELAY: Duration = Duration::from_millis(150);
const RETRY_SETTLE_DELAY: Duration = Duration::from_millis(350);

/// Detailed readback record returned by `hpqBIOSInt4` (`Command = 1, Type = 0x2B`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HpqReadback {
    pub instance_name: Option<String>,
    pub object_path: String,
    pub payload_size_used: u32,
    pub outer_return_value: Option<bool>,
    pub rw_return_code: u32,
    pub rw_return_desc: String,
    pub out_sign_hex: String,
    pub out_sign_ascii: String,
    pub out_data_hex: String,
    pub state: FirmwareChargeState,
}

impl HpqReadback {
    /// Returns true if WHCM succeeded with `"PASS"` signature and a recognized state (`0..=4`).
    pub fn is_healthy(&self) -> bool {
        self.rw_return_code == 0 && self.out_sign_ascii == "PASS" && !self.state.is_unknown()
    }
}

/// Detailed result returned after `hpqBIOSInt0` write and post-write readback verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HpqWriteResult {
    pub requested_mode: DesiredChargeMode,
    pub payload_hex: String,
    pub outer_return_value: Option<bool>,
    pub rw_return_code: u32,
    pub rw_return_desc: String,
    pub out_sign_hex: String,
    pub out_sign_ascii: String,
    pub readback: HpqReadback,
    pub transitioned_to_battery: bool,
}

/// Outcome of comparing post-write `GBCC` readback against the requested `DesiredChargeMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackMatch {
    Accepted { transitioned_to_battery: bool },
    Mismatch,
}

/// Evaluates whether a `FirmwareChargeState` satisfies a write of `expected`.
pub fn verify_readback_matches(
    expected: DesiredChargeMode,
    actual: FirmwareChargeState,
) -> ReadbackMatch {
    match expected {
        DesiredChargeMode::Inhibit => match actual {
            FirmwareChargeState::Inhibit => ReadbackMatch::Accepted {
                transitioned_to_battery: false,
            },
            FirmwareChargeState::Discharging => ReadbackMatch::Accepted {
                transitioned_to_battery: true,
            },
            _ => ReadbackMatch::Mismatch,
        },
        DesiredChargeMode::Auto => match actual {
            FirmwareChargeState::AutoIdle | FirmwareChargeState::AutoCharging => {
                ReadbackMatch::Accepted {
                    transitioned_to_battery: false,
                }
            }
            FirmwareChargeState::Discharging => ReadbackMatch::Accepted {
                transitioned_to_battery: true,
            },
            _ => ReadbackMatch::Mismatch,
        },
    }
}

/// Human-readable description of WHCM `rwReturnCode`.
pub fn describe_rw_code(code: u32) -> &'static str {
    match code {
        0 => "ok",
        2 => "signature rejected",
        3 => "command not supported",
        4 => "command type not supported on this firmware",
        5 => "data size rejected (INVALID_PARAMETERS)",
        _ => "unknown return code",
    }
}

/// Reads the current firmware battery charge mode via `Command = 1, CommandType = 0x2B` (read-only).
pub fn read_charge_state() -> Result<HpqReadback, WmiError> {
    let _com = ComApartment::enter()?;
    let wmi = WmiNamespace::connect(WMI_NAMESPACE)?;
    read_charge_state_on(&wmi)
}

/// Writes `mode` (`Auto = 0x0000` or `Inhibit = 0x0500`) via `hpqBIOSInt0` and verifies readback.
pub fn set_charge_mode(mode: DesiredChargeMode) -> Result<HpqWriteResult, WmiError> {
    let _com = ComApartment::enter()?;
    let wmi = WmiNamespace::connect(WMI_NAMESPACE)?;
    let (_, object_path) = resolve_interface(&wmi)?;

    let payload = mode.to_sbcc_dword().to_le_bytes();
    let payload_hex = format_hex(&payload);
    let reply = invoke_bios_mailbox(&wmi, &object_path, METHOD_WRITE_0, CMD_WRITE, &payload)?;

    if reply.rw_return_code != 0 {
        return Err(WmiError::FirmwareRejected {
            command: CMD_WRITE,
            rw_return_code: reply.rw_return_code,
            desc: describe_rw_code(reply.rw_return_code).to_string(),
        });
    }

    let out_sign_hex = format_hex(&reply.sign);
    let out_sign_ascii = ascii_sign(&reply.sign);
    if !is_pass_sign(&reply.sign) {
        return Err(WmiError::Protocol(format!(
            "hpqBIOSInt0 returned unexpected OutData.Sign: {out_sign_hex} ({out_sign_ascii})"
        )));
    }

    std::thread::sleep(FIRST_SETTLE_DELAY);
    let mut readback = read_charge_state_on(&wmi)?;
    let mut matched = verify_readback_matches(mode, readback.state);

    if matched == ReadbackMatch::Mismatch {
        std::thread::sleep(RETRY_SETTLE_DELAY);
        readback = read_charge_state_on(&wmi)?;
        matched = verify_readback_matches(mode, readback.state);
    }

    match matched {
        ReadbackMatch::Accepted {
            transitioned_to_battery,
        } => Ok(HpqWriteResult {
            requested_mode: mode,
            payload_hex,
            outer_return_value: reply.outer_return_value,
            rw_return_code: reply.rw_return_code,
            rw_return_desc: describe_rw_code(reply.rw_return_code).to_string(),
            out_sign_hex,
            out_sign_ascii,
            readback,
            transitioned_to_battery,
        }),
        ReadbackMatch::Mismatch => Err(WmiError::ReadbackMismatch {
            expected: expected_label(mode).to_string(),
            actual: readback.state,
        }),
    }
}

fn read_charge_state_on(wmi: &WmiNamespace) -> Result<HpqReadback, WmiError> {
    let (instance_name, object_path) = resolve_interface(wmi)?;

    let mut payload_size_used = 4u32;
    let mut attempt = invoke_bios_mailbox(wmi, &object_path, METHOD_READ_4, CMD_READ, &[0u8; 4])?;
    if attempt.rw_return_code == RW_ERR_INVALID_PARAMS {
        payload_size_used = 0;
        attempt = invoke_bios_mailbox(wmi, &object_path, METHOD_READ_4, CMD_READ, &[])?;
    }

    if attempt.sign.len() < 4 {
        return Err(WmiError::Protocol(format!(
            "OutData.Sign too short ({} bytes, expected >= 4)",
            attempt.sign.len()
        )));
    }

    let out_sign_ascii = ascii_sign(&attempt.sign[..4]);

    let state = if attempt.rw_return_code == 0 {
        if attempt.data.len() < 4 {
            return Err(WmiError::Protocol(format!(
                "OutData.Data too short ({} bytes, expected >= 4)",
                attempt.data.len()
            )));
        }
        FirmwareChargeState::from_gbcc_byte(attempt.data[0])
    } else {
        FirmwareChargeState::Unknown(0xFF)
    };

    Ok(HpqReadback {
        instance_name,
        object_path,
        payload_size_used,
        outer_return_value: attempt.outer_return_value,
        rw_return_code: attempt.rw_return_code,
        rw_return_desc: describe_rw_code(attempt.rw_return_code).to_string(),
        out_sign_hex: format_hex(&attempt.sign),
        out_sign_ascii,
        out_data_hex: format_hex(&attempt.data),
        state,
    })
}

fn resolve_interface(wmi: &WmiNamespace) -> Result<(Option<String>, String), WmiError> {
    let iface = wmi.first_of(INTERFACE_CLASS)?.ok_or_else(|| {
        WmiError::Protocol(format!(
            "no `{INTERFACE_CLASS}` instance found in `{WMI_NAMESPACE}`"
        ))
    })?;

    let instance_name = iface.get_string("InstanceName")?;
    let object_path = iface.get_string("__RELPATH")?.ok_or_else(|| {
        WmiError::Protocol(format!("`{INTERFACE_CLASS}` instance missing `__RELPATH`"))
    })?;
    Ok((instance_name, object_path))
}

struct RawMailboxReply {
    outer_return_value: Option<bool>,
    rw_return_code: u32,
    sign: Vec<u8>,
    data: Vec<u8>,
}

fn invoke_bios_mailbox(
    wmi: &WmiNamespace,
    object_path: &str,
    method: &str,
    command: u32,
    payload: &[u8],
) -> Result<RawMailboxReply, WmiError> {
    let request = wmi.class(INPUT_CLASS)?.spawn_instance()?;
    request.put("Sign", &OwnedVariant::from_bytes(SIGN_SECU)?)?;
    request.put("Command", &OwnedVariant::from_u32(command))?;
    request.put("CommandType", &OwnedVariant::from_u32(CMD_TYPE_BATTERY))?;
    request.put("Size", &OwnedVariant::from_u32(payload.len() as u32))?;
    if !payload.is_empty() {
        request.put("hpqBData", &OwnedVariant::from_bytes(payload)?)?;
    }

    let in_params = wmi.class(INTERFACE_CLASS)?.method_input(method)?;
    in_params.put("InData", &OwnedVariant::from_object(&request)?)?;

    let out_params = wmi.exec_method(object_path, method, &in_params)?;
    let outer_return_value = out_params.get_bool("ReturnValue").ok().flatten();

    // Extract OutData even when outer_return_value is false/null (verified required on Victus 8E5F).
    let out_data = out_params
        .get_object("OutData")?
        .ok_or_else(|| WmiError::Protocol(format!("{method} returned null OutData")))?;

    let rw_return_code = out_data
        .get_u32("rwReturnCode")?
        .ok_or_else(|| WmiError::Protocol("OutData.rwReturnCode was null".into()))?;
    let sign = out_data
        .get_bytes("Sign")
        .ok()
        .flatten()
        .unwrap_or_default();
    let data = if method == METHOD_READ_4 {
        out_data.get_bytes("Data")?.unwrap_or_default()
    } else {
        Vec::new()
    };

    Ok(RawMailboxReply {
        outer_return_value,
        rw_return_code,
        sign,
        data,
    })
}

fn is_pass_sign(sign: &[u8]) -> bool {
    sign.len() >= 4 && &sign[..4] == SIGN_PASS
}

fn expected_label(mode: DesiredChargeMode) -> &'static str {
    match mode {
        DesiredChargeMode::Auto => "auto (0/1) or discharging (2)",
        DesiredChargeMode::Inhibit => "inhibit (4) or discharging (2)",
    }
}

fn ascii_sign(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "none".to_string();
    }
    bytes
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '.' })
        .collect()
}

fn format_hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "none".to_string();
    }
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inhibit_readback_acceptance_rules() {
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Inhibit, FirmwareChargeState::Inhibit),
            ReadbackMatch::Accepted {
                transitioned_to_battery: false
            }
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Inhibit, FirmwareChargeState::Discharging),
            ReadbackMatch::Accepted {
                transitioned_to_battery: true
            }
        );
        assert_eq!(
            verify_readback_matches(
                DesiredChargeMode::Inhibit,
                FirmwareChargeState::AutoCharging
            ),
            ReadbackMatch::Mismatch
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Inhibit, FirmwareChargeState::AutoIdle),
            ReadbackMatch::Mismatch
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Inhibit, FirmwareChargeState::Hold),
            ReadbackMatch::Mismatch
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Inhibit, FirmwareChargeState::Unknown(99)),
            ReadbackMatch::Mismatch
        );
    }

    #[test]
    fn auto_readback_acceptance_rules() {
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::AutoIdle),
            ReadbackMatch::Accepted {
                transitioned_to_battery: false
            }
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::AutoCharging),
            ReadbackMatch::Accepted {
                transitioned_to_battery: false
            }
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::Discharging),
            ReadbackMatch::Accepted {
                transitioned_to_battery: true
            }
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::Inhibit),
            ReadbackMatch::Mismatch
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::Hold),
            ReadbackMatch::Mismatch
        );
        assert_eq!(
            verify_readback_matches(DesiredChargeMode::Auto, FirmwareChargeState::Unknown(0xFF)),
            ReadbackMatch::Mismatch
        );
    }
}
