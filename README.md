
# Victus Battery Charge Cap (`v0.1.0`)

A lightweight, safety-first Rust battery charge limiter for the **HP Victus 15-fb3xxx** (`8E5F` baseboard, `AMI F.15` BIOS) on Windows 11, where HP's BIOS exposes `Adaptive Battery Extender` without a user-configurable charge percentage cap.

---

## Verified Hardware & Protocol

Tested live on hardware:

- **Laptop:** `HP` — `Victus by HP Gaming Laptop 15-fb3xxx` (`103C_5335M7 HP Victus`, SKU `C28DWPA#ACJ`)
- **Baseboard / BIOS:** `8E5F (54.22)` / `AMI F.15` (`2026-04-27`)
- **OS:** Windows 11 Home Single Language (`10.0.26300`, Build `26300`)
- **WMI Interface:** `root\wmi:hpqBIntM`, instance `ACPI\PNP0C14\0_0`, `CommandType = 0x2B` (`43`)
  - **Read (`Command = 1`, `hpqBIOSInt4`):** `0` = `auto`, `1` = `auto / charging`, `2` = `discharging`, `3` = `hold (SBTC)`, `4` = `inhibit (SBIS)`
  - **Write (`Command = 2`, `hpqBIOSInt0`):** strictly limited to `Auto` (`0x0000`) and `Inhibit` (`0x0500`)
  - **Validation:** checks `OutData.rwReturnCode == 0` and `OutData.Sign == "PASS"` (`50 41 53 53`) plus post-write readback verification (`150ms` + `350ms` retry), ignoring the outer WMI `ReturnValue` boolean which HP firmware returns as `False` even on valid calls.

---

## Architecture

Five-crate Rust workspace (`edition = "2024"`):

- `crates/core` (`victus-charge-cap-core`): threshold/config validation, deterministic hysteresis state machine, Named Pipe JSON IPC schema, and rotating 15-column CSV telemetry writer.
- `crates/firmware` (`victus-charge-cap-firmware`): Win32 WMI battery telemetry + `hpqBIntM` client, atomic `MoveFileExW` file writes, SDDL DACLs, and overlapped Named Pipe server/client.
- `crates/service` (`victus-charge-cap-service` -> `victus-cap-service.exe`): Session-0 `LocalSystem` Windows service running on an STA COM thread with sleep/wake (`POWER_EVENT`) handling and `PRESHUTDOWN`/`STOP` `Auto` restoration.
- `crates/cli` (`victus-charge-cap-cli` -> `victus-cap.exe`): diagnostics (`diagnose`), manual mode switch (`set`), foreground test loop (`run`), service installer/controller (`service`), and unprivileged IPC control (`status`, `limits`, `bypass`, `pause`, `resume`, `debug`).
- `crates/tray` (`victus-charge-cap-tray` -> `victus-cap-tray.exe`): low-overhead Win32 tray icon (`tray-icon` + `muda`, programmatic 32x32 RGBA icons, single-instance mutex) communicating with the service over `\\.\pipe\VictusChargeCap`.

---

## How It Works Under the Hood (Technical Deep-Dive)

### 1. Firmware & Embedded Controller (EC) Mechanism
Even though HP's BIOS menu does not expose a custom charge-limit percentage, HP's **Embedded Controller (EC)**—which manages the battery charger IC, power rails, and MOSFETs—still implements charge control via the ACPI/WMI mailbox (`root\wmi:hpqBIntM`, instance `ACPI\PNP0C14\0_0`, `CommandType = 0x2B`):

