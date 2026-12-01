//! UTC wall-clock formatting using Win32 `GetSystemTime`.

use windows::Win32::System::SystemInformation::GetSystemTime;

/// Returns the current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_timestamp_now() -> String {
    let st = unsafe { GetSystemTime() };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}
