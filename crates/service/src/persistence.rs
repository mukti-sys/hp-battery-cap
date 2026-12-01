//! Atomic `%ProgramData%\VictusChargeCap\config.toml` persistence and rotating service log.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use victus_charge_cap_core::ServiceConfig;
use victus_charge_cap_firmware::{atomic_write_file, utc_timestamp_now};

const SERVICE_LOG_MAX_BYTES: u64 = 1024 * 1024;
const SERVICE_LOG_MAX_ROTATED: usize = 2;

/// Returns `%ProgramData%\VictusChargeCap` (falling back to `C:\ProgramData\VictusChargeCap`).
pub fn program_data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("VictusChargeCap")
}

pub fn config_path() -> PathBuf {
    program_data_dir().join("config.toml")
}

pub fn logs_dir() -> PathBuf {
    program_data_dir().join("logs")
}

/// Loads `%ProgramData%\VictusChargeCap\config.toml` or initializes defaults if missing/corrupt.
///
/// Never panics on missing or malformed config files.
pub fn load_or_init_config(path: &Path) -> (ServiceConfig, Option<String>) {
    match fs::read_to_string(path) {
        Ok(contents) => match ServiceConfig::from_toml_str(&contents) {
            Ok(cfg) => (cfg, None),
            Err(err) => (
                ServiceConfig::default(),
                Some(format!(
                    "Invalid config at {} ({err}); using safe defaults",
                    path.display()
                )),
            ),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let defaults = ServiceConfig::default();
            let warning = save_config(path, &defaults).err().map(|e| {
                format!(
                    "Could not write default config to {} ({e}); continuing with in-memory defaults",
                    path.display()
                )
            });
            (defaults, warning)
        }
        Err(err) => (
            ServiceConfig::default(),
            Some(format!(
                "Failed reading {} ({err}); using safe defaults",
                path.display()
            )),
        ),
    }
}

/// Atomically persists `cfg` to `path`.
pub fn save_config(path: &Path, cfg: &ServiceConfig) -> Result<(), String> {
    let toml_text = cfg.to_toml_string().map_err(|e| e.to_string())?;
    atomic_write_file(path, toml_text.as_bytes()).map_err(|e| e.to_string())
}

/// Size-capped rotating text log (`service.log`, `service.1.log`, `service.2.log`).
pub struct ServiceLog {
    dir: PathBuf,
    active_path: PathBuf,
}

impl ServiceLog {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            active_path: dir.join("service.log"),
        })
    }

    pub fn info(&self, msg: &str) {
        let _ = self.write_line("INFO", msg);
    }

    pub fn warn(&self, msg: &str) {
        let _ = self.write_line("WARN", msg);
    }

    pub fn error(&self, msg: &str) {
        let _ = self.write_line("ERROR", msg);
    }

    fn write_line(&self, level: &str, msg: &str) -> io::Result<()> {
        let current_len = fs::metadata(&self.active_path)
            .map(|m| m.len())
            .unwrap_or(0);
        if current_len >= SERVICE_LOG_MAX_BYTES {
            self.rotate()?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.active_path)?;
        writeln!(file, "{} [{level}] {msg}", utc_timestamp_now())?;
        file.flush()
    }

    fn rotate(&self) -> io::Result<()> {
        let oldest = self
            .dir
            .join(format!("service.{SERVICE_LOG_MAX_ROTATED}.log"));
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }
        for idx in (1..SERVICE_LOG_MAX_ROTATED).rev() {
            let src = self.dir.join(format!("service.{idx}.log"));
            if src.exists() {
                let dst = self.dir.join(format!("service.{}.log", idx + 1));
                let _ = fs::rename(&src, &dst);
            }
        }
        if self.active_path.exists() {
            fs::rename(&self.active_path, self.dir.join("service.1.log"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn corrupt_config_falls_back_to_defaults_safely() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("victus_cap_svc_{nanos}"));
        let path = dir.join("config.toml");

        let (cfg1, warn1) = load_or_init_config(&path);
        assert!(warn1.is_none());
        assert_eq!(cfg1, ServiceConfig::default());
        assert!(path.exists());

        File::create(&path)
            .unwrap()
            .write_all(b"stop_pct = 999\ngarbage")
            .unwrap();
        let (cfg2, warn2) = load_or_init_config(&path);
        assert!(warn2.is_some());
        assert_eq!(cfg2, ServiceConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }
}
