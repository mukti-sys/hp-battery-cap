//! Pure, deterministic charge-cap hysteresis state machine and safety circuit breakers.

use crate::config::{ControllerSettings, ThresholdConfig};
use crate::model::{
    Action, BatteryTelemetry, ControllerPhase, DesiredChargeMode, FaultReason, FirmwareChargeState,
    StepOutput,
};

/// Deterministic charge-limit policy controller (no Win32 or I/O dependencies).
#[derive(Clone, Debug)]
pub struct Controller {
    config: ThresholdConfig,
    settings: ControllerSettings,
    phase: Option<ControllerPhase>,
    limiter_enabled: bool,
    bypass_until_full: bool,
    last_write_secs: Option<u64>,
    drift_timestamps: Vec<u64>,
    hold_ticks: u8,
    consecutive_errors: u32,
    fault_reason: Option<FaultReason>,
}

impl Controller {
    /// Creates a new enabled controller with validated threshold config and settings.
    pub fn new(config: ThresholdConfig, settings: ControllerSettings) -> Self {
        Self {
            config,
            settings,
            phase: None,
            limiter_enabled: true,
            bypass_until_full: false,
            last_write_secs: None,
            drift_timestamps: Vec::new(),
            hold_ticks: 0,
            consecutive_errors: 0,
            fault_reason: None,
        }
    }

    pub fn config(&self) -> ThresholdConfig {
        self.config
    }

    pub fn set_config(&mut self, config: ThresholdConfig) {
        self.config = config;
    }

    pub fn limiter_enabled(&self) -> bool {
        self.limiter_enabled
    }

    pub fn set_limiter_enabled(&mut self, enabled: bool) {
        self.limiter_enabled = enabled;
        if !enabled {
            self.bypass_until_full = false;
        }
    }

    pub fn bypass_until_full(&self) -> bool {
        self.bypass_until_full
    }

    pub fn set_bypass_until_full(&mut self, bypass: bool) {
        self.bypass_until_full = bypass;
    }

    pub fn phase(&self) -> Option<ControllerPhase> {
        self.phase
    }

    pub fn fault_reason(&self) -> Option<FaultReason> {
        self.fault_reason
    }

    /// Clears a latched `SafeFault` after explicit user/operator intervention.
    pub fn reset_fault(&mut self) {
        self.fault_reason = None;
        self.consecutive_errors = 0;
        self.hold_ticks = 0;
        self.drift_timestamps.clear();
        if self.phase == Some(ControllerPhase::SafeFault) {
            self.phase = None;
        }
    }

    /// Records a completed firmware write and resets the consecutive-error counter.
    pub fn record_write_success(&mut self, now_secs: u64) {
        self.consecutive_errors = 0;
        self.hold_ticks = 0;
        self.last_write_secs = Some(now_secs);
    }

    /// Records a failed firmware write and trips `SafeFault` once threshold is reached.
    pub fn record_write_error(&mut self, now_secs: u64) {
        self.last_write_secs = Some(now_secs);
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        if self.consecutive_errors >= self.settings.max_consecutive_write_errors {
            self.trip_fault(FaultReason::ConsecutiveWriteErrors(self.consecutive_errors));
        }
    }