```mermaid
flowchart LR
    Tray["victus-cap-tray.exe / victus-cap.exe\n(Unprivileged User Session 1)"] -->|"Typed JSON IPC <= 4 KiB\n(\\\\.\\pipe\\VictusChargeCap)"| Service["victus-cap-service.exe\n(Session 0 LocalSystem)"]
    Service -->|"Read: hpqBIOSInt4 (Cmd=1)\n+ Win32 / WMI Battery Telemetry"| WMI["root\\wmi:hpqBIntM\n(ACPI\\PNP0C14\\0_0)"]
    Service -->|"Write: hpqBIOSInt0 (Cmd=2)\nAuto (0x0000) or Inhibit (0x0500) only"| WMI
    WMI -->|"EC Charger Control\nSECU -> PASS + Readback Verify"| EC["HP Embedded Controller (EC)"]
    EC -->|"AC Adapter Power\nFeeds Motherboard Directly"| Load["CPU / GPU / Display\n(AC Bypass)"]
    EC -.->|"Inhibit (0x0500): Charge MOSFET Off\n0 mW Charge Rate, Resting Voltage"| Batt["Battery Pack"]
```

- **Read (`Command = 1`, `hpqBIOSInt4`):** Polls the EC's charger status byte (`0` = `auto`, `1` = `auto / charging`, `2` = `discharging`, `3` = `hold / SBTC`, `4` = `inhibit / SBIS`).
- **Write (`Command = 2`, `hpqBIOSInt0`):** Constrained by `DesiredChargeMode` ([model.rs](crates/core/src/model.rs)) to two safe payloads only:
  - `Auto` (`0x0000`): normal HP charging behavior.
  - `Inhibit` (`0x0500`): tells the EC to isolate the battery charging circuit while AC power stays connected.
- **AC Power Bypass Behavior:** When `Inhibit (0x0500)` is active, the AC power adapter supplies the CPU, GPU, and motherboard directly while the battery rests with `0 mW` charge current, pack voltage relaxes (e.g., from ~`17.14 V` charging down to ~`16.28 V` resting), and the charging LED turns white.

### 2. Why Two Separate Processes Exist (`Session 0` vs `Session 1`)
- **`victus-cap-service.exe` (`Session 0`, `LocalSystem`):** HP's `hpqBIntM` WMI methods require `Administrator` or `LocalSystem` rights. Running as an auto-start Windows service enforces limits cleanly from boot with zero UAC prompts, tracks Windows sleep/wake (`POWER_EVENT`) and shutdown (`PRESHUTDOWN`), and reads/writes `%ProgramData%\VictusChargeCap\config.toml` atomically (`MoveFileExW`).
- **`victus-cap-tray.exe` & `victus-cap.exe` (`Session 1`, Standard User):** Unprivileged user controls talk to the service over `\\.\pipe\VictusChargeCap` (`PIPE_REJECT_REMOTE_CLIENTS`). The tray uses native Win32 (`tray-icon` + `muda`) with pre-rendered 32×32 RGBA bitmaps (`0%` CPU, `0%` GPU, ~`1.3 MB` private memory) so it never steals focus or GPU frames during games.

### 3. Tick-by-Tick State Machine & Hysteresis Flow (`15s` Loop)
Evaluated deterministically in [controller.rs](crates/core/src/controller.rs):

1. **Charging (`soc_pct < stop_pct`, e.g. `< 80%`) -> `ChargingAuto`:** Reads telemetry and `hpqBIOSInt4` every `15s` without writing when firmware is already `auto / charging (1)`.
   - *AC plug-in soft-start debounce:* When AC is freshly connected on `8E5F`, the EC briefly enters `hold / SBTC (3)` (~2 W) for ~5 seconds before fast charging ramps up. The controller waits **2 consecutive `Hold` ticks** before emitting `Auto` so normal AC plug-in completes with zero redundant WMI writes.
