//! Non-blocking background IPC worker thread polling `\\.\pipe\VictusChargeCap`.

use crate::platform::{UiWindowHandle, WM_TRAY_UPDATE};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use victus_charge_cap_core::{IpcRequest, IpcResponse, ServiceStatusSnapshot};
use victus_charge_cap_firmware::send_ipc_request;

const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Commands dispatched from the Win32 tray UI thread to the IPC worker.
#[derive(Clone, Debug)]
pub enum TrayCommand {
    SetLimits { stop_pct: u8, start_pct: u8 },
    SetBypass { enabled: bool },
    SetLimiterEnabled { enabled: bool },
    Shutdown,
}

/// Snapshot update delivered from the IPC worker to the Win32 tray UI thread.
#[derive(Clone, Debug)]
pub struct TrayStateUpdate {
    pub snapshot: Option<ServiceStatusSnapshot>,
}

/// Shared communication channels between UI and background IPC worker.
#[derive(Clone)]
pub struct WorkerBridge {
    cmd_queue: Arc<(Mutex<VecDeque<TrayCommand>>, Condvar)>,
    updates: Arc<Mutex<VecDeque<TrayStateUpdate>>>,
    ui_hwnd: UiWindowHandle,
}

impl WorkerBridge {
    pub fn new(ui_hwnd: UiWindowHandle) -> Self {
        Self {
            cmd_queue: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
            updates: Arc::new(Mutex::new(VecDeque::new())),
            ui_hwnd,
        }
    }

    /// Sends a command without blocking the Win32 UI thread.
    pub fn send_command(&self, cmd: TrayCommand) {
        let mut guard = self.cmd_queue.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_back(cmd);
        self.cmd_queue.1.notify_one();
    }

    /// Drains all pending state updates (returns the latest snapshot state if any).
    pub fn drain_latest_update(&self) -> Option<TrayStateUpdate> {
        let mut guard = self.updates.lock().unwrap_or_else(|e| e.into_inner());
        let mut latest = None;
        while let Some(item) = guard.pop_front() {
            latest = Some(item);
        }
        latest
    }

    fn push_update(&self, update: TrayStateUpdate) {
        {
            let mut guard = self.updates.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_back(update);
        }
        self.ui_hwnd.post(WM_TRAY_UPDATE);
    }

    fn wait_commands(&self, timeout: Duration) -> Vec<TrayCommand> {
        let mut guard = self.cmd_queue.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            guard = self
                .cmd_queue
                .1
                .wait_timeout_while(guard, timeout, |q| q.is_empty())
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        guard.drain(..).collect()
    }
}

/// Spawns the background IPC polling & command thread.
pub fn spawn_worker(bridge: WorkerBridge) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("tray-ipc-worker".into())
        .spawn(move || {
            // Immediate initial fetch on startup.
            bridge.push_update(TrayStateUpdate {
                snapshot: fetch_status(),
            });

            loop {
                let cmds = bridge.wait_commands(POLL_INTERVAL);
                if cmds.is_empty() {
                    bridge.push_update(TrayStateUpdate {
                        snapshot: fetch_status(),
                    });
                    continue;
                }

                let mut should_exit = false;
                let mut refreshed_via_mutation = false;

                for cmd in cmds {
                    match cmd {
                        TrayCommand::Shutdown => {
                            should_exit = true;
                        }
                        TrayCommand::SetLimits {
                            stop_pct,
                            start_pct,
                        } => {
                            if let Some(snap) = execute_ipc(IpcRequest::SetLimits {
                                stop_pct,
                                start_pct,
                            }) {
                                bridge.push_update(TrayStateUpdate {
                                    snapshot: Some(snap),
                                });
                                refreshed_via_mutation = true;
                            }
                        }
                        TrayCommand::SetBypass { enabled } => {
                            if let Some(snap) = execute_ipc(IpcRequest::SetBypass { enabled }) {
                                bridge.push_update(TrayStateUpdate {
                                    snapshot: Some(snap),
                                });
                                refreshed_via_mutation = true;
                            }
                        }
                        TrayCommand::SetLimiterEnabled { enabled } => {
                            if let Some(snap) =
                                execute_ipc(IpcRequest::SetLimiterEnabled { enabled })
                            {
                                bridge.push_update(TrayStateUpdate {
                                    snapshot: Some(snap),
                                });
                                refreshed_via_mutation = true;
                            }
                        }
                    }
                }

                if should_exit {
                    break;
                }
                if !refreshed_via_mutation {
                    bridge.push_update(TrayStateUpdate {
                        snapshot: fetch_status(),
                    });
                }
            }
        })
        .expect("spawn tray-ipc-worker")
}

fn fetch_status() -> Option<ServiceStatusSnapshot> {
    execute_ipc(IpcRequest::GetStatus {})
}

fn execute_ipc(req: IpcRequest) -> Option<ServiceStatusSnapshot> {
    match send_ipc_request(&req) {
        Ok(IpcResponse::Status(snap)) | Ok(IpcResponse::Ok { status: snap, .. }) => Some(snap),
        Ok(IpcResponse::Error { .. }) => fetch_status_fallback(&req),
        Err(_) => None,
    }
}

fn fetch_status_fallback(original: &IpcRequest) -> Option<ServiceStatusSnapshot> {
    if matches!(original, IpcRequest::GetStatus {}) {
        return None;
    }
    match send_ipc_request(&IpcRequest::GetStatus {}) {
        Ok(IpcResponse::Status(snap)) | Ok(IpcResponse::Ok { status: snap, .. }) => Some(snap),
        _ => None,
    }
}
