//! CLI frontend (`victus-cap`) — diagnostics, service management, foreground loop, and IPC control.

mod runner;
mod service_mgr;

use clap::{Parser, Subcommand, ValueEnum};
use runner::{RunOptions, print_wmi_failure, run_foreground_loop};
use service_mgr::{cmd_install, cmd_scm_status, cmd_start, cmd_stop, cmd_uninstall};
use std::path::PathBuf;
use std::process::ExitCode;
use victus_charge_cap_core::{
    DesiredChargeMode, IpcRequest, IpcResponse, ServiceStatusSnapshot, ThresholdConfig, phase_label,
};
use victus_charge_cap_firmware::{
    ReadOnlyDiagnostics, run_read_only_diagnostics, send_ipc_request, set_charge_mode,
};

#[derive(Parser)]
#[command(
    name = "victus-cap",
    version,
    about = "HP Victus battery charge limiter"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliMode {
    Auto,
    Inhibit,
}

#[derive(Clone, Copy, ValueEnum)]
enum ToggleState {
    On,
    Off,
}

#[derive(Subcommand)]
enum ServiceCommands {
    /// Install or upgrade the `VictusChargeCap` LocalSystem service and start it (Admin).
    Install {
        /// Directory containing `victus-cap-service.exe` and `victus-cap.exe`.
        #[arg(long)]
        source_dir: Option<PathBuf>,
    },
    /// Stop and remove the `VictusChargeCap` service (Admin).
    Uninstall {
        /// Also delete `%ProgramData%\VictusChargeCap` config and logs.
        #[arg(long)]
        purge: bool,
    },
    /// Start the installed `VictusChargeCap` service (Admin).
    Start,
    /// Stop the running `VictusChargeCap` service and restore Auto charging (Admin).
    Stop,
    /// Show SCM state for `VictusChargeCap`.
    Status,
}

#[derive(Subcommand)]
enum Commands {
    /// Run strictly read-only hardware, battery, and HP WMI diagnostics (Admin).
    Diagnose {
        /// Output machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Manually switch firmware charging mode (`auto` or `inhibit`) (Admin).
    Set {
        #[arg(value_enum)]
        mode: CliMode,
        /// Required safety confirmation when setting `inhibit`.
        #[arg(long)]
        confirm: bool,
    },
    /// Run the foreground hysteresis charge-limiting control loop (Admin).
    Run {
        /// Stop charging at or above this battery percentage.
        #[arg(long, default_value_t = 80)]
        stop: u8,
        /// Resume charging at or below this battery percentage.
        #[arg(long, default_value_t = 75)]
        start: u8,
        /// Poll interval in seconds (5..=300).
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(5..=300))]
        interval: u64,
        /// Run the state machine and CSV logging without calling hpqBIOSInt0 writes.
        #[arg(long)]
        dry_run: bool,
        /// Log a CSV row on every poll tick instead of transitions + 60s heartbeat.
        #[arg(long)]
        debug_telemetry: bool,
        /// Directory for rotating CSV telemetry logs.
        #[arg(long, default_value = "logs")]
        log_dir: PathBuf,
    },
    /// Install, remove, start, stop, or query the `VictusChargeCap` Windows service.
    Service {
        #[command(subcommand)]
        action: ServiceCommands,
    },
    /// Query live service status over Named Pipe IPC (no Admin required).
    Status {
        /// Output machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Update stop/start charge limits on the running service via IPC (no Admin required).
    Limits {
        #[arg(long)]
        stop: u8,
        #[arg(long)]
        start: u8,
    },
    /// Toggle temporary full-charge bypass (100% once) via IPC (no Admin required).
    Bypass {
        #[arg(value_enum)]
        state: ToggleState,
    },
    /// Pause charge limiting via IPC and restore Auto charging immediately (no Admin required).
    Pause,
    /// Resume charge limiting via IPC (no Admin required).
    Resume,
    /// Toggle per-tick debug telemetry CSV logging on the running service via IPC (no Admin required).
    Debug {
        #[arg(value_enum)]
        state: ToggleState,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::Diagnose { json } => run_diagnose(json),
        Commands::Set { mode, confirm } => run_set(mode, confirm),
        Commands::Run {
            stop,
            start,
            interval,
            dry_run,
            debug_telemetry,
            log_dir,
        } => run_foreground_loop(RunOptions {
            stop_pct: stop,
            start_pct: start,
            interval_secs: interval,
            dry_run,
            debug_telemetry,
            log_dir,
        }),
        Commands::Service { action } => match action {
            ServiceCommands::Install { source_dir } => cmd_install(source_dir),
            ServiceCommands::Uninstall { purge } => cmd_uninstall(purge),
            ServiceCommands::Start => cmd_start(),
            ServiceCommands::Stop => cmd_stop(),
            ServiceCommands::Status => cmd_scm_status(),
        },
        Commands::Status { json } => run_ipc_status(json),
        Commands::Limits { stop, start } => {
            if let Err(err) = ThresholdConfig::new(start, stop) {
                eprintln!("Invalid threshold limits: {err}");
                return ExitCode::FAILURE;
            }
            run_ipc_mutation(IpcRequest::SetLimits {
                stop_pct: stop,
                start_pct: start,
            })
        }
        Commands::Bypass { state } => run_ipc_mutation(IpcRequest::SetBypass {
            enabled: matches!(state, ToggleState::On),
        }),
        Commands::Pause => run_ipc_mutation(IpcRequest::SetLimiterEnabled { enabled: false }),
        Commands::Resume => run_ipc_mutation(IpcRequest::SetLimiterEnabled { enabled: true }),
        Commands::Debug { state } => run_ipc_mutation(IpcRequest::SetDebugTelemetry {
            enabled: matches!(state, ToggleState::On),
        }),
    }
}

