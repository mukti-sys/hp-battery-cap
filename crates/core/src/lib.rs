//! Pure charge-cap policy, domain models, configuration, IPC protocol, and CSV telemetry.

pub mod config;
pub mod controller;
pub mod ipc;
pub mod model;
pub mod service_config;
pub mod telemetry_csv;

pub use config::{ConfigError, ControllerSettings, ThresholdConfig};
pub use controller::Controller;
pub use ipc::{
    IpcRequest, IpcResponse, MAX_IPC_FRAME_BYTES, PIPE_NAME, ServiceStatusSnapshot,
    decode_request_frame, decode_response_frame, encode_request_frame, encode_response_frame,
};
pub use model::{
    Action, BatteryTelemetry, ControllerPhase, DesiredChargeMode, FaultReason, FirmwareChargeState,
    StepOutput,
};
pub use service_config::{
    SERVICE_CONFIG_VERSION, SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME, ServiceConfig,
    ServiceConfigError,
};
pub use telemetry_csv::{CsvTelemetryLogger, TelemetryCsvRow, phase_label};
