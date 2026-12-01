//! Tray context menu, tooltip/status formatting, and event dispatch.

use crate::icons::{IconSet, TrayVisualState};
use crate::platform::{is_autostart_enabled, set_autostart_enabled};
use crate::worker::{TrayCommand, WorkerBridge};
use tray_icon::TrayIcon;
use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem};
use victus_charge_cap_core::{ControllerPhase, FirmwareChargeState, ServiceStatusSnapshot};

const MAX_TOOLTIP_UTF16: usize = 127;

/// Action to execute on the UI thread after releasing `APP_RUNTIME` borrow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuClickOutcome {
    pub open_logs: bool,
    pub quit: bool,
}

/// Fixed cap presets `(stop_pct, start_pct)` shown in the tray menu.
pub const PRESETS: [(u8, u8); 4] = [(60, 55), (75, 70), (80, 75), (85, 80)];

/// Holds handles to dynamic menu items so status updates mutate text & checkmarks in place.
pub struct TrayUi {
    tray: TrayIcon,
    icons: IconSet,
    status_line1: MenuItem,
    status_line2: MenuItem,
    presets: [CheckMenuItem; 4],
    bypass_item: CheckMenuItem,
    toggle_limiter_item: MenuItem,
    autostart_item: CheckMenuItem,
    open_logs_item: MenuItem,
    quit_item: MenuItem,
    last_visual: Option<TrayVisualState>,
    last_limiter_enabled: bool,
}

impl TrayUi {
    /// Builds the native menu and tray icon on the main Win32 UI thread.
    pub fn build(tray_builder: tray_icon::TrayIconBuilder) -> Result<Self, String> {
        let icons = IconSet::build()?;
        let menu = Menu::new();

        let status_line1 = MenuItem::new("Victus Charge Cap: Connecting...", false, None);
        let status_line2 = MenuItem::new("Cap: -- / -- • FW: --", false, None);

        let presets = [
            CheckMenuItem::new("Cap at 60% (Resume 55%)", false, false, None),
            CheckMenuItem::new("Cap at 75% (Resume 70%)", false, false, None),
            CheckMenuItem::new("Cap at 80% (Resume 75%)", false, false, None),
            CheckMenuItem::new("Cap at 85% (Resume 80%)", false, false, None),
        ];

        let bypass_item = CheckMenuItem::new("Charge to 100% Once (Bypass)", false, false, None);
        let toggle_limiter_item = MenuItem::new("Pause Limiter (Normal Charging)", false, None);
        let autostart_item =
            CheckMenuItem::new("Start Tray at Login", true, is_autostart_enabled(), None);
        let open_logs_item = MenuItem::new("Open Logs Folder", true, None);
        let quit_item = MenuItem::new("Quit Tray (Service Keeps Running)", true, None);

        let append_res = (|| -> Result<(), Box<dyn std::error::Error>> {
            menu.append(&status_line1)?;
            menu.append(&status_line2)?;
            menu.append(&PredefinedMenuItem::separator())?;
            for item in &presets {
                menu.append(item)?;
            }
            menu.append(&PredefinedMenuItem::separator())?;
            menu.append(&bypass_item)?;
            menu.append(&toggle_limiter_item)?;
            menu.append(&PredefinedMenuItem::separator())?;
            menu.append(&autostart_item)?;
            menu.append(&open_logs_item)?;
            menu.append(&PredefinedMenuItem::separator())?;
            menu.append(&quit_item)?;
            Ok(())
        })();
        if let Err(err) = append_res {
            return Err(format!("failed constructing tray menu: {err}"));
        }

        let initial_icon = icons.icon_for(TrayVisualState::ServiceUnavailable);
        let tray = tray_builder
            .with_menu(Box::new(menu))
            .with_icon(initial_icon)
            .with_tooltip("Victus Charge Cap: Connecting...")
            .build()
            .map_err(|e| format!("failed creating tray icon: {e}"))?;

        Ok(Self {
            tray,
            icons,
            status_line1,
            status_line2,
            presets,
            bypass_item,
            toggle_limiter_item,
            autostart_item,
            open_logs_item,
            quit_item,
            last_visual: None,
            last_limiter_enabled: true,
        })
    }

