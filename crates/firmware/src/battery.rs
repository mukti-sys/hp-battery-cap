//! System identity and battery telemetry readers over `root\cimv2` and `root\wmi`.

use crate::com::{WmiError, WmiNamespace, WmiObject};
use serde::Serialize;
use victus_charge_cap_core::BatteryTelemetry;

const CIMV2_NS: &str = r"root\cimv2";
const WMI_NS: &str = r"root\wmi";
const UNKNOWN_RATE_SIGN_BIT: u32 = 0x8000_0000;

/// Machine identity read from `root\cimv2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SystemIdentity {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub baseboard_product: Option<String>,
    pub baseboard_version: Option<String>,
    pub bios_vendor: Option<String>,
    pub bios_version: Option<String>,
    pub bios_release_date: Option<String>,
}

/// Raw & normalized telemetry details for diagnostics reporting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BatteryDetails {
    pub telemetry: BatteryTelemetry,
    pub raw_charge_rate_u32: Option<u32>,
    pub raw_discharge_rate_u32: Option<u32>,
    pub win32_battery_status: Option<u32>,
    pub win32_design_voltage_mv: Option<u32>,
    pub battery_status_readable: bool,
    pub full_charged_readable: bool,
    pub temperature_status: String,
    pub static_data_status: String,
}

/// Normalizes ACPI/WMI battery rate dwords; treats `0x80000000`, `0xFFFFFFFF`, and negative values as `None`.
pub fn normalize_rate_mw(raw: Option<u32>) -> Option<u32> {
    raw.filter(|&v| v < UNKNOWN_RATE_SIGN_BIT)
}

/// Reads machine, baseboard, and BIOS metadata from `root\cimv2`.
pub fn read_system_identity() -> Result<SystemIdentity, WmiError> {
    let cimv2 = WmiNamespace::connect(CIMV2_NS)?;
    let cs = cimv2.first_of("Win32_ComputerSystem")?;
    let bb = cimv2.first_of("Win32_BaseBoard")?;
    let bios = cimv2.first_of("Win32_BIOS")?;

    Ok(SystemIdentity {
        manufacturer: cs
            .as_ref()
            .and_then(|o| o.get_string("Manufacturer").ok().flatten()),
        model: cs
            .as_ref()
            .and_then(|o| o.get_string("Model").ok().flatten()),
        baseboard_product: bb
            .as_ref()
            .and_then(|o| o.get_string("Product").ok().flatten()),
        baseboard_version: bb
            .as_ref()
            .and_then(|o| o.get_string("Version").ok().flatten()),
        bios_vendor: bios
            .as_ref()
            .and_then(|o| o.get_string("Manufacturer").ok().flatten()),
        bios_version: bios
            .as_ref()
            .and_then(|o| o.get_string("SMBIOSBIOSVersion").ok().flatten()),
        bios_release_date: bios
            .as_ref()
            .and_then(|o| o.get_string("ReleaseDate").ok().flatten()),
    })
}