    /// Evaluates one deterministic control tick given current telemetry, firmware state, and clock.
    pub fn step(
        &mut self,
        telemetry: &BatteryTelemetry,
        firmware_state: FirmwareChargeState,
        now_secs: u64,
    ) -> StepOutput {
        // Rule 1: Unknown firmware state or latched fault always halts writes.
        if self.phase == Some(ControllerPhase::SafeFault) || self.fault_reason.is_some() {
            self.hold_ticks = 0;
            self.phase = Some(ControllerPhase::SafeFault);
            return self.output(Action::None, false);
        }
        if let FirmwareChargeState::Unknown(code) = firmware_state {
            self.trip_fault(FaultReason::UnknownFirmwareState(code));
            return self.output(Action::None, false);
        }

        // Rule 2: Limiter paused/disabled -> restore Auto immediately (bypasses cooldown).
        if !self.limiter_enabled {
            self.hold_ticks = 0;
            self.phase = Some(ControllerPhase::Paused);
            let action = if telemetry.ac_online
                && (firmware_state.is_inhibit() || firmware_state.is_hold())
            {
                Action::Write(DesiredChargeMode::Auto)
            } else {
                Action::None
            };
            return self.output(action, false);
        }

        // Rule 3: On battery -> never write, clear one-shot bypass.
        if !telemetry.ac_online {
            self.hold_ticks = 0;
            self.bypass_until_full = false;
            self.phase = Some(ControllerPhase::IdleOnBattery);
            return self.output(Action::None, false);
        }

        // Rule 4: One-shot full-charge bypass while on AC.
        if self.bypass_until_full {
            if is_full_charge_complete(telemetry) {
                self.bypass_until_full = false;
            } else {
                self.hold_ticks = 0;
                self.phase = Some(ControllerPhase::BypassUntilFull);
                let action = if !firmware_state.is_auto() && self.cooldown_elapsed(now_secs) {
                    Action::Write(DesiredChargeMode::Auto)
                } else {
                    Action::None
                };
                return self.output(action, false);
            }
        }

        // Rule 5: Normal AC hysteresis + firmware drift protection.
        let prev_phase = self.phase;
        let target_phase =
            self.evaluate_hysteresis_target(telemetry.soc_pct, firmware_state, prev_phase);

        let mut drift_detected = false;
        if prev_phase == Some(ControllerPhase::LimitingInhibit)
            && target_phase == ControllerPhase::LimitingInhibit
            && firmware_state.is_auto()
        {
            drift_detected = true;
            self.prune_drifts(now_secs);
            self.drift_timestamps.push(now_secs);
            if self.drift_timestamps.len() >= self.settings.max_drifts_per_window {
                self.trip_fault(FaultReason::ExcessiveFirmwareDrift {
                    count: self.drift_timestamps.len(),
                    window_secs: self.settings.drift_window_secs,
                });
                return self.output(Action::None, true);
            }
        }

        let hold_ready = if telemetry.ac_online
            && target_phase == ControllerPhase::ChargingAuto
            && firmware_state.is_hold()
        {
            self.hold_ticks = self.hold_ticks.saturating_add(1);
            self.hold_ticks >= 2
        } else {
            self.hold_ticks = 0;
            false
        };

        self.phase = Some(target_phase);
        let action = match target_phase {
            ControllerPhase::LimitingInhibit
                if !firmware_state.is_inhibit() && self.cooldown_elapsed(now_secs) =>
            {
                Action::Write(DesiredChargeMode::Inhibit)
            }
            ControllerPhase::ChargingAuto
                if (firmware_state.is_inhibit() || (firmware_state.is_hold() && hold_ready))
                    && self.cooldown_elapsed(now_secs) =>
            {
                Action::Write(DesiredChargeMode::Auto)
            }
            _ => Action::None,
        };

        self.output(action, drift_detected)
    }

    fn evaluate_hysteresis_target(
        &self,
        soc_pct: u8,
        firmware_state: FirmwareChargeState,
        prev_phase: Option<ControllerPhase>,
    ) -> ControllerPhase {
        if soc_pct >= self.config.stop_pct {
            ControllerPhase::LimitingInhibit
        } else if soc_pct <= self.config.start_pct {
            ControllerPhase::ChargingAuto
        } else {
            let keep_limiting = prev_phase == Some(ControllerPhase::LimitingInhibit)
                || (prev_phase.is_none() && firmware_state.is_inhibit());
            if keep_limiting {
                ControllerPhase::LimitingInhibit
            } else {
                ControllerPhase::ChargingAuto
            }
        }
    }

    fn cooldown_elapsed(&self, now_secs: u64) -> bool {
        match self.last_write_secs {
            None => true,
            Some(prev) => now_secs.saturating_sub(prev) >= self.settings.write_cooldown_secs,
        }
    }

    fn prune_drifts(&mut self, now_secs: u64) {
        let window = self.settings.drift_window_secs;
        self.drift_timestamps
            .retain(|&ts| now_secs.saturating_sub(ts) <= window);
    }

