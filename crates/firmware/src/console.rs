//! Thread-safe Windows console Ctrl+C / Close signal handler.
//!
//! Windows invokes the handler routine on an OS thread without COM initialized;
//! therefore it only flips atomic/condvar state and waits briefly for the main
//! loop thread to restore `Auto` cleanly.

use crate::com::WmiError;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
};
use windows_core::BOOL;

const CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct SignalState {
    requested: bool,
    done: bool,
}

static SHARED_SIGNAL: OnceLock<Arc<(Mutex<SignalState>, Condvar)>> = OnceLock::new();

fn shared() -> &'static Arc<(Mutex<SignalState>, Condvar)> {
    SHARED_SIGNAL.get_or_init(|| Arc::new((Mutex::new(SignalState::default()), Condvar::new())))
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
            let pair = shared();
            let (lock, cvar) = &**pair;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut guard = guard;
            guard.requested = true;
            cvar.notify_all();

            // Wait up to ~3s on close/Ctrl+C so the main COM thread completes `Auto` restore.
            let _ = cvar.wait_timeout_while(guard, CLOSE_WAIT_TIMEOUT, |s| !s.done);
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

/// Handle to the process console shutdown coordinator.
#[derive(Clone)]
pub struct ShutdownSignal {
    pair: Arc<(Mutex<SignalState>, Condvar)>,
}

impl ShutdownSignal {
    /// Resets signal state and installs the Win32 `SetConsoleCtrlHandler` callback.
    pub fn install() -> Result<Self, WmiError> {
        let pair = Arc::clone(shared());
        {
            let mut guard = pair.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.requested = false;
            guard.done = false;
        }
        unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) }
            .map_err(|e| WmiError::from_win("SetConsoleCtrlHandler", e))?;
        Ok(Self { pair })
    }

    pub fn is_requested(&self) -> bool {
        let guard = self.pair.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.requested
    }

    /// Sleeps up to `duration` or wakes immediately if shutdown was requested.
    /// Returns `true` if shutdown has been requested.
    pub fn wait_timeout(&self, duration: Duration) -> bool {
        let guard = self.pair.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.requested {
            return true;
        }
        let (guard, _) = self
            .pair
            .1
            .wait_timeout_while(guard, duration, |s| !s.requested)
            .unwrap_or_else(|e| e.into_inner());
        guard.requested
    }

    /// Signals the console control handler that cleanup (`Auto` restore) has completed.
    pub fn mark_done(&self) {
        let mut guard = self.pair.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.done = true;
        self.pair.1.notify_all();
    }
}
