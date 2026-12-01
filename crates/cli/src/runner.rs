//! Foreground control loop runner with CSV telemetry and RAII `Auto` restore.

use std::cell::RefCell;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use victus_charge_cap_core::{
    Action, BatteryTelemetry, Controller, ControllerPhase, ControllerSettings, CsvTelemetryLogger,
    DesiredChargeMode, FirmwareChargeState, TelemetryCsvRow, ThresholdConfig, phase_label,
};
use victus_charge_cap_firmware::{
    ComApartment, ShutdownSignal, WmiError, read_battery_details, read_charge_state,
    set_charge_mode, utc_timestamp_now,
};

const HEARTBEAT_CSV_SECS: u64 = 60;

/// Options controlling `victus-cap run`.
pub struct RunOptions {
    pub stop_pct: u8,
    pub start_pct: u8,
    pub interval_secs: u64,
    pub dry_run: bool,
    pub debug_telemetry: bool,
    pub log_dir: std::path::PathBuf,
}

/// RAII guard that ensures `Auto (0x0000)` is restored before exiting the COM thread.
struct AutoRestoreGuard<'a> {
    dry_run: bool,
    ever_inhibited: bool,
    restored: bool,
    signal: &'a ShutdownSignal,
    logger: &'a RefCell<CsvTelemetryLogger>,
}

impl<'a> AutoRestoreGuard<'a> {
    fn new(
        dry_run: bool,
        ever_inhibited: bool,
        signal: &'a ShutdownSignal,
        logger: &'a RefCell<CsvTelemetryLogger>,
    ) -> Self {
        Self {
            dry_run,
            ever_inhibited,
            restored: false,
            signal,
            logger,
        }
    }

    fn restore_now(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;

        if self.dry_run {
            let row = TelemetryCsvRow::new(
                utc_timestamp_now(),
                "shutdown_restore",
                None,
                None,
                ControllerPhase::Paused,
                None,
                Action::None,
                None,
            );
            let _ = self.logger.borrow_mut().log_row(&row);
            println!("[exit] dry-run finished (no hardware writes performed).");
            self.signal.mark_done();
            return;
        }

        let current = read_charge_state();
        let needs_restore = match &current {
            Ok(rb) => rb.state.is_inhibit() || rb.state.is_hold(),
            Err(_) => self.ever_inhibited,
        };

        if needs_restore {
            match set_charge_mode(DesiredChargeMode::Auto) {
                Ok(res) => {
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "shutdown_restore",
                        None,
                        Some(res.readback.state),
                        ControllerPhase::Paused,
                        Some(DesiredChargeMode::Auto),
                        Action::Write(DesiredChargeMode::Auto),
                        Some(res.rw_return_code),
                    );
                    let _ = self.logger.borrow_mut().log_row(&row);
                    println!(
                        "[exit] restored Auto (rwReturnCode={}, readback={})",
                        res.rw_return_code, res.readback.state
                    );
                }
                Err(err) => {
                    let rw = extract_rw_code(&err);
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "write_error",
                        None,
                        current.as_ref().ok().map(|r| r.state),
                        ControllerPhase::SafeFault,
                        Some(DesiredChargeMode::Auto),
                        Action::Write(DesiredChargeMode::Auto),
                        rw,
                    );
                    let _ = self.logger.borrow_mut().log_row(&row);
                    eprintln!("[exit] WARNING: failed to restore Auto: {err}");
                }
            }
        } else {
            let state = current.as_ref().ok().map(|r| r.state);
            let rw = current.as_ref().ok().map(|r| r.rw_return_code);
            let row = TelemetryCsvRow::new(
                utc_timestamp_now(),
                "shutdown_restore",
                None,
                state,
                ControllerPhase::Paused,
                Some(DesiredChargeMode::Auto),
                Action::None,
                rw,
            );
            let _ = self.logger.borrow_mut().log_row(&row);
            if let Some(st) = state {
                println!("[exit] firmware already in {st}; no Auto write needed.");
            }
        }

        self.signal.mark_done();
    }
}

