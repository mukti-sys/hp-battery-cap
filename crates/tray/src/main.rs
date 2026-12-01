//! Gaming-safe, unprivileged Win32 System Tray (`victus-cap-tray.exe`).
//!
//! Runs with zero GPU/VRAM footprint, zero WebView2, and zero UAC prompts,
//! talking exclusively to `\\.\pipe\VictusChargeCap`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icons;
mod platform;
mod ui;
mod worker;

use platform::{
    SingleInstanceGuard, UiWindowHandle, WM_TRAY_MENU, WM_TRAY_QUIT, WM_TRAY_UPDATE,
    cleanup_window, create_message_window, default_wnd_proc, open_logs_folder, run_message_loop,
    timer_msg,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tray_icon::TrayIconBuilder;
use tray_icon::menu::MenuEvent;
use ui::TrayUi;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use worker::{TrayCommand, WorkerBridge, spawn_worker};

const TRAY_GUID: u128 = 0x8E5F_F150_4341_5000_9A21_5649_4354_5553;

struct AppRuntime {
    ui: TrayUi,
    bridge: WorkerBridge,
    menu_events: Arc<Mutex<VecDeque<MenuEvent>>>,
}

thread_local! {
    static APP_RUNTIME: RefCell<Option<AppRuntime>> = const { RefCell::new(None) };
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAY_MENU || msg == WM_TRAY_UPDATE || msg == timer_msg() {
        let mut quit_requested = false;
        let mut open_logs_requested = false;
        APP_RUNTIME.with(|cell| {
            let Ok(mut opt) = cell.try_borrow_mut() else {
                // Re-entrant message during a Win32 modal/menu call; skip safely without panicking.
                return;
            };
            if let Some(rt) = opt.as_mut() {
                let pending: Vec<MenuEvent> = {
                    let mut q = rt.menu_events.lock().unwrap_or_else(|e| e.into_inner());
                    q.drain(..).collect()
                };
                for ev in pending {
                    let outcome = rt.ui.handle_menu_click(&ev.id, &rt.bridge);
                    if outcome.open_logs {
                        open_logs_requested = true;
                    }
                    if outcome.quit {
                        quit_requested = true;
                    }
                }
                if let Some(update) = rt.bridge.drain_latest_update() {
                    rt.ui.apply_snapshot(update.snapshot.as_ref());
                }
            }
        });
        if open_logs_requested {
            open_logs_folder();
        }
        if quit_requested {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    Some(hwnd),
                    WM_TRAY_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        return LRESULT(0);
    }

    if msg == WM_TRAY_QUIT {
        cleanup_window(hwnd);
        return LRESULT(0);
    }

    unsafe { default_wnd_proc(hwnd, msg, wparam, lparam) }
}

fn main() -> ExitCode {
    let _instance = match SingleInstanceGuard::acquire() {
        Ok(Some(guard)) => guard,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Single-instance check failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    let hwnd = match create_message_window(Some(tray_wnd_proc)) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("Failed creating tray message window: {err}");
            return ExitCode::FAILURE;
        }
    };

    let ui_hwnd = UiWindowHandle::from_hwnd(hwnd);
    let menu_events = Arc::new(Mutex::new(VecDeque::new()));
    let menu_events_tx = Arc::clone(&menu_events);
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        {
            let mut q = menu_events_tx.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(event);
        }
        ui_hwnd.post(WM_TRAY_MENU);
    })));

    let tray_ui = match TrayUi::build(TrayIconBuilder::new().with_guid(TRAY_GUID)) {
        Ok(ui) => ui,
        Err(err) => {
            cleanup_window(hwnd);
            eprintln!("Failed initializing tray UI: {err}");
            return ExitCode::FAILURE;
        }
    };

    let bridge = WorkerBridge::new(UiWindowHandle::from_hwnd(hwnd));
    let worker_handle = spawn_worker(bridge.clone());

    APP_RUNTIME.with(|cell| {
        *cell.borrow_mut() = Some(AppRuntime {
            ui: tray_ui,
            bridge: bridge.clone(),
            menu_events,
        });
    });

    run_message_loop();

    // Clean teardown: drop TrayUi before exiting and stop the IPC worker thread.
    MenuEvent::set_event_handler(None);
    bridge.send_command(TrayCommand::Shutdown);
    APP_RUNTIME.with(|cell| {
        *cell.borrow_mut() = None;
    });
    let _ = worker_handle.join();

    ExitCode::SUCCESS
}
