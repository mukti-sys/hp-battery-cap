//! Hardened Named Pipe server thread delegating mutations to the main control loop.

use crate::loop_runner::{LoopInput, LoopWakeQueue};
use std::sync::{Arc, RwLock, mpsc};
use std::time::Duration;
use victus_charge_cap_core::{
    IpcRequest, IpcResponse, ServiceStatusSnapshot, decode_request_frame, encode_response_frame,
};
use victus_charge_cap_firmware::{PipeStopToken, WmiError, serve_pipe};

const MUTATION_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the Named Pipe server until `stop` is triggered.
pub fn run_pipe_server(
    stop: PipeStopToken,
    queue: LoopWakeQueue,
    snapshot: Arc<RwLock<ServiceStatusSnapshot>>,
) -> Result<(), WmiError> {
    serve_pipe(&stop, |raw| {
        let resp = match decode_request_frame(raw) {
            Ok(IpcRequest::GetStatus {}) => match snapshot.read() {
                Ok(snap) => IpcResponse::Status(snap.clone()),
                Err(_) => IpcResponse::Error {
                    code: "lock_poisoned".into(),
                    message: "service status snapshot unavailable".into(),
                },
            },
            Ok(req) => {
                let (tx, rx) = mpsc::sync_channel(1);
                queue.push(LoopInput::Ipc { req, reply: tx });
                match rx.recv_timeout(MUTATION_REPLY_TIMEOUT) {
                    Ok(reply) => reply,
                    Err(_) => IpcResponse::Error {
                        code: "timeout".into(),
                        message: "timed out waiting for control loop response".into(),
                    },
                }
            }
            Err(err) => IpcResponse::Error {
                code: "bad_request".into(),
                message: err,
            },
        };

        encode_response_frame(&resp).unwrap_or_else(|err| {
            format!("{{\"kind\":\"error\",\"code\":\"encode_error\",\"message\":\"{err}\"}}\n")
                .into_bytes()
        })
    })
}
