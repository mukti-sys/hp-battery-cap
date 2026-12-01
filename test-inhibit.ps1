<#
.SYNOPSIS
    Safe, time-bounded plugged-in test of HP charge inhibit (0x0500) -> verify 0 W -> restore auto (0x0000).
.DESCRIPTION
    Must be run from an elevated (Administrator) PowerShell prompt with AC power plugged in
    and battery below 98%. Guarantees restoring `auto` (0x0000) in a finally block on exit or Ctrl+C.
#>

[CmdletBinding()]
param(
    [ValidateRange(15, 300)]
    [int]$WatchSeconds = 60,
    [ValidateRange(5, 30)]
    [int]$SampleIntervalSeconds = 10
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'HpWmiCommon.ps1')

if (-not (Test-IsAdministrator)) {
    Write-Output "ERROR: Run this script from an Administrator PowerShell prompt."
    exit 1
}

$baseline = Get-BatteryTelemetry
Write-Output "=== PRE-TEST CHECK ==="
$baseline | Select-Object Timestamp, ChargePercent, Remaining_mWh, FullCharged_mWh, Voltage_mV, PowerOnline, Charging, Discharging, ChargeRate_mW, DischargeRate_mW | Format-List

if (-not $baseline.PowerOnline) {
    Write-Output "ABORTED: AC adapter is not connected (PowerOnline = False). Plug in the charger and retry."
    exit 1
}
if ($baseline.ChargePercent -ge 98) {
    Write-Output "ABORTED: Battery is at $($baseline.ChargePercent)% (>= 98%). Run below 98% so charge blocking can be observed clearly."
    exit 1
}

Write-Output "=== BASELINE FIRMWARE READBACK ==="
$preMode = Read-HpChargeMode
$preMode | Select-Object InstanceName, ReturnText, OutSignHex, OutDataHex, DecodedMode | Format-List
if ($preMode.ReturnCode -ne 0) {
    Write-Output "ABORTED: Baseline GBCC read failed with $($preMode.ReturnText)."
    exit 1
}

$inhibitApplied = $false
try {
    Write-Output "=== STEP A: APPLY INHIBIT (0x0500) ==="
    $writeRes = Set-HpChargeMode -Mode 'inhibit'
    $writeRes | Format-List
    if ($writeRes.ReturnCode -ne 0) {
        Write-Output "ABORTED: Firmware rejected inhibit write ($($writeRes.ReturnText))."
        exit 1
    }
    $inhibitApplied = $true

    Start-Sleep -Seconds 2
    $afterInhibitMode = Read-HpChargeMode
    Write-Output "Readback 2s after inhibit:"
    $afterInhibitMode | Select-Object ReturnText, OutSignHex, OutDataHex, DecodedMode | Format-List

    Write-Output "=== STEP B: WATCH BATTERY FOR ${WatchSeconds}s (interval ${SampleIntervalSeconds}s) ==="
    $samples = [System.Collections.Generic.List[object]]::new()
    $startSnapshot = Get-BatteryTelemetry
    $samples.Add($startSnapshot)

    $elapsed = 0
    while ($elapsed -lt $WatchSeconds) {
        $step = [Math]::Min($SampleIntervalSeconds, $WatchSeconds - $elapsed)
        Start-Sleep -Seconds $step
        $elapsed += $step
        $samples.Add((Get-BatteryTelemetry))
    }

    $samples | Select-Object Timestamp, ChargePercent, Remaining_mWh, Voltage_mV, PowerOnline, Charging, Discharging, ChargeRate_mW, DischargeRate_mW | Format-Table -AutoSize

    $endSnapshot = $samples[$samples.Count - 1]
    $deltaMwh = $endSnapshot.Remaining_mWh - $startSnapshot.Remaining_mWh
    $postWatchMode = Read-HpChargeMode
    Write-Output "Summary during ${WatchSeconds}s inhibit watch:"
    [pscustomobject]@{
        StartRemaining_mWh = $startSnapshot.Remaining_mWh
        EndRemaining_mWh   = $endSnapshot.Remaining_mWh
        Delta_mWh          = $deltaMwh
        EndChargeRate_mW   = $endSnapshot.ChargeRate_mW
        EndPowerOnline     = $endSnapshot.PowerOnline
        EndFirmwareMode    = $postWatchMode.DecodedMode
    } | Format-List
} finally {
    if ($inhibitApplied) {
        Write-Output "=== STEP C: RESTORE AUTO (0x0000) ==="
        try {
            $restoreRes = Set-HpChargeMode -Mode 'auto'
            $restoreRes | Format-List
            Start-Sleep -Seconds 3
            $restoredMode = Read-HpChargeMode
            $restoredTelemetry = Get-BatteryTelemetry
            Write-Output "Post-restore verification:"
            [pscustomobject]@{
                FirmwareMode    = $restoredMode.DecodedMode
                FirmwareOutHex  = $restoredMode.OutDataHex
                PowerOnline     = $restoredTelemetry.PowerOnline
                Charging        = $restoredTelemetry.Charging
                ChargeRate_mW   = $restoredTelemetry.ChargeRate_mW
                Voltage_mV      = $restoredTelemetry.Voltage_mV
            } | Format-List
        } catch {
            Write-Output "WARNING: Failed to restore auto mode automatically: $($_.Exception.Message)"
        }
    }
}
