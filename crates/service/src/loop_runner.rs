//! Main COM-initialized Windows Service control loop and SCM/IPC event coordinator.

use crate::persistence::{ServiceLog, config_path, load_or_init_config, logs_dir, save_config};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};
use victus_charge_cap_core::{
    Action, BatteryTelemetry, Controller, ControllerPhase, ControllerSettings, CsvTelemetryLogger,
    DesiredChargeMode, FirmwareChargeState, IpcRequest, IpcResponse, ServiceConfig,
    ServiceStatusSnapshot, TelemetryCsvRow, ThresholdConfig,
};
use victus_charge_cap_firmware::{
    ComApartment, WmiError, read_battery_details, read_charge_state, set_charge_mode,
    utc_timestamp_now,
};

const HEARTBEAT_CSV_SECS: u64 = 60;

/// Events delivered from SCM and Named Pipe threads to the COM control-loop thread.
pub enum LoopInput {
    ScmStop,
    PowerSuspend,
    PowerWake(&'static str),
    Ipc {
        req: IpcRequest,
        reply: mpsc::SyncSender<IpcResponse>,
    },
}

/// Thread-safe event queue + condvar waking the main control loop immediately.
#[derive(Clone)]
pub struct LoopWakeQueue {
    inner: Arc<(Mutex<VecDeque<LoopInput>>, Condvar)>,
}

impl LoopWakeQueue {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
        }
    }

    pub fn push(&self, input: LoopInput) {
        let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_back(input);
        self.inner.1.notify_one();
    }

    fn drain_or_wait(&self, timeout: Option<Duration>) -> Vec<LoopInput> {
        let mut guard = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            guard = match timeout {
                Some(dur) => {
                    self.inner
                        .1
                        .wait_timeout_while(guard, dur, |q| q.is_empty())
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self
                    .inner
                    .1
                    .wait_while(guard, |q| q.is_empty())
                    .unwrap_or_else(|e| e.into_inner()),
            };
        }
        guard.drain(..).collect()
    }
}

struct RuntimeState {
    cfg_path: PathBuf,
    config: ServiceConfig,
    controller: Controller,
    csv: Option<CsvTelemetryLogger>,
    log: Option<ServiceLog>,
    snapshot: Arc<RwLock<ServiceStatusSnapshot>>,
    start_instant: Instant,
    ever_inhibited: bool,
    last_phase: Option<ControllerPhase>,
    last_csv_tick_secs: Option<u64>,
    last_write_utc: Option<String>,
    drift_count: u64,
    consecutive_errors: u32,
    fault_logged: bool,
    suspended: bool,
}

impl RuntimeState {
    fn log_info(&self, msg: &str) {
        if let Some(log) = &self.log {
            log.info(msg);
        }
    }

    fn log_warn(&self, msg: &str) {
        if let Some(log) = &self.log {
            log.warn(msg);
        }
    }

    fn log_error(&self, msg: &str) {
        if let Some(log) = &self.log {
            log.error(msg);
        }
    }

    fn log_csv(&mut self, row: &TelemetryCsvRow) {
        if let Some(csv) = &mut self.csv
            && let Err(err) = csv.log_row(row)
        {
            self.log_error(&format!("Failed writing telemetry CSV: {err}"));
        }
    }

