<#
.SYNOPSIS
    Shared HP WMI (`root\wmi:hpqBIntM`) and battery telemetry helpers.
#>

Set-StrictMode -Version Latest

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Decode-GbccMode {
    param([byte]$Code)
    switch ($Code) {
        0x00 { 'auto (0)' }
        0x01 { 'auto / charging (1)' }
        0x02 { 'discharging (2)' }
        0x03 { 'hold / SBTC (3)' }
        0x04 { 'inhibit / SBIS (4)' }
        0x05 { 'inhibit variant (5)' }
        0x06 { 'inhibit / ship-mode armed (6)' }
        0xFF { 'no battery (255)' }
        default { "unknown ($Code)" }
    }
}

function Describe-WhcmCode {
    param([uint32]$Code)
    switch ($Code) {
        0 { 'ok' }
        2 { 'signature rejected' }
        3 { 'command not supported' }
        4 { 'command type not supported on this firmware' }
        5 { 'data size rejected (INVALID_PARAMETERS)' }
        default { "unknown return code ($Code)" }
    }
}

function Get-BatteryTelemetry {
    $winBat = Get-CimInstance -ClassName 'Win32_Battery' -ErrorAction Stop | Select-Object -First 1
    $wmiStatus = try { Get-CimInstance -Namespace 'root\wmi' -ClassName 'BatteryStatus' -ErrorAction Stop | Select-Object -First 1 } catch { $null }
    $wmiFull = try { Get-CimInstance -Namespace 'root\wmi' -ClassName 'BatteryFullChargedCapacity' -ErrorAction Stop | Select-Object -First 1 } catch { $null }
    $wmiCycle = try { Get-CimInstance -Namespace 'root\wmi' -ClassName 'BatteryCycleCount' -ErrorAction Stop | Select-Object -First 1 } catch { $null }

    return [pscustomobject]@{
        Timestamp       = Get-Date -Format 'HH:mm:ss'
        ChargePercent   = $winBat.EstimatedChargeRemaining
        FullCharged_mWh = if ($wmiFull) { [int64]$wmiFull.FullChargedCapacity } else { $null }
        Remaining_mWh   = if ($wmiStatus) { [int64]$wmiStatus.RemainingCapacity } else { $null }
        Voltage_mV      = if ($wmiStatus) { [int64]$wmiStatus.Voltage } else { [int64]$winBat.DesignVoltage }
        PowerOnline     = if ($wmiStatus) { [bool]$wmiStatus.PowerOnline } else { $null }
        Charging        = if ($wmiStatus) { [bool]$wmiStatus.Charging } else { $null }
        Discharging     = if ($wmiStatus) { [bool]$wmiStatus.Discharging } else { $null }
        ChargeRate_mW   = if ($wmiStatus) { [int64]$wmiStatus.ChargeRate } else { $null }
        DischargeRate_mW = if ($wmiStatus) { [int64]$wmiStatus.DischargeRate } else { $null }
        CycleCount      = if ($wmiCycle) { [int64]$wmiCycle.CycleCount } else { $null }
    }
}

function Invoke-HpBios0x2B {
    param(
        [Parameter(Mandatory)]
        [ValidateSet(1, 2)]
        [uint32]$Command,
        [Parameter(Mandatory)]
        [ValidateSet('hpqBIOSInt0', 'hpqBIOSInt4')]
        [string]$MethodName,
        [AllowEmptyCollection()]
        [byte[]]$Payload = @()
    )

    $signBytes = [byte[]]([char[]]'SECU' | ForEach-Object { [byte]$_ })
    $ifaceCim = Get-CimInstance -Namespace 'root\wmi' -ClassName 'hpqBIntM' -ErrorAction Stop | Select-Object -First 1
    if ($null -eq $ifaceCim) {
        throw 'No hpqBIntM instance found in root\wmi.'
    }

    $inClass = Get-CimClass -Namespace 'root\wmi' -ClassName 'hpqBDataIn'
    $inProps = @{
        Sign        = $signBytes
        Command     = [uint32]$Command
        CommandType = [uint32]0x2B
        Size        = [uint32]$Payload.Length
    }
    if ($Payload.Length -gt 0) {
        $inProps['hpqBData'] = $Payload
    }

    $inData = New-CimInstance -CimClass $inClass -Property $inProps -ClientOnly
    $result = Invoke-CimMethod -InputObject $ifaceCim -MethodName $MethodName -Arguments @{ InData = $inData }
    if ($null -eq $result -or $null -eq $result.OutData) {
        throw "$MethodName returned no OutData."
    }

    $out = $result.OutData
    $signHex = if ($out.Sign) { ($out.Sign | ForEach-Object { '{0:X2}' -f $_ }) -join ' ' } else { '' }
    $dataBytes = if ($MethodName -eq 'hpqBIOSInt4' -and $out.Data) { @($out.Data) } else { @() }

    return [pscustomobject]@{
        InstanceName = [string]$ifaceCim.InstanceName
        MethodOk     = [bool]$result.ReturnValue
        ReturnCode   = [uint32]$out.rwReturnCode
        Sign         = $signHex
        DataBytes    = $dataBytes
    }
}

function Read-HpChargeMode {
    $res = Invoke-HpBios0x2B -Command 1 -MethodName 'hpqBIOSInt4' -Payload ([byte[]](0, 0, 0, 0))
    $usedPayloadSize = 4
    if ($res.ReturnCode -eq 5) {
        $res = Invoke-HpBios0x2B -Command 1 -MethodName 'hpqBIOSInt4' -Payload ([byte[]]@())
        $usedPayloadSize = 0
    }

    $rawHex = ($res.DataBytes | ForEach-Object { '{0:X2}' -f $_ }) -join ' '
    $decoded = if ($res.ReturnCode -eq 0 -and $res.DataBytes.Count -ge 1) {
        Decode-GbccMode -Code $res.DataBytes[0]
    } else {
        'n/a'
    }

    return [pscustomobject]@{
        InstanceName    = $res.InstanceName
        PayloadSizeUsed = $usedPayloadSize
        MethodOk        = $res.MethodOk
        ReturnCode      = $res.ReturnCode
        ReturnText      = "$($res.ReturnCode) ($(Describe-WhcmCode -Code $res.ReturnCode))"
        OutSignHex      = $res.Sign
        OutDataHex      = $rawHex
        DecodedMode     = $decoded
    }
}

function Set-HpChargeMode {
    param(
        [Parameter(Mandatory)]
        [ValidateSet('auto', 'inhibit', 'hold')]
        [string]$Mode
    )

    # Strictly allow only safe charge-control modes (never 0x0200 discharge or 0x0600/0x0700 ship mode).
    $modeDword = switch ($Mode) {
        'auto'    { [uint32]0x0000 }
        'hold'    { [uint32]0x0300 }
        'inhibit' { [uint32]0x0500 }
    }
    $payload = [BitConverter]::GetBytes($modeDword)
    $res = Invoke-HpBios0x2B -Command 2 -MethodName 'hpqBIOSInt0' -Payload $payload
    return [pscustomobject]@{
        RequestedMode = $Mode
        PayloadHex    = ($payload | ForEach-Object { '{0:X2}' -f $_ }) -join ' '
        ReturnCode    = $res.ReturnCode
        ReturnText    = "$($res.ReturnCode) ($(Describe-WhcmCode -Code $res.ReturnCode))"
        OutSignHex    = $res.Sign
    }
}