/// Reads live battery telemetry across `root\wmi` and `root\cimv2`.
///
/// Missing optional classes (`BatteryTemperature`, `BatteryStaticData`) are reported gracefully
/// without failing telemetry collection.
pub fn read_battery_details() -> Result<BatteryDetails, WmiError> {
    let wmi = WmiNamespace::connect(WMI_NS)?;
    let cimv2 = WmiNamespace::connect(CIMV2_NS)?;

    let status_obj = first_active(&wmi, "BatteryStatus")?;
    let full_obj = first_active(&wmi, "BatteryFullChargedCapacity")?;
    let cycle_obj = first_active(&wmi, "BatteryCycleCount").ok().flatten();
    let win_bat = cimv2.first_of("Win32_Battery").ok().flatten();

    let (temperature_deci_k, temperature_status) = match first_active(&wmi, "BatteryTemperature") {
        Ok(Some(obj)) => {
            let val = obj.get_u32("Temperature").ok().flatten();
            let desc = match val {
                Some(t) => format!("Available ({t} deci-K)"),
                None => "Unavailable (null temperature)".to_string(),
            };
            (val, desc)
        }
        Ok(None) => (None, "Unavailable (0 instances)".to_string()),
        Err(err) => (None, format!("Unavailable ({err})")),
    };

    let static_data_status = match first_active(&wmi, "BatteryStaticData") {
        Ok(Some(_)) => "Available".to_string(),
        Ok(None) => "Optional / Unavailable (0 instances)".to_string(),
        Err(err) => format!("Optional / Unavailable ({err})"),
    };

    let ac_online = status_obj
        .as_ref()
        .and_then(|o| o.get_bool("PowerOnline").ok().flatten())
        .unwrap_or(false);
    let charging = status_obj
        .as_ref()
        .and_then(|o| o.get_bool("Charging").ok().flatten())
        .unwrap_or(false);
    let discharging = status_obj
        .as_ref()
        .and_then(|o| o.get_bool("Discharging").ok().flatten())
        .unwrap_or(false);

    let remaining_mwh = status_obj
        .as_ref()
        .and_then(|o| o.get_u32("RemainingCapacity").ok().flatten());
    let full_charged_mwh = full_obj
        .as_ref()
        .and_then(|o| o.get_u32("FullChargedCapacity").ok().flatten());
    let voltage_mv = status_obj
        .as_ref()
        .and_then(|o| o.get_u32("Voltage").ok().flatten());

    let raw_charge_rate_u32 = status_obj
        .as_ref()
        .and_then(|o| o.get_raw_u32("ChargeRate").ok().flatten());
    let raw_discharge_rate_u32 = status_obj
        .as_ref()
        .and_then(|o| o.get_raw_u32("DischargeRate").ok().flatten());

    let charge_rate_mw = normalize_rate_mw(raw_charge_rate_u32);
    let discharge_rate_mw = normalize_rate_mw(raw_discharge_rate_u32);
    let cycle_count = cycle_obj
        .as_ref()
        .and_then(|o| o.get_u32("CycleCount").ok().flatten());

    let windows_soc_pct = win_bat
        .as_ref()
        .and_then(|o| o.get_u32("EstimatedChargeRemaining").ok().flatten())
        .and_then(|v| u8::try_from(v).ok())
        .map(|v| v.min(100));
    let win32_battery_status = win_bat
        .as_ref()
        .and_then(|o| o.get_u32("BatteryStatus").ok().flatten());
    let win32_design_voltage_mv = win_bat
        .as_ref()
        .and_then(|o| o.get_u32("DesignVoltage").ok().flatten());

    let soc_pct =
        BatteryTelemetry::compute_soc_pct(remaining_mwh, full_charged_mwh, windows_soc_pct);

    let telemetry = BatteryTelemetry {
        ac_online,
        charging,
        discharging,
        soc_pct,
        windows_soc_pct,
        remaining_mwh,
        full_charged_mwh,
        voltage_mv,
        charge_rate_mw,
        discharge_rate_mw,
        cycle_count,
        temperature_deci_k,
    };

    Ok(BatteryDetails {
        telemetry,
        raw_charge_rate_u32,
        raw_discharge_rate_u32,
        win32_battery_status,
        win32_design_voltage_mv,
        battery_status_readable: status_obj.is_some(),
        full_charged_readable: full_obj.is_some(),
        temperature_status,
        static_data_status,
    })
}

fn first_active(wmi: &WmiNamespace, class: &str) -> Result<Option<WmiObject>, WmiError> {
    let rows = wmi.query(&format!("SELECT * FROM {class}"))?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut first = None;
    for row in rows {
        if row.get_bool("Active").ok().flatten() == Some(true) {
            return Ok(Some(row));
        }
        if first.is_none() {
            first = Some(row);
        }
    }
    Ok(first)
}
