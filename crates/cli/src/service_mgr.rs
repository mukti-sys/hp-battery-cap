//! Elevated Windows Service installation, removal, and SCM lifecycle management.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use victus_charge_cap_core::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME};
use victus_charge_cap_firmware::{DATA_DIR_SDDL, apply_protected_dacl};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl,
    ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
    ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const SERVICE_EXE_NAME: &str = "victus-cap-service.exe";
const CLI_EXE_NAME: &str = "victus-cap.exe";
const TRAY_EXE_NAME: &str = "victus-cap-tray.exe";
const STATE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Installs or upgrades `VictusChargeCap` under `%ProgramFiles%`, locks `%ProgramData%` ACLs, and starts it.
pub fn cmd_install(source_dir: Option<PathBuf>) -> ExitCode {
    match install_impl(source_dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Service install failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Stops and removes `VictusChargeCap` from SCM, preserving `%ProgramData%` unless `purge` is true.
pub fn cmd_uninstall(purge: bool) -> ExitCode {
    match uninstall_impl(purge) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Service uninstall failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Starts the installed `VictusChargeCap` service via SCM.
pub fn cmd_start() -> ExitCode {
    match start_impl() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Service start failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Stops the running `VictusChargeCap` service via SCM (triggering clean `Auto` restore).
pub fn cmd_stop() -> ExitCode {
    match stop_impl() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Service stop failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Queries SCM status of `VictusChargeCap` (non-elevated or elevated).
pub fn cmd_scm_status() -> ExitCode {
    match scm_status_impl() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Service status query failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn program_files_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("VictusChargeCap")
}

fn program_data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("VictusChargeCap")
}

fn install_impl(source_dir: Option<PathBuf>) -> Result<(), String> {
    let src_dir = match source_dir {
        Some(dir) => dir,
        None => std::env::current_exe()
            .map_err(|e| format!("cannot locate current executable: {e}"))?
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "cannot determine executable parent directory".to_string())?,
    };

    let src_service = src_dir.join(SERVICE_EXE_NAME);
    let src_cli = src_dir.join(CLI_EXE_NAME);
    if !src_service.is_file() {
        return Err(format!(
            "missing `{}` in `{}` (run `cargo build --workspace` first or pass `--source-dir`)",
            SERVICE_EXE_NAME,
            src_dir.display()
        ));
    }
    if !src_cli.is_file() {
        return Err(format!(
            "missing `{}` in `{}`",
            CLI_EXE_NAME,
            src_dir.display()
        ));
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(format_scm_error)?;

    // Stop an already-installed service first so Program Files binaries are unlocked for copy.
    let existing = manager
        .open_service(SERVICE_NAME, ServiceAccess::ALL_ACCESS)
        .ok();
    if let Some(ref svc) = existing {
        stop_and_wait(svc)?;
    }

    let install_dir = program_files_dir();
    fs::create_dir_all(&install_dir)
        .map_err(|e| format!("failed creating {}: {e}", install_dir.display()))?;
    let dst_service = install_dir.join(SERVICE_EXE_NAME);
    let dst_cli = install_dir.join(CLI_EXE_NAME);
    fs::copy(&src_service, &dst_service).map_err(|e| {
        format!(
            "failed copying {} -> {}: {e}",
            src_service.display(),
            dst_service.display()
        )
    })?;
    if src_cli != dst_cli {
        fs::copy(&src_cli, &dst_cli).map_err(|e| {
            format!(
                "failed copying {} -> {}: {e}",
                src_cli.display(),
                dst_cli.display()
            )
        })?;
    }
    let src_tray = src_dir.join(TRAY_EXE_NAME);
    let dst_tray = install_dir.join(TRAY_EXE_NAME);
    let tray_installed = if src_tray.is_file() {
        fs::copy(&src_tray, &dst_tray).map_err(|e| {
            format!(
                "failed copying {} -> {} ({e}; close any running tray icon first and retry)",
                src_tray.display(),
                dst_tray.display()
            )
        })?;
        true
    } else {
        false
    };

    // Prepare & lock %ProgramData%\VictusChargeCap (and logs\) with protected DACL.
    let data_dir = program_data_dir();
    let logs_dir = data_dir.join("logs");
    fs::create_dir_all(&logs_dir)
        .map_err(|e| format!("failed creating {}: {e}", logs_dir.display()))?;
    apply_protected_dacl(&data_dir, DATA_DIR_SDDL).map_err(|e| e.to_string())?;
    apply_protected_dacl(&logs_dir, DATA_DIR_SDDL).map_err(|e| e.to_string())?;
    let cfg_file = data_dir.join("config.toml");
    if cfg_file.exists() {
        apply_protected_dacl(&cfg_file, DATA_DIR_SDDL).map_err(|e| e.to_string())?;
    }

    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: dst_service.clone(),
        launch_arguments: Vec::new(),
        dependencies: Vec::new(),
        account_name: None,
        account_password: None,
    };

    let service = match existing {
        Some(svc) => {
            svc.change_config(&info).map_err(format_scm_error)?;
            svc
        }
        None => manager
            .create_service(&info, ServiceAccess::ALL_ACCESS)
            .map_err(format_scm_error)?,
    };

    service
        .set_description(SERVICE_DESCRIPTION)
        .map_err(format_scm_error)?;
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(5),
                },
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(15),
                },
            ]),
        })
        .map_err(format_scm_error)?;

    service
        .start(&Vec::<OsString>::new())
        .map_err(format_scm_error)?;
    wait_for_state(&service, ServiceState::Running)?;

    println!("Installed service : {SERVICE_NAME} ({SERVICE_DISPLAY_NAME})");
    println!("Service binary    : {}", dst_service.display());
    println!("CLI binary        : {}", dst_cli.display());
    if tray_installed {
        println!("Tray binary       : {}", dst_tray.display());
    }
    println!("Data directory    : {} (DACL locked)", data_dir.display());
    println!("Service state     : Running (LocalSystem, AutoStart)");
    Ok(())
}

