//! Rotating, line-flushed 15-column CSV telemetry writer.

use crate::model::{
    Action, BatteryTelemetry, ControllerPhase, DesiredChargeMode, FirmwareChargeState,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_MAX_ROTATED: usize = 3;
pub const CSV_HEADER: &str = "timestamp_utc,event,ac_online,soc_pct,windows_soc_pct,remaining_mwh,full_charged_mwh,voltage_mv,charge_rate_mw,discharge_rate_mw,fw_readback,phase,desired_mode,action,rw_return_code";

/// Single telemetry CSV row matching Neon's 15-column specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryCsvRow {
    pub timestamp_utc: String,
    pub event: &'static str,
    pub ac_online: Option<bool>,
    pub soc_pct: Option<u8>,
    pub windows_soc_pct: Option<u8>,
    pub remaining_mwh: Option<u32>,
    pub full_charged_mwh: Option<u32>,
    pub voltage_mv: Option<u32>,
    pub charge_rate_mw: Option<u32>,
    pub discharge_rate_mw: Option<u32>,
    pub fw_readback: Option<FirmwareChargeState>,
    pub phase: ControllerPhase,
    pub desired_mode: Option<DesiredChargeMode>,
    pub action: Action,
    pub rw_return_code: Option<u32>,
}

impl TelemetryCsvRow {
    /// Builds a CSV row from optional battery telemetry and controller state.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        timestamp_utc: String,
        event: &'static str,
        telemetry: Option<&BatteryTelemetry>,
        fw_readback: Option<FirmwareChargeState>,
        phase: ControllerPhase,
        desired_mode: Option<DesiredChargeMode>,
        action: Action,
        rw_return_code: Option<u32>,
    ) -> Self {
        Self {
            timestamp_utc,
            event,
            ac_online: telemetry.map(|t| t.ac_online),
            soc_pct: telemetry.map(|t| t.soc_pct),
            windows_soc_pct: telemetry.and_then(|t| t.windows_soc_pct),
            remaining_mwh: telemetry.and_then(|t| t.remaining_mwh),
            full_charged_mwh: telemetry.and_then(|t| t.full_charged_mwh),
            voltage_mv: telemetry.and_then(|t| t.voltage_mv),
            charge_rate_mw: telemetry.and_then(|t| t.charge_rate_mw),
            discharge_rate_mw: telemetry.and_then(|t| t.discharge_rate_mw),
            fw_readback,
            phase,
            desired_mode,
            action,
            rw_return_code,
        }
    }

    /// Formats the 15 columns as a single CSV line (without trailing newline).
    pub fn format_line(&self) -> String {
        let fields = [
            csv_escape(&self.timestamp_utc),
            csv_escape(self.event),
            opt_bool(self.ac_online),
            opt_display(self.soc_pct),
            opt_display(self.windows_soc_pct),
            opt_display(self.remaining_mwh),
            opt_display(self.full_charged_mwh),
            opt_display(self.voltage_mv),
            opt_display(self.charge_rate_mw),
            opt_display(self.discharge_rate_mw),
            self.fw_readback
                .map(|s| csv_escape(&s.to_string()))
                .unwrap_or_default(),
            phase_label(self.phase).to_string(),
            self.desired_mode.map(mode_label).unwrap_or("").to_string(),
            action_label(self.action).to_string(),
            opt_display(self.rw_return_code),
        ];
        fields.join(",")
    }
}

/// Size-capped rotating CSV telemetry logger that flushes after every row.
pub struct CsvTelemetryLogger {
    dir: PathBuf,
    active_path: PathBuf,
    writer: BufWriter<File>,
    current_bytes: u64,
    max_bytes: u64,
    max_rotated: usize,
}