    /// Refreshes icon, tooltip, and menu labels/checkmarks from the latest snapshot.
    pub fn apply_snapshot(&mut self, snap: Option<&ServiceStatusSnapshot>) {
        let visual = TrayVisualState::from_snapshot(snap);
        if self.last_visual != Some(visual) {
            let _ = self.tray.set_icon(Some(self.icons.icon_for(visual)));
            self.last_visual = Some(visual);
        }

        let tooltip = format_tooltip(snap);
        let _ = self.tray.set_tooltip(Some(&tooltip));

        let (line1, line2) = format_menu_status_lines(snap);
        self.status_line1.set_text(&line1);
        self.status_line2.set_text(&line2);

        match snap {
            Some(s) => {
                self.last_limiter_enabled = s.limiter_enabled;
                for (idx, (stop, start)) in PRESETS.iter().enumerate() {
                    self.presets[idx].set_enabled(true);
                    self.presets[idx]
                        .set_checked(s.config.stop_pct == *stop && s.config.start_pct == *start);
                }
                self.bypass_item.set_enabled(true);
                self.bypass_item.set_checked(s.bypass_until_full);
                self.toggle_limiter_item.set_enabled(true);
                self.toggle_limiter_item.set_text(if s.limiter_enabled {
                    "Pause Limiter (Normal Charging)"
                } else {
                    "Resume Limiter"
                });
            }
            None => {
                for item in &self.presets {
                    item.set_enabled(false);
                    item.set_checked(false);
                }
                self.bypass_item.set_enabled(false);
                self.bypass_item.set_checked(false);
                self.toggle_limiter_item.set_enabled(false);
                self.toggle_limiter_item.set_text("Service Offline");
            }
        }
    }

    /// Processes a menu item click without blocking or re-entering `APP_RUNTIME`.
    pub fn handle_menu_click(&mut self, id: &MenuId, bridge: &WorkerBridge) -> MenuClickOutcome {
        for (idx, (stop_pct, start_pct)) in PRESETS.iter().enumerate() {
            if id == self.presets[idx].id() {
                bridge.send_command(TrayCommand::SetLimits {
                    stop_pct: *stop_pct,
                    start_pct: *start_pct,
                });
                return MenuClickOutcome::default();
            }
        }

        if id == self.bypass_item.id() {
            let next = self.bypass_item.is_checked();
            bridge.send_command(TrayCommand::SetBypass { enabled: next });
            return MenuClickOutcome::default();
        }

        if id == self.toggle_limiter_item.id() {
            bridge.send_command(TrayCommand::SetLimiterEnabled {
                enabled: !self.last_limiter_enabled,
            });
            return MenuClickOutcome::default();
        }

        if id == self.autostart_item.id() {
            let desired = self.autostart_item.is_checked();
            if set_autostart_enabled(desired).is_err() {
                self.autostart_item.set_checked(!desired);
            }
            return MenuClickOutcome::default();
        }

        if id == self.open_logs_item.id() {
            return MenuClickOutcome {
                open_logs: true,
                quit: false,
            };
        }

        if id == self.quit_item.id() {
            bridge.send_command(TrayCommand::Shutdown);
            return MenuClickOutcome {
                open_logs: false,
                quit: true,
            };
        }

        MenuClickOutcome::default()
    }
}

/// Formats tooltip text strictly clamped to 127 UTF-16 code units (`NOTIFYICONDATAW.szTip`).
pub fn format_tooltip(snap: Option<&ServiceStatusSnapshot>) -> String {
    let raw = match snap {
        None => "Victus Charge Cap: Service Offline".to_string(),
        Some(s) => {
            let soc = s.telemetry.soc_pct;
            let stop = s.config.stop_pct;
            let start = s.config.start_pct;
            match s.phase {
                ControllerPhase::LimitingInhibit => {
                    format!("Victus Charge Cap: {soc}% — Holding on AC (Cap {stop}/{start}%)")
                }
                ControllerPhase::ChargingAuto => {
                    format!("Victus Charge Cap: {soc}% — Charging to {stop}% (Resume {start}%)")
                }
                ControllerPhase::IdleOnBattery => {
                    format!("Victus Charge Cap: {soc}% — On Battery (Cap {stop}/{start}%)")
                }
                ControllerPhase::BypassUntilFull => {
                    format!("Victus Charge Cap: {soc}% — Charging to 100% (One-Time Bypass)")
                }
                ControllerPhase::Paused => {
                    format!("Victus Charge Cap: {soc}% — Paused (Normal Charging)")
                }
                ControllerPhase::SafeFault => {
                    "Victus Charge Cap: FAULT — Writes Halted (Check Logs)".to_string()
                }
            }
        }
    };
    clamp_utf16(&raw, MAX_TOOLTIP_UTF16)
}

/// Formats the two disabled status lines displayed at the top of the tray menu.
pub fn format_menu_status_lines(snap: Option<&ServiceStatusSnapshot>) -> (String, String) {
    let Some(s) = snap else {
        return (
            "Service Offline (Run `victus-cap service start`)".to_string(),
            "Cap: -- / -- • FW: Unavailable".to_string(),
        );
    };

    let soc = s.telemetry.soc_pct;
    let watts = format_power_watts(s);
    let state_desc = match s.phase {
        ControllerPhase::LimitingInhibit => format!("Holding on AC ({watts})"),
        ControllerPhase::ChargingAuto => format!("Charging ({watts})"),
        ControllerPhase::IdleOnBattery => format!("On Battery ({watts})"),
        ControllerPhase::BypassUntilFull => format!("Bypass to 100% ({watts})"),
        ControllerPhase::Paused => format!("Paused ({watts})"),
        ControllerPhase::SafeFault => "SAFE FAULT (Writes Halted)".to_string(),
    };
    let line1 = format!("{soc}% • {state_desc}");

    let is_preset = PRESETS
        .iter()
        .any(|&(stop, start)| stop == s.config.stop_pct && start == s.config.start_pct);
    let cap_prefix = if is_preset { "Cap" } else { "Custom" };
    let fw_label = short_fw_label(s.firmware_state);
    let line2 = format!(
        "{cap_prefix}: {}% / {}% • FW: {fw_label}",
        s.config.stop_pct, s.config.start_pct
    );

    (line1, line2)
}

