# HP Victus 15-fb3xxx Battery Charge Limiter — Hardware Profile & Test Plan

## 1. Verified Hardware & Firmware Profile
- **Manufacturer / Model:** `HP` — `Victus by HP Gaming Laptop 15-fb3xxx`
- **System Family / SKU:** `103C_5335M7 HP Victus` (`C28DWPA#ACJ`)
- **Baseboard:** `8E5F` (`54.22`)
- **BIOS:** `AMI F.15` (`2026-04-27`)
- **OS:** `Microsoft Windows 11 Home Single Language` (`10.0.26300`, Build `26300`)
- **BIOS Settings (`root\HP\InstrumentedBIOS:HP_BIOSSetting`):**
  - `Adaptive Battery Extender`: `Enable` (`Activated`)
  - `Battery Remaining Time`: `Enable`
  - No native BIOS percentage charge-cap setting is exposed.
- **Running HP Services Observed:**
  - `HPOmenCap`, `HPAppHelperCap`, `HPDiagsCap`, `HPSysInfoCap`, `HPNetworkCap`, `HP Comm Recover`, `HpTouchpointAnalyticsService`

---

## 2. Verified WMI Protocol (`root\wmi:hpqBIntM`)
- **Instance:** `ACPI\PNP0C14\0_0` (requires Administrator or `LocalSystem` privileges)
- **Input struct (`hpqBDataIn`):**
  - `Sign`: `[0x53, 0x45, 0x43, 0x55]` (`"SECU"`)
  - `Command`: `1` (read / `GBCC`) or `2` (write / `SBCC`)
  - `CommandType`: `0x2B` (`43`)
  - `Size`: `4` (fallback to `0` if read returns `rwReturnCode = 5`)
  - `hpqBData`: 4-byte array
- **Read (`Command = 1`, method `hpqBIOSInt4`):**
  - Validate `OutData.rwReturnCode == 0` and `OutData.Sign == "PASS"` (`50 41 53 53`) — do **not** rely on the outer WMI boolean `ReturnValue`, which returned `False` even on valid calls.
  - `OutData.Data[0]` meanings: `0` = `auto`, `1` = `auto / charging`, `2` = `discharging`, `3` = `hold (SBTC)`, `4` = `inhibit (SBIS)`. Unrecognized bytes trip `SafeFault`.
- **Write (`Command = 2`, method `hpqBIOSInt0`):**
  - Closed allowlist **only**:
    - `Auto` (`0x0000` -> `00 00 00 00`)
    - `Inhibit` (`0x0500` -> `00 05 00 00`)
  - Never write `0x0200` (force-discharge) or `0x0600` / `0x0700` (ship mode).
- **AC Plug-In Soft-Start Observation:**
  - On `8E5F` / `F.15`, plugging in AC briefly shows `hold / SBTC (3)` (~`2.4 W`) for ~5s before transitioning to `auto / charging (1)` (~`69.6 W`). Controller v0.1.0 debounces `Hold (3)` for 2 consecutive ticks in `ChargingAuto` before writing `Auto`.

---

## 3. Completed Hardware Verification (Milestones 0–4)
- [x] **M0 Read-only WMI diagnostic (`diagnose-battery-wmi.ps1` & `victus-cap diagnose --json`):**
  - Confirmed `rwReturnCode = 0 (ok)`, `OutSign = PASS`, `BatteryStatus` and `FullChargedCapacity` readable.
- [x] **M2 Live `inhibit (0x0500)` + `auto (0x0000)` verification (`test-inhibit.ps1` & `victus-cap run`):**
  - Held battery flat under AC (`57657 mWh`, `rate_mw = 0`, `fw = inhibit / SBIS (4)` across 155s) and restored `Auto` in `< 2s` on `Ctrl+C`.
- [x] **M3 `VictusChargeCap` LocalSystem service, ACL hardening & sleep/resume:**
  - Verified `C:\ProgramData\VictusChargeCap` DACL (`SYSTEM:(OI)(CI)(F)`, `Administrators:(OI)(CI)(F)`, `Users:(OI)(CI)(RX)`) blocks unprivileged config modification while Named Pipe IPC serves unprivileged `status`/`limits`/`bypass`/`pause`/`resume`.
  - Verified ~10h sleep/resume (`PowerEvent::Suspend` -> `power_resume`), live on-AC `Inhibit` transition (`31970 mWh`, `0 mW`), and `Auto` restoration on `service stop` / `pause`.
- [x] **M4 System tray & cold reboot auto-start (`victus-cap-tray.exe`):**
  - Verified clean cold-reboot auto-start of both `VictusChargeCap` (`Session 0`) and `victus-cap-tray.exe` (`Session 1`, ~1.3 MB private RAM, 0% CPU/GPU), single-instance mutex, `Start Tray at Login`, and `Open Logs Folder` fix.

---

## 4. Milestone 5 — Final Real-World Acceptance Plan

Upgrade first in Elevated Admin PowerShell (after closing Tray):
```powershell
.\target\release\victus-cap.exe service install
```
Then relaunch Tray from a normal user shell and set cap to `80% / 75%`:
```powershell
Start-Process "C:\Program Files\VictusChargeCap\victus-cap-tray.exe"
& "C:\Program Files\VictusChargeCap\victus-cap.exe" limits --stop 80 --start 75
```

- [ ] **Test 5A — Plugged-In Gaming / Load + OMEN Profile Switching (30+ minutes)**
  - Run `victus-cap debug on`, game plugged in for 30+ min, toggle OMEN Gaming Hub performance/fan profiles (`Balanced`, `Performance`, `Eco`), then run `victus-cap debug off`.
  - Verify in `C:\ProgramData\VictusChargeCap\logs\telemetry.csv`: `drifts` stay `0` (or recovered cleanly in 1 tick), `DischargeRate_mW` and thermal/GPU behavior remain normal (no unexpected throttling or hybrid drain spikes past hysteresis).

- [ ] **Test 5B — Day-to-Day Hysteresis & One-Shot 100% Bypass**
  - Let battery reach `80%` (`LimitingInhibit`, `fw = inhibit / SBIS (4)`), remain below `80%` / above `75%` inside deadband without flip-flopping.
  - Enable `Charge to 100% Once (Bypass)` (`victus-cap bypass on` or Tray), let SoC climb `80% -> 85%+` (`ChargingAuto` -> `BypassUntilFull`), then either charge to `100%` or disable bypass / unplug AC and verify `LimitingInhibit` resumes cleanly.

- [ ] **Test 5C — Plugged-In Sleep & Shutdown Baseline (20–30 minutes)**
  - At `~80%` on AC (`inhibit / SBIS (4)`), record `remaining_mwh` (`victus-cap status`), put laptop to Sleep plugged in for 20–30 minutes, wake, and compare `remaining_mwh` and `service.log` (`PowerEvent::Suspend` -> `power_resume` -> re-evaluation).
  - Separately test clean Shutdown / Restart while plugged in and verify `service.log` shows `PRESHUTDOWN`/`STOP` `Auto` recovery and clean auto-start back into the configured cap after boot.

- [ ] **Test 5D — Optional Install / Uninstall Lifecycle Verification**
  - Verify `victus-cap service uninstall` restores `Auto`, removes service + `Program Files\VictusChargeCap`, preserves `ProgramData` (unless `--purge`), and `victus-cap service install` restores full operation cleanly.