impl CsvTelemetryLogger {
    /// Opens or creates `<dir>/telemetry.csv` using default limits (2 MiB x 3 rotated backups).
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::with_limits(dir, DEFAULT_MAX_BYTES, DEFAULT_MAX_ROTATED)
    }

    /// Opens or creates `<dir>/telemetry.csv` with explicit rotation limits.
    pub fn with_limits(dir: &Path, max_bytes: u64, max_rotated: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let active_path = dir.join("telemetry.csv");
        let (writer, current_bytes) = open_with_header(&active_path)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            active_path,
            writer,
            current_bytes,
            max_bytes,
            max_rotated,
        })
    }

    pub fn active_path(&self) -> &Path {
        &self.active_path
    }

    /// Appends one row and flushes immediately to disk.
    pub fn log_row(&mut self, row: &TelemetryCsvRow) -> io::Result<()> {
        let line = row.format_line();
        let line_bytes = (line.len() + 1) as u64;
        if self.current_bytes >= self.max_bytes {
            self.rotate()?;
        }
        writeln!(self.writer, "{line}")?;
        self.writer.flush()?;
        self.current_bytes += line_bytes;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        if self.max_rotated > 0 {
            let oldest = rotated_path(&self.dir, self.max_rotated);
            if oldest.exists() {
                fs::remove_file(&oldest)?;
            }
            for idx in (1..self.max_rotated).rev() {
                let src = rotated_path(&self.dir, idx);
                if src.exists() {
                    let dst = rotated_path(&self.dir, idx + 1);
                    fs::rename(&src, &dst)?;
                }
            }
            if self.active_path.exists() {
                fs::rename(&self.active_path, rotated_path(&self.dir, 1))?;
            }
        } else if self.active_path.exists() {
            fs::remove_file(&self.active_path)?;
        }

        let (writer, current_bytes) = open_with_header(&self.active_path)?;
        self.writer = writer;
        self.current_bytes = current_bytes;
        Ok(())
    }
}

fn open_with_header(path: &Path) -> io::Result<(BufWriter<File>, u64)> {
    let existing_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut writer = BufWriter::new(file);
    let mut current_bytes = existing_len;
    if existing_len == 0 {
        writeln!(writer, "{CSV_HEADER}")?;
        writer.flush()?;
        current_bytes = (CSV_HEADER.len() + 1) as u64;
    }
    Ok((writer, current_bytes))
}

fn rotated_path(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("telemetry.{index}.csv"))
}

fn opt_bool(v: Option<bool>) -> String {
    v.map_or_else(String::new, |b| b.to_string())
}

fn opt_display<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(String::new, |val| val.to_string())
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub fn phase_label(phase: ControllerPhase) -> &'static str {
    match phase {
        ControllerPhase::IdleOnBattery => "idle_on_battery",
        ControllerPhase::ChargingAuto => "charging_auto",
        ControllerPhase::LimitingInhibit => "limiting_inhibit",
        ControllerPhase::BypassUntilFull => "bypass_until_full",
        ControllerPhase::Paused => "paused",
        ControllerPhase::SafeFault => "safe_fault",
    }
}

pub fn mode_label(mode: DesiredChargeMode) -> &'static str {
    match mode {
        DesiredChargeMode::Auto => "auto",
        DesiredChargeMode::Inhibit => "inhibit",
    }
}

pub fn action_label(action: Action) -> &'static str {
    match action {
        Action::None => "none",
        Action::Write(DesiredChargeMode::Auto) => "write_auto",
        Action::Write(DesiredChargeMode::Inhibit) => "write_inhibit",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("victus_cap_core_{label}_{nanos}"))
    }

    #[test]
    fn csv_header_and_row_formatting() {
        assert_eq!(CSV_HEADER.split(',').count(), 15);
        let row = TelemetryCsvRow::new(
            "2026-11-30T17:30:00Z".into(),
            "tick",
            None,
            Some(FirmwareChargeState::Inhibit),
            ControllerPhase::LimitingInhibit,
            Some(DesiredChargeMode::Inhibit),
            Action::None,
            None,
        );
        let line = row.format_line();
        assert_eq!(
            line,
            "2026-11-30T17:30:00Z,tick,,,,,,,,,inhibit / SBIS (4),limiting_inhibit,inhibit,none,"
        );
        assert_eq!(line.split(',').count(), 15);
    }

    #[test]
    fn csv_rotation_keeps_up_to_max_rotated_files() {
        let dir = unique_temp_dir("csv_rot");
        let _ = fs::remove_dir_all(&dir);

        let mut logger = CsvTelemetryLogger::with_limits(&dir, 220, 2).unwrap();
        let row = TelemetryCsvRow::new(
            "2026-11-30T17:30:00Z".into(),
            "tick",
            None,
            Some(FirmwareChargeState::AutoCharging),
            ControllerPhase::ChargingAuto,
            Some(DesiredChargeMode::Auto),
            Action::None,
            Some(0),
        );

        for _ in 0..8 {
            logger.log_row(&row).unwrap();
        }
        drop(logger);

        assert!(dir.join("telemetry.csv").exists());
        assert!(dir.join("telemetry.1.csv").exists());
        assert!(dir.join("telemetry.2.csv").exists());
        assert!(!dir.join("telemetry.3.csv").exists());

        let active_contents = fs::read_to_string(dir.join("telemetry.csv")).unwrap();
        assert!(active_contents.starts_with(CSV_HEADER));

        let _ = fs::remove_dir_all(&dir);
    }
}