    fn update_snapshot(&self, telemetry: BatteryTelemetry, firmware_state: FirmwareChargeState) {
        let phase = self
            .controller
            .phase()
            .unwrap_or(ControllerPhase::IdleOnBattery);
        let new_snap = ServiceStatusSnapshot {
            service_version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: self.start_instant.elapsed().as_secs(),
            config: self.config.clone(),
            limiter_enabled: self.controller.limiter_enabled(),
            bypass_until_full: self.controller.bypass_until_full(),
            phase,
            firmware_state,
            telemetry,
            last_write_utc: self.last_write_utc.clone(),
            drift_count: self.drift_count,
            consecutive_errors: self.consecutive_errors,
            fault_reason: self.controller.fault_reason(),
        };
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = new_snap;
        }
    }

    fn current_snapshot(&self) -> ServiceStatusSnapshot {
        self.snapshot
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    fn evaluate_tick(&mut self) {
        let now_secs = self.start_instant.elapsed().as_secs();
        let (telemetry, fw_state, read_rw) = match (read_battery_details(), read_charge_state()) {
            (Ok(details), Ok(wmi)) => (details.telemetry, wmi.state, wmi.rw_return_code),
            (Err(err), _) | (_, Err(err)) => {
                self.log_warn(&format!("Telemetry/WMI read failed: {err}"));
                let phase = self
                    .controller
                    .phase()
                    .unwrap_or(ControllerPhase::IdleOnBattery);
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
                self.log_csv(&row);
                return;
            }
        };

        let step = self.controller.step(&telemetry, fw_state, now_secs);
        let desired_mode = desired_for_phase(step.phase);

        if step.drift_detected {
            self.drift_count = self.drift_count.saturating_add(1);
            self.log_warn(&format!(
                "Firmware drift #{}: readback={fw_state} while phase={:?}",
                self.drift_count, step.phase
            ));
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
            self.log_csv(&row);
        }

        let mut final_fw_state = fw_state;
        match step.action {
            Action::Write(mode) => match set_charge_mode(mode) {
                Ok(res) => {
                    self.controller.record_write_success(now_secs);
                    self.consecutive_errors = 0;
                    self.last_write_utc = Some(utc_timestamp_now());
                    if mode == DesiredChargeMode::Inhibit {
                        self.ever_inhibited = true;
                    }
                    final_fw_state = res.readback.state;
                    self.log_info(&format!(
                        "Wrote {mode:?} ok (rwReturnCode={}, readback={})",
                        res.rw_return_code, res.readback.state
                    ));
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
                    self.log_csv(&row);
                    self.last_csv_tick_secs = Some(now_secs);
                }
                Err(err) => {
                    self.controller.record_write_error(now_secs);
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    self.log_error(&format!("Failed writing {mode:?}: {err}"));
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "write_error",
                        Some(&telemetry),
                        Some(fw_state),
                        self.controller.phase().unwrap_or(step.phase),
                        Some(mode),
                        step.action,
                        extract_rw_code(&err),
                    );
                    self.log_csv(&row);
                    self.last_csv_tick_secs = Some(now_secs);
                    if self.controller.phase() == Some(ControllerPhase::SafeFault)
                        && !self.fault_logged
                    {
                        self.handle_safe_fault(&telemetry, fw_state);
                    }
                }
            },
            Action::None => {
                if step.phase == ControllerPhase::SafeFault && !self.fault_logged {
                    self.handle_safe_fault(&telemetry, fw_state);
                    self.last_csv_tick_secs = Some(now_secs);
                } else {
                    let phase_changed = self.last_phase != Some(step.phase);
                    let heartbeat_due = self
                        .last_csv_tick_secs
                        .is_none_or(|prev| now_secs.saturating_sub(prev) >= HEARTBEAT_CSV_SECS);
                    if self.config.debug_telemetry || phase_changed || heartbeat_due {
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
                        self.log_csv(&row);
                        self.last_csv_tick_secs = Some(now_secs);
                    }
                }
            }
        }

        self.last_phase = self.controller.phase();
        self.update_snapshot(telemetry, final_fw_state);
    }

    fn handle_safe_fault(&mut self, telemetry: &BatteryTelemetry, fw_state: FirmwareChargeState) {
        self.fault_logged = true;
        let reason = self.controller.fault_reason();
        self.log_error(&format!("SAFE FAULT triggered ({reason:?}); writes halted"));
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
        self.log_csv(&fault_row);

        if fw_state.is_inhibit() || self.ever_inhibited {
            match set_charge_mode(DesiredChargeMode::Auto) {
                Ok(res) => {
                    self.ever_inhibited = false;
                    self.log_info(&format!(
                        "SafeFault recovery restored Auto (readback={})",
                        res.readback.state
                    ));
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
                    self.log_csv(&row);
                }
                Err(err) => {
                    self.log_error(&format!("SafeFault Auto restore failed: {err}"));
                }
            }
        }
    }

    fn handle_ipc(&mut self, req: IpcRequest) -> IpcResponse {
        match req {
            IpcRequest::GetStatus {} => IpcResponse::Status(self.current_snapshot()),
            IpcRequest::SetLimits {
                stop_pct,
                start_pct,
            } => {
                let thresholds = match ThresholdConfig::new(start_pct, stop_pct) {
                    Ok(t) => t,
                    Err(err) => {
                        return IpcResponse::Error {
                            code: "invalid_limits".into(),
                            message: err.to_string(),
                        };
                    }
                };
                let mut next_cfg = self.config.clone();
                next_cfg.stop_pct = thresholds.stop_pct;
                next_cfg.start_pct = thresholds.start_pct;
                if let Err(err) = save_config(&self.cfg_path, &next_cfg) {
                    return IpcResponse::Error {
                        code: "config_save_failed".into(),
                        message: err,
                    };
                }
                self.config = next_cfg;
                self.controller.set_config(thresholds);
                self.log_info(&format!(
                    "Updated limits via IPC: stop={stop_pct}%, start={start_pct}%"
                ));
                self.evaluate_tick();
                IpcResponse::Ok {
                    message: format!("limits updated to stop={stop_pct}%, start={start_pct}%"),
                    status: self.current_snapshot(),
                }
            }
            IpcRequest::SetBypass { enabled } => {
                self.controller.set_bypass_until_full(enabled);
                self.log_info(&format!("Set bypass_until_full={enabled} via IPC"));
                self.evaluate_tick();
                IpcResponse::Ok {
                    message: if enabled {
                        "full-charge bypass enabled".into()
                    } else {
                        "full-charge bypass disabled".into()
                    },
                    status: self.current_snapshot(),
                }
            }
            IpcRequest::SetLimiterEnabled { enabled } => {
                let mut next_cfg = self.config.clone();
                next_cfg.limiter_enabled = enabled;
                if let Err(err) = save_config(&self.cfg_path, &next_cfg) {
                    return IpcResponse::Error {
                        code: "config_save_failed".into(),
                        message: err,
                    };
                }
                self.config = next_cfg;
                self.controller.set_limiter_enabled(enabled);
                if enabled && self.controller.phase() == Some(ControllerPhase::SafeFault) {
                    self.controller.reset_fault();
                    self.consecutive_errors = 0;
                    self.fault_logged = false;
                }
                self.log_info(&format!("Set limiter_enabled={enabled} via IPC"));
                self.evaluate_tick();
                IpcResponse::Ok {
                    message: if enabled {
                        "charge limiter resumed".into()
                    } else {
                        "charge limiter paused (Auto restored)".into()
                    },
                    status: self.current_snapshot(),
                }
            }
            IpcRequest::SetDebugTelemetry { enabled } => {
                let mut next_cfg = self.config.clone();
                next_cfg.debug_telemetry = enabled;
                if let Err(err) = save_config(&self.cfg_path, &next_cfg) {
                    return IpcResponse::Error {
                        code: "config_save_failed".into(),
                        message: err,
                    };
                }
                self.config = next_cfg;
                self.log_info(&format!("Set debug_telemetry={enabled} via IPC"));
                self.evaluate_tick();
                IpcResponse::Ok {
                    message: if enabled {
                        "debug telemetry enabled (logging every tick)".into()
                    } else {
                        "debug telemetry disabled (transitions + 60s heartbeat)".into()
                    },
                    status: self.current_snapshot(),
                }
            }
        }
    }

    fn restore_auto_on_stop(&mut self) {
        let current = read_charge_state();
        let needs_restore = match &current {
            Ok(rb) => rb.state.is_inhibit() || rb.state.is_hold(),
            Err(_) => self.ever_inhibited,
        };

        if needs_restore {
            match set_charge_mode(DesiredChargeMode::Auto) {
                Ok(res) => {
                    self.log_info(&format!(
                        "Restored Auto on service stop/shutdown (rwReturnCode={}, readback={})",
                        res.rw_return_code, res.readback.state
                    ));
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
                    self.log_csv(&row);
                }
                Err(err) => {
                    self.log_error(&format!("Failed restoring Auto on shutdown: {err}"));
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "write_error",
                        None,
                        current.as_ref().ok().map(|r| r.state),
                        ControllerPhase::SafeFault,
                        Some(DesiredChargeMode::Auto),
                        Action::Write(DesiredChargeMode::Auto),
                        extract_rw_code(&err),
                    );
                    self.log_csv(&row);
                }
            }
        } else {
            let state = current.as_ref().ok().map(|r| r.state);
            let rw = current.as_ref().ok().map(|r| r.rw_return_code);
            self.log_info(&format!(
                "Service stopping; firmware state already {state:?}"
            ));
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
            self.log_csv(&row);
        }
    }
}

