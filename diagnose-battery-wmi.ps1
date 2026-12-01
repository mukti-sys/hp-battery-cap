<#
.SYNOPSIS
    Strictly read-only hardware, battery, and HP WMI diagnostics for HP Victus 15-fb3xxx.
.DESCRIPTION
    Performs ONLY read queries (Command = 1, CommandType = 0x2B via hpqBIOSInt4).
    Never calls Command = 2 (write) and never modifies BIOS/EC/battery state.
    Run from an elevated (Administrator) PowerShell prompt for HP WMI access.
#>

[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'HpWmiCommon.ps1')

$isAdmin = Test-IsAdministrator
Write-Output "=== ELEVATION ==="
Write-Output "Running as Administrator: $isAdmin"

Write-Output "`n=== MACHINE & BIOS ==="
$cs = Get-CimInstance -ClassName Win32_ComputerSystem | Select-Object Manufacturer, Model, SystemFamily, SystemSKUNumber
$bb = Get-CimInstance -ClassName Win32_BaseBoard | Select-Object Manufacturer, Product, Version
$bios = Get-CimInstance -ClassName Win32_BIOS | Select-Object Manufacturer, SMBIOSBIOSVersion, ReleaseDate
[pscustomobject]@{
    Manufacturer = $cs.Manufacturer
    Model        = $cs.Model
    Board        = "$($bb.Product) ($($bb.Version))"
    BIOS         = "$($bios.Manufacturer) $($bios.SMBIOSBIOSVersion)"
    BIOSDate     = $bios.ReleaseDate
} | Format-List

Write-Output "=== BATTERY TELEMETRY ==="
Get-BatteryTelemetry | Select-Object ChargePercent, FullCharged_mWh, Remaining_mWh, Voltage_mV, PowerOnline, Charging, Discharging, ChargeRate_mW, DischargeRate_mW, CycleCount | Format-List

if (-not $isAdmin) {
    Write-Output "=== HP WMI CHECKS (SKIPPED) ==="
    Write-Output "Administrator privileges are required to query root\wmi:hpqBIntM and root\HP\InstrumentedBIOS."
    Write-Output "Open PowerShell as Administrator and re-run this script."
    exit 0
}

Write-Output "=== HP BIOS SETTINGS (Adaptive / Battery / Power) ==="
try {
    $settings = Get-CimInstance -Namespace 'root\HP\InstrumentedBIOS' -ClassName 'HP_BIOSSetting' -ErrorAction Stop |
        Where-Object { $_.Name -match 'Battery|Charge|Adaptive|Power|Care' } |
        Select-Object Name, CurrentValue, PossibleValues
    if ($settings) {
        $settings | Format-List
    } else {
        Write-Output "No matching Battery/Adaptive BIOS settings exposed in HP_BIOSSetting."
    }
} catch {
    Write-Output "HP_BIOSSetting query failed: $($_.Exception.Message)"
}

Write-Output "=== HP WMI READBACK (hpqBIntM Cmd=1, Type=0x2B, READ-ONLY) ==="
try {
    $readback = Read-HpChargeMode
    [pscustomobject]@{
        InstanceName    = $readback.InstanceName
        PayloadSizeUsed = $readback.PayloadSizeUsed
        MethodResult    = $readback.MethodOk
        rwReturnCode    = $readback.ReturnText
        OutSignHex      = $readback.OutSignHex
        OutDataHex      = $readback.OutDataHex
        DecodedMode     = $readback.DecodedMode
    } | Format-List
} catch {
    Write-Output "hpqBIntM readback failed: $($_.Exception.Message)"
    exit 1
}
