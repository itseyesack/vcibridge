# Install/uninstall the VCI Bridge J2534 driver registration ("VCI Bridge",
# for every supported adapter; replaces the earlier "VCI Bridge AP200" entry).
# Run elevated:  powershell -ExecutionPolicy Bypass -File install-driver.ps1 [-InstallDir C:\VciBridge] [-DaemonHost 127.0.0.1:25340] [-Uninstall]
#Requires -RunAsAdministrator
param(
    [string]$InstallDir = "C:\VciBridge",
    [string]$DaemonHost = "",
    [switch]$Uninstall
)

$KeyName = "VCI Bridge"
# Earlier names of this driver's entry, removed on install and uninstall.
$LegacyKeys = @("VCI Bridge AP200")
$BaseKey = "SOFTWARE\PassThruSupport.04.04"
$Protocols = [ordered]@{
    CAN             = 1
    CAN_PS          = 1
    ISO15765        = 1
    ISO15765_PS     = 1
    SW_CAN_PS       = 1
    SW_ISO15765_PS  = 1
    FT_CAN_PS       = 1
    FT_ISO15765_PS  = 1
    FD_CAN_PS       = 1
    FD_ISO15765_PS  = 1
    ISO9141         = 1
    ISO9141_PS      = 1
    ISO14230        = 1
    ISO14230_PS     = 1
    J1850VPW        = 1
    J1850VPW_PS     = 1
    J1850PWM        = 1
    J1850PWM_PS     = 1
    SCI_A_Engine    = 0
    SCI_A_Engine2   = 0
}

function Unregister-Bitness([bool]$Is64, [string[]]$Names) {
    $path = if ($Is64) { "HKLM:\$BaseKey" } else { "HKLM:\SOFTWARE\WOW6432Node\PassThruSupport.04.04" }
    foreach ($n in $Names) {
        $full = Join-Path $path $n
        if (Test-Path $full) {
            Remove-Item -Recurse $full
            Write-Host "Removed $full"
        }
    }
}

function Register-Bitness([bool]$Is64) {
    $sub = if ($Is64) { "x64" } else { "x86" }
    $dll = Join-Path (Join-Path $InstallDir $sub) "vcibridge.dll"
    $mgr = Join-Path (Join-Path $InstallDir $sub) "vcibridge-manager.exe"
    if (-not (Test-Path $dll)) {
        Write-Warning "Missing $dll - skipping $sub registration (copy the built DLL there first)."
        return
    }
    $path = if ($Is64) { "HKLM:\$BaseKey" } else { "HKLM:\SOFTWARE\WOW6432Node\PassThruSupport.04.04" }
    $full = Join-Path $path $KeyName
    New-Item -Force -Path $full | Out-Null
    New-ItemProperty -Force -Path $full -Name "Name" -PropertyType String -Value $KeyName | Out-Null
    New-ItemProperty -Force -Path $full -Name "Vendor" -PropertyType String -Value "VCI Bridge (unofficial)" | Out-Null
    New-ItemProperty -Force -Path $full -Name "FunctionLibrary" -PropertyType String -Value $dll | Out-Null
    New-ItemProperty -Force -Path $full -Name "ConfigApplication" -PropertyType String -Value $mgr | Out-Null
    foreach ($k in $Protocols.Keys) {
        New-ItemProperty -Force -Path $full -Name $k -PropertyType DWord -Value $Protocols[$k] | Out-Null
    }
    Write-Host "Registered $full -> $dll"
}

if ($Uninstall) {
    Unregister-Bitness $true (@($KeyName) + $LegacyKeys)
    Unregister-Bitness $false (@($KeyName) + $LegacyKeys)
    Write-Host "Unregistered $KeyName (both bitnesses)."
    exit 0
}

if ($DaemonHost -ne "") {
    [Environment]::SetEnvironmentVariable("VCIBRIDGE_DAEMON", $DaemonHost, "Machine")
    Write-Host "Set machine environment VCIBRIDGE_DAEMON=$DaemonHost"
}

foreach ($b in $true, $false) { Unregister-Bitness $b $LegacyKeys; Register-Bitness $b }
Write-Host @"

Done. Verify with:
  reg query ""HKLM\SOFTWARE\PassThruSupport.04.04\$KeyName"" /s
  reg query ""HKLM\SOFTWARE\WOW6432Node\PassThruSupport.04.04\$KeyName"" /s
"@