2. **Cap Reached (`soc_pct >= stop_pct`, e.g. `80%`) -> `LimitingInhibit`:** Emits a single `Inhibit (0x0500)` write, confirms `rwReturnCode == 0` + `Sign == "PASS"`, and verifies readback (`150ms` + `350ms` retry) returns `inhibit / SBIS (4)`.
3. **Hysteresis Deadband (`start_pct < soc_pct < stop_pct`, e.g. `76%–79%`):** Once in `LimitingInhibit`, the controller keeps `Inhibit` locked through small fuel-gauge fluctuations instead of flip-flopping at `79%/80%`. Only dropping to `<= start_pct` (`75%`) switches back to `Auto (0x0000)`.
4. **One-Shot Bypass & Sleep/Shutdown Recovery:**
   - **Charge to 100% Once (Bypass):** Restores `Auto`, charges to `100%` (or `99%` idle), clears bypass automatically, and re-engages `LimitingInhibit` (unplugging AC also clears bypass).
   - **Pause / Stop / Preshutdown:** Immediately restores `Auto (0x0000)`.

### 4. Observed Live Hardware Validation (`8E5F` / `AMI F.15`)
During a `38`-minute plugged-in gaming session captured at `15s` resolution via `victus-cap debug on` (`141` logged rows at the `80% / 75%` cap):
- **Single WMI write on cap engagement:** `06:34:06Z` -> `inhibit / SBIS (4)` (`rwReturnCode = 0`)
- **Firmware lock:** `140 / 140` telemetry rows stayed `inhibit / SBIS (4)` (`drifts = 0`, `write_errors = 0`)
- **Zero hybrid drain or trickle charge:** `soc_pct = 80%` (`80..80%`), `charge_rate_mw = 0` across all `139` post-cap ticks, `discharge_rate_mw = 0` across all `140` telemetry rows, pack voltage relaxed `17143 mV -> 16283 mV`.

---

## Safety Model