    fn trip_fault(&mut self, reason: FaultReason) {
        self.fault_reason = Some(reason);
        self.hold_ticks = 0;
        self.phase = Some(ControllerPhase::SafeFault);
    }

    fn output(&self, action: Action, drift_detected: bool) -> StepOutput {
        StepOutput {
            phase: self.phase.unwrap_or(ControllerPhase::IdleOnBattery),
            action,
            drift_detected,
            bypass_until_full: self.bypass_until_full,
            fault_reason: self.fault_reason,
        }
    }
}

fn is_full_charge_complete(telemetry: &BatteryTelemetry) -> bool {
    telemetry.soc_pct == 100
        || (telemetry.soc_pct >= 99 && (!telemetry.charging || telemetry.charge_rate_mw == Some(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigError;

    fn sample_telemetry(ac_online: bool, soc_pct: u8) -> BatteryTelemetry {
        BatteryTelemetry {
            ac_online,
            charging: ac_online,
            discharging: !ac_online,
            soc_pct,
            windows_soc_pct: Some(soc_pct),
            remaining_mwh: None,
            full_charged_mwh: None,
            voltage_mv: Some(15_500),
            charge_rate_mw: if ac_online { Some(45_000) } else { Some(0) },
            discharge_rate_mw: Some(0),
            cycle_count: Some(154),
            temperature_deci_k: None,
        }
    }

    #[test]
    fn threshold_config_validation() {
        assert_eq!(
            ThresholdConfig::new(75, 80).unwrap(),
            ThresholdConfig {
                start_pct: 75,
                stop_pct: 80
            }
        );
        assert!(matches!(
            ThresholdConfig::new(19, 80),
            Err(ConfigError::StartTooLow { .. })
        ));
        assert!(matches!(
            ThresholdConfig::new(75, 101),
            Err(ConfigError::StopTooHigh { .. })
        ));
        assert!(matches!(
            ThresholdConfig::new(80, 80),
            Err(ConfigError::InvalidOrder { .. })
        ));
        assert!(matches!(
            ThresholdConfig::new(82, 80),
            Err(ConfigError::InvalidOrder { .. })
        ));
        assert!(matches!(
            ThresholdConfig::new(79, 80),
            Err(ConfigError::GapTooSmall { .. })
        ));
        assert!(ThresholdConfig::new(78, 80).is_ok());
    }

    #[test]
    fn full_hysteresis_cycle() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());

        let s1 = ctrl.step(
            &sample_telemetry(true, 70),
            FirmwareChargeState::AutoCharging,
            10,
        );
        assert_eq!(s1.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s1.action, Action::None);

        let s2 = ctrl.step(
            &sample_telemetry(true, 79),
            FirmwareChargeState::AutoCharging,
            25,
        );
        assert_eq!(s2.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s2.action, Action::None);

        let s3 = ctrl.step(
            &sample_telemetry(true, 80),
            FirmwareChargeState::AutoCharging,
            40,
        );
        assert_eq!(s3.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s3.action, Action::Write(DesiredChargeMode::Inhibit));
        ctrl.record_write_success(40);

        let s4 = ctrl.step(
            &sample_telemetry(true, 77),
            FirmwareChargeState::Inhibit,
            55,
        );
        assert_eq!(s4.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s4.action, Action::None);

        let s5 = ctrl.step(
            &sample_telemetry(true, 75),
            FirmwareChargeState::Inhibit,
            70,
        );
        assert_eq!(s5.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s5.action, Action::Write(DesiredChargeMode::Auto));
    }

    #[test]
    fn fresh_startup_inside_deadband_follows_firmware_mode() {
        let mut ctrl_inhibit =
            Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        let s1 = ctrl_inhibit.step(&sample_telemetry(true, 77), FirmwareChargeState::Inhibit, 0);
        assert_eq!(s1.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s1.action, Action::None);

        let mut ctrl_auto =
            Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        let s2 = ctrl_auto.step(
            &sample_telemetry(true, 77),
            FirmwareChargeState::AutoCharging,
            0,
        );
        assert_eq!(s2.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s2.action, Action::None);
    }

    #[test]
    fn ac_unplug_clears_bypass_and_replug_applies_cap() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        ctrl.set_bypass_until_full(true);

        let s1 = ctrl.step(
            &sample_telemetry(false, 82),
            FirmwareChargeState::Discharging,
            10,
        );
        assert_eq!(s1.phase, ControllerPhase::IdleOnBattery);
        assert_eq!(s1.action, Action::None);
        assert!(!s1.bypass_until_full);

        let s2 = ctrl.step(
            &sample_telemetry(true, 82),
            FirmwareChargeState::AutoCharging,
            20,
        );
        assert_eq!(s2.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s2.action, Action::Write(DesiredChargeMode::Inhibit));
    }

    #[test]
    fn bypass_until_full_completes_at_100_or_99_idle() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        ctrl.set_bypass_until_full(true);

        let s1 = ctrl.step(
            &sample_telemetry(true, 85),
            FirmwareChargeState::Inhibit,
            10,
        );
        assert_eq!(s1.phase, ControllerPhase::BypassUntilFull);
        assert_eq!(s1.action, Action::Write(DesiredChargeMode::Auto));
        ctrl.record_write_success(10);

        // At 100%, bypass clears and transitions immediately to LimitingInhibit.
        let s2 = ctrl.step(
            &sample_telemetry(true, 100),
            FirmwareChargeState::AutoCharging,
            25,
        );
        assert_eq!(s2.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s2.action, Action::Write(DesiredChargeMode::Inhibit));
        assert!(!s2.bypass_until_full);

        // Also test 99% with charge_rate_mw == Some(0).
        let mut ctrl2 = Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        ctrl2.set_bypass_until_full(true);
        let mut t99 = sample_telemetry(true, 99);
        t99.charge_rate_mw = Some(0);
        let s3 = ctrl2.step(&t99, FirmwareChargeState::AutoIdle, 50);
        assert_eq!(s3.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s3.action, Action::Write(DesiredChargeMode::Inhibit));
        assert!(!s3.bypass_until_full);
    }

    #[test]
    fn write_cooldown_and_paused_bypass() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());

        let s1 = ctrl.step(
            &sample_telemetry(true, 82),
            FirmwareChargeState::AutoCharging,
            100,
        );
        assert_eq!(s1.action, Action::Write(DesiredChargeMode::Inhibit));
        ctrl.record_write_success(100);

        // Within 10s cooldown: duplicate write suppressed.
        let s2 = ctrl.step(
            &sample_telemetry(true, 82),
            FirmwareChargeState::AutoCharging,
            105,
        );
        assert_eq!(s2.action, Action::None);

        // Limiter paused while firmware is Inhibit: bypasses cooldown immediately.
        ctrl.set_limiter_enabled(false);
        let s3 = ctrl.step(
            &sample_telemetry(true, 82),
            FirmwareChargeState::Inhibit,
            106,
        );
        assert_eq!(s3.phase, ControllerPhase::Paused);
        assert_eq!(s3.action, Action::Write(DesiredChargeMode::Auto));
    }

    #[test]
    fn drift_detection_and_circuit_breaker() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());

        // Enter LimitingInhibit.
        let s0 = ctrl.step(
            &sample_telemetry(true, 81),
            FirmwareChargeState::AutoCharging,
            0,
        );
        assert_eq!(s0.action, Action::Write(DesiredChargeMode::Inhibit));
        ctrl.record_write_success(0);

        // Drift 1 (t=15).
        let s1 = ctrl.step(
            &sample_telemetry(true, 81),
            FirmwareChargeState::AutoCharging,
            15,
        );
        assert!(s1.drift_detected);
        assert_eq!(s1.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s1.action, Action::Write(DesiredChargeMode::Inhibit));
        ctrl.record_write_success(15);

        // Drift 2 (t=30).
        let s2 = ctrl.step(
            &sample_telemetry(true, 81),
            FirmwareChargeState::AutoCharging,
            30,
        );
        assert!(s2.drift_detected);
        assert_eq!(s2.phase, ControllerPhase::LimitingInhibit);
        assert_eq!(s2.action, Action::Write(DesiredChargeMode::Inhibit));
        ctrl.record_write_success(30);

        // Drift 3 within 60s (t=45) -> SafeFault, stops writing.
        let s3 = ctrl.step(
            &sample_telemetry(true, 81),
            FirmwareChargeState::AutoCharging,
            45,
        );
        assert!(s3.drift_detected);
        assert_eq!(s3.phase, ControllerPhase::SafeFault);
        assert_eq!(s3.action, Action::None);
        assert!(matches!(
            s3.fault_reason,
            Some(FaultReason::ExcessiveFirmwareDrift {
                count: 3,
                window_secs: 60
            })
        ));
    }

    #[test]
    fn consecutive_write_errors_trip_safe_fault() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        ctrl.record_write_error(10);
        ctrl.record_write_error(20);
        assert_eq!(ctrl.fault_reason(), None);

        ctrl.record_write_error(30);
        assert_eq!(
            ctrl.fault_reason(),
            Some(FaultReason::ConsecutiveWriteErrors(3))
        );
        let s = ctrl.step(
            &sample_telemetry(true, 85),
            FirmwareChargeState::AutoCharging,
            45,
        );
        assert_eq!(s.phase, ControllerPhase::SafeFault);
        assert_eq!(s.action, Action::None);
    }

    #[test]
    fn unknown_firmware_state_trips_safe_fault_immediately() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());
        let s = ctrl.step(
            &sample_telemetry(true, 80),
            FirmwareChargeState::Unknown(0xFF),
            10,
        );
        assert_eq!(s.phase, ControllerPhase::SafeFault);
        assert_eq!(s.action, Action::None);
        assert_eq!(
            s.fault_reason,
            Some(FaultReason::UnknownFirmwareState(0xFF))
        );

        // Stays in SafeFault even if subsequent reads look normal until reset_fault().
        let s2 = ctrl.step(
            &sample_telemetry(true, 80),
            FirmwareChargeState::AutoCharging,
            25,
        );
        assert_eq!(s2.phase, ControllerPhase::SafeFault);
        assert_eq!(s2.action, Action::None);
    }

    #[test]
    fn hold_soft_start_debounces_before_writing_auto() {
        let mut ctrl = Controller::new(ThresholdConfig::default(), ControllerSettings::default());

        // Single Hold tick on AC plug-in soft-start does not trigger a WMI write.
        let s1 = ctrl.step(&sample_telemetry(true, 49), FirmwareChargeState::Hold, 0);
        assert_eq!(s1.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s1.action, Action::None);

        // Self-recovery to AutoCharging resets the debounce counter.
        let s2 = ctrl.step(
            &sample_telemetry(true, 50),
            FirmwareChargeState::AutoCharging,
            15,
        );
        assert_eq!(s2.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s2.action, Action::None);

        // Two consecutive Hold ticks are required before writing Auto.
        let s3 = ctrl.step(&sample_telemetry(true, 50), FirmwareChargeState::Hold, 30);
        assert_eq!(s3.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s3.action, Action::None);

        let s4 = ctrl.step(&sample_telemetry(true, 50), FirmwareChargeState::Hold, 45);
        assert_eq!(s4.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s4.action, Action::Write(DesiredChargeMode::Auto));
        ctrl.record_write_success(45);

        // Unplugging AC clears any accumulated Hold count before replug.
        let _ = ctrl.step(&sample_telemetry(true, 50), FirmwareChargeState::Hold, 60);
        let _ = ctrl.step(
            &sample_telemetry(false, 49),
            FirmwareChargeState::Discharging,
            75,
        );
        let s5 = ctrl.step(&sample_telemetry(true, 49), FirmwareChargeState::Hold, 90);
        assert_eq!(s5.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s5.action, Action::None);

        // Inhibit in ChargingAuto still restores Auto immediately after cooldown.
        let s6 = ctrl.step(
            &sample_telemetry(true, 75),
            FirmwareChargeState::Inhibit,
            105,
        );
        assert_eq!(s6.phase, ControllerPhase::ChargingAuto);
        assert_eq!(s6.action, Action::Write(DesiredChargeMode::Auto));
    }
}