fn run_ipc_status(json: bool) -> ExitCode {
    match send_ipc_request(&IpcRequest::GetStatus {}) {
        Ok(IpcResponse::Status(snapshot))
        | Ok(IpcResponse::Ok {
            status: snapshot, ..
        }) => {
            if json {
                match serde_json::to_string_pretty(&snapshot) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("Failed serializing status JSON: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print_service_snapshot(&snapshot);
            }
            ExitCode::SUCCESS
        }
        Ok(IpcResponse::Error { code, message }) => {
            eprintln!("Service error ({code}): {message}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn run_ipc_mutation(req: IpcRequest) -> ExitCode {
    match send_ipc_request(&req) {
        Ok(IpcResponse::Ok { message, status }) => {
            println!("OK: {message}");
            print_service_snapshot(&status);
            ExitCode::SUCCESS
        }
        Ok(IpcResponse::Status(status)) => {
            print_service_snapshot(&status);
            ExitCode::SUCCESS
        }
        Ok(IpcResponse::Error { code, message }) => {
            eprintln!("Service rejected request ({code}): {message}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn print_service_snapshot(s: &ServiceStatusSnapshot) {
    println!("=== VICTUS CHARGE CAP SERVICE ===");
    println!(
        "Version / Uptime : v{} ({}s)",
        s.service_version, s.uptime_secs
    );
    println!(
        "Limiter / Bypass : enabled={}, bypass_until_full={}",
        s.limiter_enabled, s.bypass_until_full
    );
    println!(
        "Thresholds       : stop={}%, start={}% (interval={}s, debug={})",
        s.config.stop_pct, s.config.start_pct, s.config.interval_secs, s.config.debug_telemetry
    );
    println!("Phase            : {}", phase_label(s.phase));
    println!("Firmware Mode    : {}", s.firmware_state);
    println!(
        "Battery          : {}% (AC={}, charging={}, mWh={}/{}, rate={}mW, volt={}mV)",
        s.telemetry.soc_pct,
        s.telemetry.ac_online,
        s.telemetry.charging,
        opt_u32(s.telemetry.remaining_mwh),
        opt_u32(s.telemetry.full_charged_mwh),
        opt_u32(s.telemetry.charge_rate_mw),
        opt_u32(s.telemetry.voltage_mv),
    );
    println!(
        "Last Write / Err : last_write={}, drifts={}, write_errors={}",
        s.last_write_utc.as_deref().unwrap_or("none"),
        s.drift_count,
        s.consecutive_errors
    );
    if let Some(reason) = s.fault_reason {
        println!("FAULT REASON     : {reason:?}");
    }
}

fn run_set(mode: CliMode, confirm: bool) -> ExitCode {
    let desired = match mode {
        CliMode::Auto => DesiredChargeMode::Auto,
        CliMode::Inhibit => {
            if !confirm {
                eprintln!(
                    "Safety confirmation required: re-run with `victus-cap set inhibit --confirm`."
                );
                eprintln!(
                    "(Note: `victus-cap set auto` always restores normal charging immediately.)"
                );
                return ExitCode::FAILURE;
            }
            DesiredChargeMode::Inhibit
        }
    };

    match set_charge_mode(desired) {
        Ok(res) => {
            println!("Mode set       : {:?}", res.requested_mode);
            println!("Payload        : {}", res.payload_hex);
            println!(
                "OuterReturnVal : {}",
                res.outer_return_value
                    .map_or_else(|| "unavailable".to_string(), |v| v.to_string())
            );
            println!(
                "rwReturnCode   : {} ({})",
                res.rw_return_code, res.rw_return_desc
            );
            println!(
                "OutSign        : {} ({})",
                res.out_sign_hex, res.out_sign_ascii
            );
            println!("Readback state : {}", res.readback.state);
            if res.transitioned_to_battery {
                println!(
                    "Note           : AC appears disconnected (discharging); mode check accepted."
                );
            }
            if desired == DesiredChargeMode::Inhibit {
                println!("Reminder       : run `victus-cap set auto` to restore normal charging.");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            print_wmi_failure(&err);
            ExitCode::FAILURE
        }
    }
}

fn run_diagnose(json: bool) -> ExitCode {
    match run_read_only_diagnostics() {
        Ok(report) => {
            if json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("Failed to serialize diagnostics JSON: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print_human_report(&report);
            }
            if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            if json {
                let err_json = serde_json::json!({
                    "error": err.to_string(),
                    "access_denied": err.is_access_denied(),
                    "passed": false,
                });
                eprintln!(
                    "{}",
                    serde_json::to_string_pretty(&err_json).unwrap_or_else(|_| err.to_string())
                );
            } else {
                print_wmi_failure(&err);
            }
            ExitCode::FAILURE
        }
    }
}

fn print_human_report(r: &ReadOnlyDiagnostics) {
    println!("=== SYSTEM IDENTITY ===");
    println!("Manufacturer : {}", opt_str(&r.system.manufacturer));
    println!("Model        : {}", opt_str(&r.system.model));
    println!(
        "Baseboard    : {} ({})",
        opt_str(&r.system.baseboard_product),
        opt_str(&r.system.baseboard_version)
    );
    println!(
        "BIOS         : {} {} ({})",
        opt_str(&r.system.bios_vendor),
        opt_str(&r.system.bios_version),
        opt_str(&r.system.bios_release_date)
    );

    println!("\n=== HP WMI MAILBOX (hpqBIntM Cmd=1, Type=0x2B, READ-ONLY) ===");
    println!("InstanceName       : {}", opt_str(&r.hp_wmi.instance_name));
    println!("ObjectPath         : {}", r.hp_wmi.object_path);
    println!("PayloadSizeUsed    : {}", r.hp_wmi.payload_size_used);
    println!(
        "OuterReturnValue   : {}",
        r.hp_wmi
            .outer_return_value
            .map_or_else(|| "unavailable".to_string(), |v| v.to_string())
    );
    println!(
        "rwReturnCode       : {} ({})",
        r.hp_wmi.rw_return_code, r.hp_wmi.rw_return_desc
    );
    println!(
        "OutSign            : {} ({})",
        r.hp_wmi.out_sign_hex, r.hp_wmi.out_sign_ascii
    );
    println!("OutData            : {}", r.hp_wmi.out_data_hex);
    println!("DecodedMode        : {}", r.hp_wmi.state);

    println!("\n=== BATTERY TELEMETRY ===");
    let t = &r.battery.telemetry;
    println!(
        "SoC (computed)     : {}% (Win32_Battery: {}%)",
        t.soc_pct,
        t.windows_soc_pct
            .map_or_else(|| "?".to_string(), |v| v.to_string())
    );
    println!("PowerOnline        : {}", t.ac_online);
    println!("Charging           : {}", t.charging);
    println!("Discharging        : {}", t.discharging);
    println!("Remaining_mWh      : {}", opt_u32(t.remaining_mwh));
    println!("FullCharged_mWh    : {}", opt_u32(t.full_charged_mwh));
    println!("Voltage_mV         : {}", opt_u32(t.voltage_mv));
    println!(
        "ChargeRate_mW      : {}",
        format_rate(t.charge_rate_mw, r.battery.raw_charge_rate_u32)
    );
    println!(
        "DischargeRate_mW   : {}",
        format_rate(t.discharge_rate_mw, r.battery.raw_discharge_rate_u32)
    );
    println!("CycleCount         : {}", opt_u32(t.cycle_count));
    println!(
        "Win32_BatteryStatus: {}",
        opt_u32(r.battery.win32_battery_status)
    );
    println!(
        "Win32_DesignVolt_mV: {}",
        opt_u32(r.battery.win32_design_voltage_mv)
    );
    println!("BatteryTemperature : {}", r.battery.temperature_status);
    println!("BatteryStaticData  : {}", r.battery.static_data_status);

    println!();
    if r.passed {
        println!("READ-ONLY DIAGNOSTICS: PASS");
    } else {
        println!("READ-ONLY DIAGNOSTICS: FAIL");
    }
}

fn opt_str(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("unavailable")
}

fn opt_u32(v: Option<u32>) -> String {
    v.map_or_else(|| "unavailable".to_string(), |n| n.to_string())
}

fn format_rate(norm: Option<u32>, raw: Option<u32>) -> String {
    match (norm, raw) {
        (Some(mw), _) => mw.to_string(),
        (None, Some(r)) => format!("unknown (raw 0x{r:08X})"),
        (None, None) => "unavailable".to_string(),
    }
}
