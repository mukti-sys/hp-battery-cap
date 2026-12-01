//! Programmatic 32x32 RGBA battery tray icons (zero external assets, zero GPU overhead).

use tray_icon::Icon;
use victus_charge_cap_core::{ControllerPhase, ServiceStatusSnapshot};

const ICON_SIZE: usize = 32;

/// Visual state mapped from live `ServiceStatusSnapshot` or offline status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayVisualState {
    LimitingInhibit,
    ChargingAuto,
    IdleOnBattery,
    BypassUntilFull,
    Paused,
    SafeFault,
    ServiceUnavailable,
}

impl TrayVisualState {
    pub fn from_snapshot(snap: Option<&ServiceStatusSnapshot>) -> Self {
        let Some(s) = snap else {
            return Self::ServiceUnavailable;
        };
        match s.phase {
            ControllerPhase::LimitingInhibit => Self::LimitingInhibit,
            ControllerPhase::ChargingAuto => Self::ChargingAuto,
            ControllerPhase::IdleOnBattery => Self::IdleOnBattery,
            ControllerPhase::BypassUntilFull => Self::BypassUntilFull,
            ControllerPhase::Paused => Self::Paused,
            ControllerPhase::SafeFault => Self::SafeFault,
        }
    }
}

/// Pre-built icon cache for all 7 visual states.
pub struct IconSet {
    limiting: Icon,
    charging: Icon,
    battery: Icon,
    bypass: Icon,
    paused: Icon,
    fault: Icon,
    offline: Icon,
}

impl IconSet {
    pub fn build() -> Result<Self, String> {
        Ok(Self {
            limiting: make_battery_icon(
                [16, 185, 129, 255],
                [220, 252, 231, 255],
                Some(80),
                false,
            )?,
            charging: make_battery_icon(
                [59, 130, 246, 255],
                [219, 234, 254, 255],
                Some(65),
                false,
            )?,
            battery: make_battery_icon(
                [203, 213, 225, 255],
                [248, 250, 252, 255],
                Some(75),
                false,
            )?,
            bypass: make_battery_icon([245, 158, 11, 255], [254, 243, 199, 255], Some(95), false)?,
            paused: make_battery_icon([180, 83, 9, 255], [253, 230, 138, 255], Some(50), false)?,
            fault: make_battery_icon([239, 68, 68, 255], [254, 202, 202, 255], Some(100), true)?,
            offline: make_battery_icon([107, 114, 128, 255], [156, 163, 175, 255], None, true)?,
        })
    }

    pub fn icon_for(&self, state: TrayVisualState) -> Icon {
        match state {
            TrayVisualState::LimitingInhibit => self.limiting.clone(),
            TrayVisualState::ChargingAuto => self.charging.clone(),
            TrayVisualState::IdleOnBattery => self.battery.clone(),
            TrayVisualState::BypassUntilFull => self.bypass.clone(),
            TrayVisualState::Paused => self.paused.clone(),
            TrayVisualState::SafeFault => self.fault.clone(),
            TrayVisualState::ServiceUnavailable => self.offline.clone(),
        }
    }
}

fn make_battery_icon(
    fill: [u8; 4],
    border: [u8; 4],
    fill_pct: Option<u8>,
    alert_dot: bool,
) -> Result<Icon, String> {
    let rgba = render_battery_rgba(fill, border, fill_pct, alert_dot);
    Icon::from_rgba(rgba, ICON_SIZE as u32, ICON_SIZE as u32)
        .map_err(|e| format!("failed creating tray icon: {e}"))
}

fn render_battery_rgba(
    fill: [u8; 4],
    border: [u8; 4],
    fill_pct: Option<u8>,
    alert_dot: bool,
) -> Vec<u8> {
    let mut buf = vec![0u8; ICON_SIZE * ICON_SIZE * 4];

    // Battery body rectangle (x: 4..26, y: 7..27) and top terminal nub (x: 11..20, y: 3..7).
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let in_nub = (11..=19).contains(&x) && (3..=6).contains(&y);
            let in_body = (4..=26).contains(&x) && (7..=28).contains(&y);
            let on_border = in_nub || (in_body && (x <= 5 || x >= 25 || y <= 8 || y >= 27));

            let mut px = [0u8; 4];
            if on_border {
                px = border;
            } else if (6..=24).contains(&x) && (9..=26).contains(&y) {
                if let Some(pct) = fill_pct {
                    let inner_h = 18usize; // y 9..=26
                    let filled_rows = (inner_h * usize::from(pct.min(100)) + 50) / 100;
                    let fill_top = 27usize.saturating_sub(filled_rows);
                    if y >= fill_top {
                        px = fill;
                    } else {
                        px = [24, 24, 27, 190];
                    }
                } else {
                    px = [39, 39, 42, 190];
                }
            }

            if alert_dot {
                let dx = x as i32 - 25;
                let dy = y as i32 - 25;
                if dx * dx + dy * dy <= 25 {
                    px = [220, 38, 38, 255];
                }
            }

            let idx = (y * ICON_SIZE + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&px);
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_seven_state_icons() {
        let icons = IconSet::build().unwrap();
        for state in [
            TrayVisualState::LimitingInhibit,
            TrayVisualState::ChargingAuto,
            TrayVisualState::IdleOnBattery,
            TrayVisualState::BypassUntilFull,
            TrayVisualState::Paused,
            TrayVisualState::SafeFault,
            TrayVisualState::ServiceUnavailable,
        ] {
            let _ = icons.icon_for(state);
        }
        assert_eq!(
            render_battery_rgba([0, 0, 0, 255], [255, 255, 255, 255], Some(80), false).len(),
            ICON_SIZE * ICON_SIZE * 4
        );
    }
}