impl Drop for AutoRestoreGuard<'_> {
    fn drop(&mut self) {
        self.restore_now();
    }
}

/// Executes the Milestone 2 foreground hysteresis loop.
pub fn run_foreground_loop(opts: RunOptions) -> ExitCode {
    let config = match ThresholdConfig::new(opts.start_pct, opts.stop_pct) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Invalid threshold configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    let _com = match ComApartment::enter() {
        Ok(com) => com,
        Err(err) => {
            eprintln!("Failed to initialize COM: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Startup read-only gate before installing signal handler or opening control loop.
    let (init_details, init_wmi) = match (read_battery_details(), read_charge_state()) {
        (Ok(bat), Ok(wmi)) => (bat, wmi),
        (Err(err), _) | (_, Err(err)) => {
            print_wmi_failure(&err);
            return ExitCode::FAILURE;
        }
    };

    if !init_wmi.is_healthy()
        || !init_details.battery_status_readable
        || !init_details.full_charged_readable
    {
        eprintln!(
            "Startup gate failed: hpqBIntM healthy={} (rwReturnCode={}, sign={}, state={}), BatteryStatus={}, FullCharged={}",
            init_wmi.is_healthy(),
            init_wmi.rw_return_code,
            init_wmi.out_sign_ascii,
            init_wmi.state,
            init_details.battery_status_readable,
            init_details.full_charged_readable
        );
        return ExitCode::FAILURE;
    }

    let logger = match CsvTelemetryLogger::open(&opts.log_dir) {
        Ok(l) => RefCell::new(l),
        Err(err) => {
            eprintln!(
                "Failed to open telemetry log in {}: {err}",
                opts.log_dir.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let signal = match ShutdownSignal::install() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Failed to install console Ctrl+C handler: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "victus-cap run started: stop={}%, start={}%, interval={}s, dry_run={}, debug_telemetry={}, log={}",
        config.stop_pct,
        config.start_pct,
        opts.interval_secs,
        opts.dry_run,
        opts.debug_telemetry,
        logger.borrow().active_path().display()
    );

    let startup_row = TelemetryCsvRow::new(
        utc_timestamp_now(),
        "startup",
        Some(&init_details.telemetry),
        Some(init_wmi.state),
        ControllerPhase::IdleOnBattery,
        None,
        Action::None,
        Some(init_wmi.rw_return_code),
    );
    let _ = logger.borrow_mut().log_row(&startup_row);

    let mut guard =
        AutoRestoreGuard::new(opts.dry_run, init_wmi.state.is_inhibit(), &signal, &logger);
    let mut controller = Controller::new(config, ControllerSettings::default());
    let start_instant = Instant::now();
    let mut last_phase: Option<ControllerPhase> = None;
    let mut last_csv_tick_secs: Option<u64> = None;
    let mut fault_logged = false;

    loop {
        if signal.is_requested() {
            break;
        }

        let now_secs = start_instant.elapsed().as_secs();
        let (telemetry, fw_state, read_rw) = match read_tick_inputs() {
            Ok(tuple) => tuple,
            Err(err) => {
                if err.is_access_denied() {
                    print_wmi_failure(&err);
                    guard.restore_now();
                    return ExitCode::FAILURE;
                }
                eprintln!("[{}] read error: {err}", utc_timestamp_now());
                let phase = controller.phase().unwrap_or(ControllerPhase::IdleOnBattery);
                let row = TelemetryCsvRow::new(
                    utc_timestamp_now(),
                    "read_error",
                    None,
                    None,
                    phase,
                    None,
                    Action::None,
                    extract_rw_code(&err),
                );
                let _ = logger.borrow_mut().log_row(&row);
                if signal.wait_timeout(Duration::from_secs(opts.interval_secs)) {
                    break;
                }
                continue;
            }
        };

        let step = controller.step(&telemetry, fw_state, now_secs);
        let desired_mode = desired_for_phase(step.phase);

        if step.drift_detected {
            eprintln!(
                "[{}] DRIFT detected: firmware reported {} while phase={}",
                utc_timestamp_now(),
                fw_state,
                phase_label(step.phase)
            );
            let row = TelemetryCsvRow::new(
                utc_timestamp_now(),
                "drift",
                Some(&telemetry),
                Some(fw_state),
                step.phase,
                desired_mode,
                step.action,
                Some(read_rw),
            );
            let _ = logger.borrow_mut().log_row(&row);
        }

        match step.action {
            Action::Write(mode) => {
                if opts.dry_run {
                    controller.record_write_success(now_secs);
                    println!(
                        "[{}] [dry-run] soc={}% ac={} fw={} -> would write {:?} (phase={})",
                        utc_timestamp_now(),
                        telemetry.soc_pct,
                        telemetry.ac_online,
                        fw_state,
                        mode,
                        phase_label(step.phase)
                    );
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "dry_run_write",
                        Some(&telemetry),
                        Some(fw_state),
                        step.phase,
                        Some(mode),
                        step.action,
                        Some(read_rw),
                    );
                    let _ = logger.borrow_mut().log_row(&row);
                    last_csv_tick_secs = Some(now_secs);
                } else {
                    match set_charge_mode(mode) {
                        Ok(res) => {
                            controller.record_write_success(now_secs);
                            if mode == DesiredChargeMode::Inhibit {
                                guard.ever_inhibited = true;
                            }
                            println!(
                                "[{}] WRITE {:?} ok: rwReturnCode={}, OutSign={} ({}), readback={}",
                                utc_timestamp_now(),
                                mode,
                                res.rw_return_code,
                                res.out_sign_hex,
                                res.out_sign_ascii,
                                res.readback.state
                            );
                            let row = TelemetryCsvRow::new(
                                utc_timestamp_now(),
                                "write_mode",
                                Some(&telemetry),
                                Some(res.readback.state),
                                step.phase,
                                Some(mode),
                                step.action,
                                Some(res.rw_return_code),
                            );
                            let _ = logger.borrow_mut().log_row(&row);
                            last_csv_tick_secs = Some(now_secs);
                        }
                        Err(err) => {
                            controller.record_write_error(now_secs);
                            let err_rw = extract_rw_code(&err);
                            eprintln!("[{}] WRITE {:?} FAILED: {err}", utc_timestamp_now(), mode);
                            let row = TelemetryCsvRow::new(
                                utc_timestamp_now(),
                                "write_error",
                                Some(&telemetry),
                                Some(fw_state),
                                controller.phase().unwrap_or(step.phase),
                                Some(mode),
                                step.action,
                                err_rw,
                            );
                            let _ = logger.borrow_mut().log_row(&row);
                            last_csv_tick_secs = Some(now_secs);
                            if controller.phase() == Some(ControllerPhase::SafeFault)
                                && !fault_logged
                            {
                                fault_logged = true;
                                handle_safe_fault(
                                    &mut guard,
                                    &logger,
                                    &telemetry,
                                    fw_state,
                                    controller.fault_reason(),
                                );
                            }
                        }
                    }
                }
            }
            Action::None => {
                if step.phase == ControllerPhase::SafeFault && !fault_logged {
                    fault_logged = true;
                    handle_safe_fault(&mut guard, &logger, &telemetry, fw_state, step.fault_reason);
                    last_csv_tick_secs = Some(now_secs);
                } else {
                    let phase_changed = last_phase != Some(step.phase);
                    let heartbeat_due = last_csv_tick_secs
                        .is_none_or(|prev| now_secs.saturating_sub(prev) >= HEARTBEAT_CSV_SECS);
                    if opts.debug_telemetry || phase_changed || heartbeat_due {
                        let row = TelemetryCsvRow::new(
                            utc_timestamp_now(),
                            "tick",
                            Some(&telemetry),
                            Some(fw_state),
                            step.phase,
                            desired_mode,
                            Action::None,
                            Some(read_rw),
                        );
                        let _ = logger.borrow_mut().log_row(&row);
                        last_csv_tick_secs = Some(now_secs);
                    }
                    if opts.debug_telemetry || phase_changed {
                        println!(
                            "[{}] soc={}% ac={} rate_mw={} mwh={} fw={} phase={}",
                            utc_timestamp_now(),
                            telemetry.soc_pct,
                            telemetry.ac_online,
                            telemetry
                                .charge_rate_mw
                                .map_or_else(|| "?".into(), |v| v.to_string()),
                            telemetry
                                .remaining_mwh
                                .map_or_else(|| "?".into(), |v| v.to_string()),
                            fw_state,
                            phase_label(step.phase)
                        );
                    }
                }
            }
        }

        last_phase = Some(step.phase);

        if signal.wait_timeout(Duration::from_secs(opts.interval_secs)) {
            break;
        }
    }

    guard.restore_now();
    ExitCode::SUCCESS
}

fn read_tick_inputs() -> Result<(BatteryTelemetry, FirmwareChargeState, u32), WmiError> {
    let details = read_battery_details()?;
    let wmi = read_charge_state()?;
    Ok((details.telemetry, wmi.state, wmi.rw_return_code))
}

fn handle_safe_fault(
    guard: &mut AutoRestoreGuard<'_>,
    logger: &RefCell<CsvTelemetryLogger>,
    telemetry: &BatteryTelemetry,
    fw_state: FirmwareChargeState,
    reason: Option<victus_charge_cap_core::FaultReason>,
) {
    eprintln!(
        "[{}] SAFE FAULT — writes halted (reason: {:?})",
        utc_timestamp_now(),
        reason
    );
    let fault_row = TelemetryCsvRow::new(
        utc_timestamp_now(),
        "fault",
        Some(telemetry),
        Some(fw_state),
        ControllerPhase::SafeFault,
        None,
        Action::None,
        None,
    );
    let _ = logger.borrow_mut().log_row(&fault_row);

    if !guard.dry_run && (fw_state.is_inhibit() || guard.ever_inhibited) {
        match set_charge_mode(DesiredChargeMode::Auto) {
            Ok(res) => {
                guard.ever_inhibited = false;
                eprintln!(
                    "[{}] SafeFault recovery restored Auto (readback={})",
                    utc_timestamp_now(),
                    res.readback.state
                );
                let row = TelemetryCsvRow::new(
                    utc_timestamp_now(),
                    "shutdown_restore",
                    Some(telemetry),
                    Some(res.readback.state),
                    ControllerPhase::SafeFault,
                    Some(DesiredChargeMode::Auto),
                    Action::Write(DesiredChargeMode::Auto),
                    Some(res.rw_return_code),
                );
                let _ = logger.borrow_mut().log_row(&row);
            }
            Err(err) => {
                eprintln!(
                    "[{}] SafeFault best-effort Auto restore failed: {err}",
                    utc_timestamp_now()
                );
            }
        }
    }
}

fn desired_for_phase(phase: ControllerPhase) -> Option<DesiredChargeMode> {
    match phase {
        ControllerPhase::LimitingInhibit => Some(DesiredChargeMode::Inhibit),
        ControllerPhase::ChargingAuto | ControllerPhase::BypassUntilFull => {
            Some(DesiredChargeMode::Auto)
        }
        _ => None,
    }
}

fn extract_rw_code(err: &WmiError) -> Option<u32> {
    match err {
        WmiError::FirmwareRejected { rw_return_code, .. } => Some(*rw_return_code),
        _ => None,
    }
}

pub fn print_wmi_failure(err: &WmiError) {
    if err.is_access_denied() {
        eprintln!("Access denied — run from an elevated Administrator terminal");
        eprintln!("Details: {err}");
    } else {
        eprintln!("WMI call failed: {err}");
    }
}