fn uninstall_impl(purge: bool) -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(format_scm_error)?;

    if let Ok(svc) = manager.open_service(
        SERVICE_NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        stop_and_wait(&svc)?;
        svc.delete().map_err(format_scm_error)?;
        println!("Removed service `{SERVICE_NAME}` from SCM.");
    } else {
        println!("Service `{SERVICE_NAME}` is not registered in SCM.");
    }

    let install_dir = program_files_dir();
    if install_dir.exists() {
        match fs::remove_dir_all(&install_dir) {
            Ok(()) => println!("Removed {}", install_dir.display()),
            Err(err) => println!(
                "Note: could not fully remove {} ({err}); delete manually if needed.",
                install_dir.display()
            ),
        }
    }

    let data_dir = program_data_dir();
    if purge {
        if data_dir.exists() {
            fs::remove_dir_all(&data_dir)
                .map_err(|e| format!("failed purging {}: {e}", data_dir.display()))?;
            println!("Purged {}", data_dir.display());
        }
    } else if data_dir.exists() {
        println!(
            "Preserved config & logs in {} (pass `--purge` to delete).",
            data_dir.display()
        );
    }

    Ok(())
}

fn start_impl() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(format_scm_error)?;
    let svc = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::START,
        )
        .map_err(format_scm_error)?;

    let status = svc.query_status().map_err(format_scm_error)?;
    if status.current_state == ServiceState::Running {
        println!("Service `{SERVICE_NAME}` is already Running.");
        return Ok(());
    }

    svc.start(&Vec::<OsString>::new())
        .map_err(format_scm_error)?;
    wait_for_state(&svc, ServiceState::Running)?;
    println!("Service `{SERVICE_NAME}` is Running.");
    Ok(())
}

fn stop_impl() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(format_scm_error)?;
    let svc = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP,
        )
        .map_err(format_scm_error)?;
    stop_and_wait(&svc)?;
    println!("Service `{SERVICE_NAME}` is Stopped (Auto charge mode restored).");
    Ok(())
}

fn scm_status_impl() -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(format_scm_error)?;
    let svc = manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        .map_err(format_scm_error)?;
    let st = svc.query_status().map_err(format_scm_error)?;
    println!("Service : {SERVICE_NAME}");
    println!("State   : {:?}", st.current_state);
    if let Some(pid) = st.process_id {
        println!("PID     : {pid}");
    }
    Ok(())
}

fn stop_and_wait(service: &Service) -> Result<(), String> {
    let st = service.query_status().map_err(format_scm_error)?;
    if st.current_state == ServiceState::Stopped {
        return Ok(());
    }
    if st.current_state != ServiceState::StopPending {
        let _ = service.stop();
    }
    wait_for_state(service, ServiceState::Stopped)
}

fn wait_for_state(service: &Service, target: ServiceState) -> Result<(), String> {
    let deadline = Instant::now() + STATE_WAIT_TIMEOUT;
    loop {
        let st = service.query_status().map_err(format_scm_error)?;
        if st.current_state == target {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for service state {target:?} (current: {:?})",
                st.current_state
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn format_scm_error(err: windows_service::Error) -> String {
    if let windows_service::Error::Winapi(ref io_err) = err
        && io_err.raw_os_error() == Some(5)
    {
        return "Access denied — run from an elevated Administrator terminal".to_string();
    }
    err.to_string()
}
