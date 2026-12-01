//! Persistent TOML configuration and validation for the `VictusChargeCap` Windows service.

use crate::config::{ConfigError, ThresholdConfig};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const SERVICE_NAME: &str = "VictusChargeCap";
pub const SERVICE_DISPLAY_NAME: &str = "Victus Battery Charge Cap";
pub const SERVICE_DESCRIPTION: &str =
    "Safely caps HP Victus battery charging via HP WMI (CommandType 0x2B).";
pub const SERVICE_CONFIG_VERSION: u32 = 1;
pub const MIN_POLL_INTERVAL_SECS: u64 = 5;
pub const MAX_POLL_INTERVAL_SECS: u64 = 300;

/// Service configuration persisted atomically in `%ProgramData%\VictusChargeCap\config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub version: u32,
    pub stop_pct: u8,
    pub start_pct: u8,
    pub interval_secs: u64,
    pub limiter_enabled: bool,
    pub debug_telemetry: bool,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        let thresholds = ThresholdConfig::default();
        Self {
            version: SERVICE_CONFIG_VERSION,
            stop_pct: thresholds.stop_pct,
            start_pct: thresholds.start_pct,
            interval_secs: 15,
            limiter_enabled: true,
            debug_telemetry: false,
        }
    }
}

impl ServiceConfig {
    /// Validates all config bounds before applying or saving to disk.
    pub fn validate(&self) -> Result<ThresholdConfig, ServiceConfigError> {
        if self.version != SERVICE_CONFIG_VERSION {
            return Err(ServiceConfigError::UnsupportedVersion(self.version));
        }
        if !(MIN_POLL_INTERVAL_SECS..=MAX_POLL_INTERVAL_SECS).contains(&self.interval_secs) {
            return Err(ServiceConfigError::InvalidInterval {
                interval_secs: self.interval_secs,
                min: MIN_POLL_INTERVAL_SECS,
                max: MAX_POLL_INTERVAL_SECS,
            });
        }
        Ok(ThresholdConfig::new(self.start_pct, self.stop_pct)?)
    }

    /// Parses and validates a TOML string.
    pub fn from_toml_str(contents: &str) -> Result<Self, ServiceConfigError> {
        let cfg: Self = toml::from_str(contents)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serializes a validated `ServiceConfig` into pretty TOML.
    pub fn to_toml_string(&self) -> Result<String, ServiceConfigError> {
        self.validate()?;
        Ok(toml::to_string_pretty(self)?)
    }
}

/// Errors produced when loading, parsing, or validating `ServiceConfig`.
#[derive(Debug, Error)]
pub enum ServiceConfigError {
    #[error("unsupported config version {0} (expected {SERVICE_CONFIG_VERSION})")]
    UnsupportedVersion(u32),
    #[error("poll interval {interval_secs}s out of allowed range ({min}..={max}s)")]
    InvalidInterval {
        interval_secs: u64,
        min: u64,
        max: u64,
    },
    #[error(transparent)]
    Threshold(#[from] ConfigError),
    #[error("invalid config TOML: {0}")]
    TomlDecode(#[from] toml::de::Error),
    #[error("failed to encode config TOML: {0}")]
    TomlEncode(#[from] toml::ser::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_service_config_roundtrip() {
        let cfg = ServiceConfig::default();
        let text = cfg.to_toml_string().unwrap();
        let parsed = ServiceConfig::from_toml_str(&text).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn rejects_invalid_config_fields_and_bounds() {
        let unknown_field = "version = 1\nstop_pct = 80\nstart_pct = 75\ninterval_secs = 15\nlimiter_enabled = true\ndebug_telemetry = false\nextra = 1\n";
        assert!(ServiceConfig::from_toml_str(unknown_field).is_err());

        let bad_gap = ServiceConfig {
            start_pct: 79,
            stop_pct: 80,
            ..ServiceConfig::default()
        };
        assert!(bad_gap.validate().is_err());

        let bad_interval = ServiceConfig {
            interval_secs: 2,
            ..ServiceConfig::default()
        };
        assert!(bad_interval.validate().is_err());
    }
}