fn format_power_watts(s: &ServiceStatusSnapshot) -> String {
    if let Some(mw) = s.telemetry.charge_rate_mw
        && mw > 0
    {
        return format!("+{:.1} W", f64::from(mw) / 1000.0);
    }
    if let Some(mw) = s.telemetry.discharge_rate_mw
        && mw > 0
    {
        return format!("-{:.1} W", f64::from(mw) / 1000.0);
    }
    "0.0 W".to_string()
}

fn short_fw_label(state: FirmwareChargeState) -> &'static str {
    match state {
        FirmwareChargeState::AutoIdle => "Auto (Idle)",
        FirmwareChargeState::AutoCharging => "Auto (Charging)",
        FirmwareChargeState::Discharging => "Discharging",
        FirmwareChargeState::Hold => "Hold",
        FirmwareChargeState::Inhibit => "Inhibit",
        FirmwareChargeState::Unknown(_) => "Unknown",
    }
}

fn clamp_utf16(text: &str, max_units: usize) -> String {
    if text.encode_utf16().count() <= max_units {
        return text.to_string();
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use victus_charge_cap_core::{BatteryTelemetry, ServiceConfig};

    fn snap_for(
        phase: ControllerPhase,
        fw: FirmwareChargeState,
        stop: u8,
        start: u8,
        charge_mw: u32,
        discharge_mw: u32,
    ) -> ServiceStatusSnapshot {
        ServiceStatusSnapshot {
            service_version: "0.1.0".into(),
            uptime_secs: 10,
            config: ServiceConfig {
                stop_pct: stop,
                start_pct: start,
                ..ServiceConfig::default()
            },
            limiter_enabled: phase != ControllerPhase::Paused,
            bypass_until_full: phase == ControllerPhase::BypassUntilFull,
            phase,
            firmware_state: fw,
            telemetry: BatteryTelemetry {
                ac_online: phase != ControllerPhase::IdleOnBattery,
                charging: charge_mw > 0,
                discharging: discharge_mw > 0,
                soc_pct: 80,
                windows_soc_pct: Some(80),
                remaining_mwh: Some(51_520),
                full_charged_mwh: Some(64_402),
                voltage_mv: Some(16_100),
                charge_rate_mw: Some(charge_mw),
                discharge_rate_mw: Some(discharge_mw),
                cycle_count: Some(154),
                temperature_deci_k: None,
            },
            last_write_utc: None,
            drift_count: 0,
            consecutive_errors: 0,
            fault_reason: None,
        }
    }

    #[test]
    fn tooltips_stay_under_127_utf16_units() {
        assert!(format_tooltip(None).encode_utf16().count() <= MAX_TOOLTIP_UTF16);
        for (phase, fw) in [
            (
                ControllerPhase::LimitingInhibit,
                FirmwareChargeState::Inhibit,
            ),
            (
                ControllerPhase::ChargingAuto,
                FirmwareChargeState::AutoCharging,
            ),
            (
                ControllerPhase::IdleOnBattery,
                FirmwareChargeState::Discharging,
            ),
            (
                ControllerPhase::BypassUntilFull,
                FirmwareChargeState::AutoCharging,
            ),
            (ControllerPhase::Paused, FirmwareChargeState::AutoCharging),
            (ControllerPhase::SafeFault, FirmwareChargeState::Unknown(99)),
        ] {
            let s = snap_for(phase, fw, 80, 75, 0, 0);
            let tip = format_tooltip(Some(&s));
            assert!(tip.encode_utf16().count() <= MAX_TOOLTIP_UTF16);
        }
    }

    #[test]
    fn formats_status_lines_and_custom_thresholds() {
        let s1 = snap_for(
            ControllerPhase::ChargingAuto,
            FirmwareChargeState::AutoCharging,
            80,
            75,
            35_100,
            0,
        );
        let (l1, l2) = format_menu_status_lines(Some(&s1));
        assert_eq!(l1, "80% • Charging (+35.1 W)");
        assert_eq!(l2, "Cap: 80% / 75% • FW: Auto (Charging)");

        let s2 = snap_for(
            ControllerPhase::LimitingInhibit,
            FirmwareChargeState::Inhibit,
            82,
            77,
            0,
            0,
        );
        let (c1, c2) = format_menu_status_lines(Some(&s2));
        assert_eq!(c1, "80% • Holding on AC (0.0 W)");
        assert_eq!(c2, "Custom: 82% / 77% • FW: Inhibit");
    }
}
