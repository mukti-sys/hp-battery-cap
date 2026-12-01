//! Configuration types and validation for battery charge-cap policy.

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MIN_START_PCT: u8 = 20;
pub const MAX_STOP_PCT: u8 = 100;
pub const MIN_HYSTERESIS_GAP_PCT: u8 = 2;

/// Validated charge start/stop percentage thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThresholdConfig {
    pub stop_pct: u8,
    pub start_pct: u8,
}

impl Default for ThresholdConfig {
    fn default() -> Self {
        Self {
            stop_pct: 80,
            start_pct: 75,
        }
    }
}

impl ThresholdConfig {
    /// Creates and validates a threshold pair.
    pub fn new(start_pct: u8, stop_pct: u8) -> Result<Self, ConfigError> {
        let cfg = Self {
            stop_pct,
            start_pct,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates that `20 <= start_pct < stop_pct <= 100` with at least a 2-point gap.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.start_pct < MIN_START_PCT {
            return Err(ConfigError::StartTooLow {
                start_pct: self.start_pct,
                min: MIN_START_PCT,
            });
        }
        if self.stop_pct > MAX_STOP_PCT {
            return Err(ConfigError::StopTooHigh {
                stop_pct: self.stop_pct,
                max: MAX_STOP_PCT,
            });
        }
        if self.start_pct >= self.stop_pct {
            return Err(ConfigError::InvalidOrder {
                start_pct: self.start_pct,
                stop_pct: self.stop_pct,
            });
        }
        if self.stop_pct - self.start_pct < MIN_HYSTERESIS_GAP_PCT {
            return Err(ConfigError::GapTooSmall {
                start_pct: self.start_pct,
                stop_pct: self.stop_pct,
                min_gap: MIN_HYSTERESIS_GAP_PCT,
            });
        }
        Ok(())
    }
}

/// Timing and safety circuit-breaker settings for the charge controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerSettings {
    pub write_cooldown_secs: u64,
    pub max_drifts_per_window: usize,
    pub drift_window_secs: u64,
    pub max_consecutive_write_errors: u32,
}

impl Default for ControllerSettings {
    fn default() -> Self {
        Self {
            write_cooldown_secs: 10,
            max_drifts_per_window: 3,
            drift_window_secs: 60,
            max_consecutive_write_errors: 3,
        }
    }
}

/// Errors produced when validating charge threshold settings.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("start threshold {start_pct}% is below minimum {min}%")]
    StartTooLow { start_pct: u8, min: u8 },
    #[error("stop threshold {stop_pct}% exceeds maximum {max}%")]
    StopTooHigh { stop_pct: u8, max: u8 },
    #[error(
        "start threshold ({start_pct}%) must be strictly less than stop threshold ({stop_pct}%)"
    )]
    InvalidOrder { start_pct: u8, stop_pct: u8 },
    #[error("gap between stop ({stop_pct}%) and start ({start_pct}%) must be at least {min_gap}%")]
    GapTooSmall {
        start_pct: u8,
        stop_pct: u8,
        min_gap: u8,
    },
}
