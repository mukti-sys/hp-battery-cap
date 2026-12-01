//! Windows WMI/COM hardware layer, SDDL ACLs, atomic file writes, and hardened Named Pipes.

pub mod acl;
pub mod battery;
pub mod com;
pub mod console;
pub mod fs_atomic;
pub mod hpqbint;
pub mod pipe;
pub mod time;
pub mod variant;

pub use acl::{DATA_DIR_SDDL, PIPE_SDDL, PipeSecurity, SecurityDescriptor, apply_protected_dacl};
pub use battery::{BatteryDetails, SystemIdentity, read_battery_details, read_system_identity};
pub use com::{ComApartment, WmiError};
pub use console::ShutdownSignal;
pub use fs_atomic::atomic_write_file;
pub use hpqbint::{
    HpqReadback, HpqWriteResult, ReadbackMatch, read_charge_state, set_charge_mode,
    verify_readback_matches,
};
pub use pipe::{PipeClientError, PipeStopToken, send_ipc_request, serve_pipe};
use serde::Serialize;
pub use time::utc_timestamp_now;

/// Complete Milestone 1 read-only diagnostic snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct ReadOnlyDiagnostics {
    pub system: SystemIdentity,
    pub battery: BatteryDetails,
    pub hp_wmi: HpqReadback,
    pub passed: bool,
}

/// Runs the read-only diagnostic suite (`Command = 1` only; zero writes).
pub fn run_read_only_diagnostics() -> Result<ReadOnlyDiagnostics, WmiError> {
    let _com = ComApartment::enter()?;
    let system = read_system_identity()?;
    let battery = read_battery_details()?;
    let hp_wmi = read_charge_state()?;

    let passed =
        hp_wmi.is_healthy() && battery.battery_status_readable && battery.full_charged_readable;

    Ok(ReadOnlyDiagnostics {
        system,
        battery,
        hp_wmi,
        passed,
    })
}