/// Runs the service main control loop on the COM-initialized thread until `ScmStop` arrives.
pub fn run_control_loop(
    queue: LoopWakeQueue,
    snapshot: Arc<RwLock<ServiceStatusSnapshot>>,
) -> Result<(), String> {
    let _com = ComApartment::enter().map_err(|e| format!("COM init failed: {e}"))?;

    let logs = logs_dir();
    let log = ServiceLog::open(&logs).ok();
    let csv = CsvTelemetryLogger::open(&logs).ok();
    let cfg_path = config_path();
    let (config, cfg_warn) = load_or_init_config(&cfg_path);

    let thresholds = config.validate().unwrap_or_default();
    let mut controller = Controller::new(thresholds, ControllerSettings::default());
    controller.set_limiter_enabled(config.limiter_enabled);

    let mut state = RuntimeState {
        cfg_path,
        config: config.clone(),
        controller,
        csv,
        log,
        snapshot,
        start_instant: Instant::now(),
        ever_inhibited: false,
        last_phase: None,
        last_csv_tick_secs: None,
        last_write_utc: None,
        drift_count: 0,
        consecutive_errors: 0,
        fault_logged: false,
        suspended: false,
    };

    if let Some(w) = cfg_warn {
        state.log_warn(&w);
    }
    state.log_info(&format!(
        "Service loop starting (stop={}%, start={}%, interval={}s, enabled={})",
        config.stop_pct, config.start_pct, config.interval_secs, config.limiter_enabled
    ));

    // Startup read-only baseline check.
    match (read_battery_details(), read_charge_state()) {
        (Ok(bat), Ok(wmi)) => {
            state.ever_inhibited = wmi.state.is_inhibit();
            let startup_row = TelemetryCsvRow::new(
                utc_timestamp_now(),
                "startup",
                Some(&bat.telemetry),
                Some(wmi.state),
                ControllerPhase::IdleOnBattery,
                None,
                Action::None,
                Some(wmi.rw_return_code),
            );
            state.log_csv(&startup_row);
            if !wmi.is_healthy() {
                state.log_error(&format!(
                    "Startup WMI state unhealthy (rwReturnCode={}, sign={}, state={})",
                    wmi.rw_return_code, wmi.out_sign_ascii, wmi.state
                ));
            }
        }
        (Err(err), _) | (_, Err(err)) => {
            state.log_error(&format!("Startup telemetry/WMI read failed: {err}"));
        }
    }

    // Evaluate immediately on boot/service start.
    state.evaluate_tick();

    loop {
        let wait_dur = if state.suspended {
            None
        } else {
            Some(Duration::from_secs(state.config.interval_secs))
        };
        let events = queue.drain_or_wait(wait_dur);

        if events.is_empty() {
            if !state.suspended {
                state.evaluate_tick();
            }
            continue;
        }

        let mut stop_requested = false;
        let mut wake_eval_needed = false;

        for ev in events {
            match ev {
                LoopInput::ScmStop => {
                    stop_requested = true;
                }
                LoopInput::PowerSuspend => {
                    state.suspended = true;
                    state.log_info("PowerEvent::Suspend received; pausing polling without changing firmware mode");
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        "power_suspend",
                        None,
                        None,
                        state
                            .controller
                            .phase()
                            .unwrap_or(ControllerPhase::IdleOnBattery),
                        None,
                        Action::None,
                        None,
                    );
                    state.log_csv(&row);
                }
                LoopInput::PowerWake(label) => {
                    state.suspended = false;
                    wake_eval_needed = true;
                    state.log_info(&format!(
                        "PowerEvent({label}) received; evaluating immediately"
                    ));
                    let row = TelemetryCsvRow::new(
                        utc_timestamp_now(),
                        label,
                        None,
                        None,
                        state
                            .controller
                            .phase()
                            .unwrap_or(ControllerPhase::IdleOnBattery),
                        None,
                        Action::None,
                        None,
                    );
                    state.log_csv(&row);
                }
                LoopInput::Ipc { req, reply } => {
                    let resp = state.handle_ipc(req);
                    let _ = reply.send(resp);
                }
            }
        }

        if stop_requested {
            state.restore_auto_on_stop();
            break;
        }

        if wake_eval_needed && !state.suspended {
            state.evaluate_tick();
        }
    }

    Ok(())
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