- **Write Allowlist:** Only `DesiredChargeMode::Auto` (`0x0000`) and `DesiredChargeMode::Inhibit` (`0x0500`) exist in code; raw WMI opcodes are never exposed. Dangerous commands (`0x0200` force-discharge, `0x0600`/`0x0700` ship mode) cannot be sent.
- **Bounds & Hysteresis:** Enforces `20 <= start_pct < stop_pct <= 100` with `>= 2%` gap (default `stop=80%`, `start=75%`), `15s` poll interval (`5..=300s`), and `10s` write cooldown.
- **AC Soft-Start Debounce:** On `8E5F`, the EC briefly enters `hold / SBTC (3)` (~2.4 W) for ~5s after AC plug-in before moving to `auto / charging (1)`. The controller requires 2 consecutive `Hold` ticks in `ChargingAuto` before writing `Auto`, avoiding unnecessary WMI writes while still restoring `Auto` on `Inhibit` immediately after cooldown.
- **Circuit Breakers (`SafeFault`):** Unrecognized firmware state bytes, `3` firmware drifts within `60s`, or `3` consecutive write errors halt further writes and attempt `Auto` recovery.
- **Clean Shutdown:** Stopping/uninstalling the service, pausing limiting, or Windows preshutdown restores `Auto (0x0000)`.
- **Hardened Permissions:**
  - `C:\ProgramData\VictusChargeCap` (`config.toml` + `logs\`) is locked via SDDL to `SYSTEM` and `Administrators` Full Control, `Users` Read & Execute.
  - `\\.\pipe\VictusChargeCap` rejects remote clients and accepts only typed `<= 4096`-byte JSON requests (`#[serde(deny_unknown_fields)]`).

---

## Build & Verify

Requires Rust (`stable-x86_64-pc-windows-gnu` toolchain tested with `rustc 1.98.0`):

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace --release
```

---

## Install, Upgrade & Uninstall

### Install or Upgrade (Elevated Administrator PowerShell)

If upgrading an existing install, close the tray icon first (`Right-click tray -> Quit Tray`) so `victus-cap-tray.exe` is unlocked for replacement:

```powershell
.\target\release\victus-cap.exe service install
```

This installs binaries to `C:\Program Files\VictusChargeCap\`:
- `victus-cap-service.exe` (auto-start `LocalSystem` Windows service `VictusChargeCap`)
- `victus-cap.exe`
- `victus-cap-tray.exe`

Locks `C:\ProgramData\VictusChargeCap\` (`config.toml` and `logs\`) and starts `VictusChargeCap`.

Then launch the tray from a **normal (non-Admin)** user session:

```powershell
Start-Process "C:\Program Files\VictusChargeCap\victus-cap-tray.exe"
```

Enable **Start Tray at Login** in the tray menu to register `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\VictusChargeCapTray`.

### Uninstall (Elevated Administrator PowerShell)

Remove service + `C:\Program Files\VictusChargeCap\` while preserving config/logs (restores `Auto` on stop):

```powershell
"C:\Program Files\VictusChargeCap\victus-cap.exe" service uninstall
```

Pass `--purge` to also delete `C:\ProgramData\VictusChargeCap\`:

```powershell
"C:\Program Files\VictusChargeCap\victus-cap.exe" service uninstall --purge
```

*(If "Start Tray at Login" was enabled, uncheck it in the tray before uninstalling, or delete `VictusChargeCapTray` from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.)*

---

## Daily CLI & Tray Usage

### Tray Menu Controls (No Admin Required)

- Live status lines (SoC %, AC status, phase, active cap/resume thresholds, firmware mode)
- Cap presets: `60% / 55%`, `75% / 70%`, `80% / 75%`, `85% / 80%`
- `Charge to 100% Once (Bypass)`
- `Pause Limiter (Normal Charging)` / `Resume Limiter`
- `Start Tray at Login`
- `Open Logs Folder` (`C:\ProgramData\VictusChargeCap\logs`)
- `Quit Tray (Service Keeps Running)`

### Unprivileged CLI Commands (No Admin Required)

```powershell
$cli = "C:\Program Files\VictusChargeCap\victus-cap.exe"

& $cli status
& $cli status --json
& $cli limits --stop 80 --start 75
& $cli bypass on          # or: off
& $cli pause
& $cli resume
& $cli debug on           # log every 15s poll tick to telemetry.csv during testing
& $cli debug off          # return to transitions + 60s heartbeat logging
& $cli service status
```

### Elevated CLI Commands (Admin Required)

```powershell
& $cli diagnose --json
& $cli service start
& $cli service stop
& $cli run --stop 80 --start 75 --interval 15 --dry-run --debug-telemetry
& $cli set auto
& $cli set inhibit --confirm
```

---

## Logs & Telemetry

- `C:\ProgramData\VictusChargeCap\config.toml`: atomic service config (`stop_pct`, `start_pct`, `interval_secs`, `limiter_enabled`, `debug_telemetry`).
- `C:\ProgramData\VictusChargeCap\logs\service.log` (+ rotated `.1.log`, `.2.log`): lifecycle, IPC, power suspend/wake, drift, and recovery events.
- `C:\ProgramData\VictusChargeCap\logs\telemetry.csv` (+ rotated `.1.csv` .. `.3.csv`): 15-column CSV (`timestamp_utc,event,ac_online,soc_pct,windows_soc_pct,remaining_mwh,full_charged_mwh,voltage_mv,charge_rate_mw,discharge_rate_mw,fw_readback,phase,desired_mode,action,rw_return_code`).

---

## Known Hardware Caveats (`8E5F` / `AMI F.15`)

- `BatteryTemperature` exposes 0 WMI instances on this model (`None` in telemetry).
- `Win32_Battery.DesignVoltage` may report unavailable while charging (`None` in telemetry).
- Physically unplugging and replugging AC while the laptop is shut down resets the EC back to `Auto` until Windows boots and `VictusChargeCap` starts.
- Reference PowerShell diagnostic scripts used during initial WMI protocol verification (`HpWmiCommon.ps1`, `diagnose-battery-wmi.ps1`, `test-inhibit.ps1`) remain in the repository root.

---

## License

Licensed under the **Apache License, Version 2.0** — see [LICENSE](LICENSE) for full terms.

