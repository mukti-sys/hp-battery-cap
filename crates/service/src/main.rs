//! `VictusChargeCap` LocalSystem Windows Service binary (`victus-cap-service.exe`).

mod loop_runner;
mod persistence;
mod pipe_server;

use loop_runner::{LoopInput, LoopWakeQueue, run_control_loop};
use persistence::{config_path, load_or_init_config};
use pipe_server::run_pipe_server;
use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use victus_charge_cap_core::{
    BatteryTelemetry, ControllerPhase, FirmwareChargeState, SERVICE_NAME, ServiceStatusSnapshot,
};
use victus_charge_cap_firmware::PipeStopToken;
use windows_service::define_windows_service;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;

define_windows_service!(ffi_service_main, service_main);

fn main() -> ExitCode {
    match service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("This binary runs as the `{SERVICE_NAME}` Windows Service via SCM.");
            eprintln!("Use `victus-cap service install` (Admin) or `victus-cap run` instead.");
            eprintln!("SCM dispatcher error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(err) = run_service() {
        eprintln!("{SERVICE_NAME} service fatal error: {err}");
    }
}

fn run_service() -> Result<(), String> {
    let queue = LoopWakeQueue::new();
    let handler_queue = queue.clone();

    let (init_cfg, _) = load_or_init_config(&config_path());
    let initial_snapshot = ServiceStatusSnapshot {
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: 0,
        limiter_enabled: init_cfg.limiter_enabled,
        config: init_cfg,
        bypass_until_full: false,
        phase: ControllerPhase::IdleOnBattery,
        firmware_state: FirmwareChargeState::AutoIdle,
        telemetry: BatteryTelemetry {
            ac_online: false,
            charging: false,
            discharging: false,
            soc_pct: 0,
            windows_soc_pct: None,
            remaining_mwh: None,
            full_charged_mwh: None,
            voltage_mv: None,
            charge_rate_mw: None,
            discharge_rate_mw: None,
            cycle_count: None,
            temperature_deci_k: None,
        },
        last_write_utc: None,
        drift_count: 0,
        consecutive_errors: 0,
        fault_reason: None,
    };
    let snapshot = Arc::new(RwLock::new(initial_snapshot));

    let status_handle =
        service_control_handler::register(SERVICE_NAME, move |control_event| match control_event {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                handler_queue.push(LoopInput::ScmStop);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::PowerEvent(param) => {
                match param {
                    PowerEventParam::Suspend => handler_queue.push(LoopInput::PowerSuspend),
                    PowerEventParam::ResumeAutomatic | PowerEventParam::ResumeSuspend => {
                        handler_queue.push(LoopInput::PowerWake("power_resume"));
                    }
                    PowerEventParam::PowerStatusChange => {
                        handler_queue.push(LoopInput::PowerWake("power_ac_change"));
                    }
                    _ => {}
                }
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        })
        .map_err(|e| format!("register SCM handler failed: {e}"))?;

    status_handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StartPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::NO_ERROR,
            checkpoint: 1,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        })
        .map_err(|e| format!("set StartPending failed: {e}"))?;

    let pipe_stop = PipeStopToken::new().map_err(|e| format!("pipe stop event failed: {e}"))?;
    let pipe_stop_srv = pipe_stop.clone();
    let pipe_queue = queue.clone();
    let pipe_snapshot = Arc::clone(&snapshot);
    let pipe_thread = std::thread::Builder::new()
        .name("ipc-pipe".into())
        .spawn(move || {
            let _ = run_pipe_server(pipe_stop_srv, pipe_queue, pipe_snapshot);
        })
        .map_err(|e| format!("spawn pipe server failed: {e}"))?;

    // PRESHUTDOWN and SHUTDOWN are mutually exclusive in Windows SCM.
    let accepted = ServiceControlAccept::STOP
        | ServiceControlAccept::PRESHUTDOWN
        | ServiceControlAccept::POWER_EVENT;

    status_handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::NO_ERROR,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
        .map_err(|e| format!("set Running failed: {e}"))?;

    let loop_result = run_control_loop(queue, snapshot);

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StopPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::NO_ERROR,
        checkpoint: 1,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    });

    pipe_stop.trigger();
    let _ = pipe_thread.join();

    let exit_code = if loop_result.is_ok() {
        ServiceExitCode::NO_ERROR
    } else {
        ServiceExitCode::ServiceSpecific(1)
    };
    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });

    loop_result
}
