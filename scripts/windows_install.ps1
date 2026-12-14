# Permanent VCI Bridge install on a Windows test machine, replacing the old
# "Autel AP200" install (project T-013/T-020). Reversible with -Restore.
#
#   -Server http://<mac-ip>:18080   download x86/ and x64/ builds from the Mac
#   (no -Server)                    install the x86/ and x64/ folders next to this
#                                   script (the unzipped VCI-Bridge-<v>-windows.zip)
#   -Restore                        put the old Autel install back from the backups
#
# What it does (elevated):
#   * installs vcibridge.dll / -manager.exe / -probe.exe into
#     C:\Program Files\VCI Bridge J2534\{x86,x64} (the path the DLL uses to
#     auto-start the manager)
#   * registers the "VCI Bridge" J2534 entries (both bitnesses, via
#     install-driver.ps1; replaces our earlier "VCI Bridge AP200" entry) and
#     points DAS/Xentry slave.ini at them
#   * removes the old "Autel AP200" registry entries and its AutelAP200Tray
#     task (backed up first; old files stay on disk)
#   * the native tray app (x64\vcibridge-tray.exe), a "VCI Bridge" Start-menu
#     shortcut to it (opens the flyout) and a one-off start in the user's
#     session now. No launch at login (user decision 2026-11-15): when DAS
#     loads the DLL and no manager runs, the DLL starts one, and the manager
#     starts the tray. The manager binds to the most recently used adapter.
#   * makes the DLL log writable for the DAS user (C:\ProgramData\vcibridge.log)
param([string]$Server = "", [switch]$Restore, [switch]$RpcTrace)
$ErrorActionPreference = "Continue"
$inst = "C:\Program Files\VCI Bridge J2534"
$bk = "C:\VciBridge\backup"
$data = "C:\ProgramData\VCI Bridge"
$task = "VciBridgeManager"
$shortcut = "C:\ProgramData\Microsoft\Windows\Start Menu\Programs\VCI Bridge.lnk"
$oldTask = "AutelAP200Tray"
$newKey = "VCI Bridge"
$prevKey = "VCI Bridge AP200"   # this driver's earlier name (2026-11-14..16)
$oldKey = "Autel AP200"
$inis = @("C:\ProgramData\Mercedes-Benz\config\DAS\caesar\driver\slave.ini",
          "C:\ProgramData\Mercedes-Benz\config\Xentry\caesar\driver\slave.ini")
$keys = @{ "x64" = "SOFTWARE\PassThruSupport.04.04"; "x86" = "SOFTWARE\WOW6432Node\PassThruSupport.04.04" }

function Stop-All {
    try { Invoke-RestMethod -Method Post http://127.0.0.1:25341/api/shutdown -TimeoutSec 2 | Out-Null } catch {}
    foreach ($img in @("DAS32R2.exe", "simdas.exe", "Xentry.exe", "FORScan.exe", "autel-manager.exe", "vcibridge-tray.exe", "vcibridge-manager.exe")) {
        taskkill /F /IM $img 2>$null | Out-Null
    }
    Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    Stop-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue
    Start-Sleep 1
}

if ($Restore) {
    Stop-All
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
    Remove-Item $shortcut -ErrorAction SilentlyContinue
    foreach ($b in $keys.Keys) {
        reg delete "HKLM\$($keys[$b])\$newKey" /f 2>$null | Out-Null
        reg delete "HKLM\$($keys[$b])\$prevKey" /f 2>$null | Out-Null
        if (Test-Path "$bk\old_$b.reg") { reg import "$bk\old_$b.reg" 2>&1 | Out-Null; "restored old $b registry entry" }
    }
    foreach ($ini in $inis) { if (Test-Path "$ini.vcibridge.bak") { Copy-Item "$ini.vcibridge.bak" $ini -Force; "restored $ini" } }
    if (Test-Path "$bk\$oldTask.xml") {
        Register-ScheduledTask -TaskName $oldTask -Xml (Get-Content "$bk\$oldTask.xml" -Raw) -Force | Out-Null
        Enable-ScheduledTask -TaskName $oldTask | Out-Null; Start-ScheduledTask -TaskName $oldTask; "restored $oldTask"
    }
    [Environment]::SetEnvironmentVariable("VCIBRIDGE_RPC_TRACE", $null, "Machine")
    return
}

New-Item -ItemType Directory -Force -Path $data, "$inst\x86", "$inst\x64" | Out-Null
Stop-All

# 1. Files.
if ($Server) {
    foreach ($b in @("x86", "x64")) {
        foreach ($f in @("vcibridge.dll", "vcibridge-manager.exe", "vcibridge-probe.exe", "vcibridge-tray.exe")) {
            Invoke-WebRequest -UseBasicParsing -Uri "$Server/$b/$f" -OutFile "$inst\$b\$f"
            "{0} {1}\{2}" -f (Get-FileHash "$inst\$b\$f" -Algorithm SHA256).Hash.Substring(0, 16), $b, $f
        }
    }
    Invoke-WebRequest -UseBasicParsing -Uri "$Server/install-driver.ps1" -OutFile "$inst\install-driver.ps1"
} elseif (Test-Path "$PSScriptRoot\x64\vcibridge-manager.exe") {
    # Local package: the unzipped VCI-Bridge-<v>-windows.zip.
    foreach ($b in @("x86", "x64")) {
        foreach ($f in @("vcibridge.dll", "vcibridge-manager.exe", "vcibridge-probe.exe", "vcibridge-tray.exe")) {
            if (Test-Path "$PSScriptRoot\$b\$f") {
                Copy-Item "$PSScriptRoot\$b\$f" "$inst\$b\$f" -Force
                "{0} {1}\{2}" -f (Get-FileHash "$inst\$b\$f" -Algorithm SHA256).Hash.Substring(0, 16), $b, $f
            }
        }
    }
    Copy-Item "$PSScriptRoot\install-driver.ps1" "$inst\install-driver.ps1" -Force
}

# 2. Back up the old install's registry entries, task and DAS config (once).
foreach ($b in $keys.Keys) {
    if ((Test-Path "HKLM:\$($keys[$b])\$oldKey") -and -not (Test-Path "$bk\old_$b.reg")) {
        New-Item -ItemType Directory -Force -Path $bk | Out-Null
        reg export "HKLM\$($keys[$b])\$oldKey" "$bk\old_$b.reg" /y | Out-Null; "backed up old $b registry entry"
    }
}
if ((Get-ScheduledTask -TaskName $oldTask -ErrorAction SilentlyContinue) -and -not (Test-Path "$bk\$oldTask.xml")) {
    New-Item -ItemType Directory -Force -Path $bk | Out-Null
    Export-ScheduledTask -TaskName $oldTask | Set-Content "$bk\$oldTask.xml"; "backed up $oldTask"
}
foreach ($ini in $inis) { if ((Test-Path $ini) -and -not (Test-Path "$ini.vcibridge.bak")) { Copy-Item $ini "$ini.vcibridge.bak" } }

# 3. Register the new entries, retire the old ones, point DAS/Xentry at the new one.
& powershell -NoProfile -ExecutionPolicy Bypass -File "$inst\install-driver.ps1" -InstallDir $inst
foreach ($b in $keys.Keys) { reg delete "HKLM\$($keys[$b])\$oldKey" /f 2>$null | Out-Null }
foreach ($ini in $inis) {
    if (Test-Path $ini) {
        $raw = [IO.File]::ReadAllText($ini, [Text.Encoding]::Default)
        $raw = $raw -replace "DeviceName=`"$oldKey`"", "DeviceName=`"$newKey`""
        $raw = $raw -replace "DeviceName=`"$prevKey`"", "DeviceName=`"$newKey`""
        [IO.File]::WriteAllText($ini, $raw, [Text.Encoding]::Default)
        "$ini -> " + ((Select-String -Path $ini -Pattern 'DeviceName').Line.Trim())
    }
}
Get-ChildItem "C:\Users\*\AppData\Roaming\FORScan\settings.ini" -ErrorAction SilentlyContinue | ForEach-Object {
    $fIni = $_.FullName
    $raw = [IO.File]::ReadAllText($fIni, [Text.Encoding]::Default)
    if ($raw -match "J2534_SEL=($([regex]::Escape($oldKey))|$([regex]::Escape($prevKey)))(\r?\n|$)") {
        $raw = $raw -replace "J2534_SEL=$([regex]::Escape($oldKey))(\r?\n|$)", "J2534_SEL=$newKey`$1"
        $raw = $raw -replace "J2534_SEL=$([regex]::Escape($prevKey))(\r?\n|$)", "J2534_SEL=$newKey`$1"
        [IO.File]::WriteAllText($fIni, $raw, [Text.Encoding]::Default)
        "$fIni -> J2534_SEL=$newKey"
    }
}
Unregister-ScheduledTask -TaskName $oldTask -Confirm:$false -ErrorAction SilentlyContinue
# The test-only task from windows_switch.ps1, if present, is replaced below.

# 4. Logs writable by the DAS/J2534 user; RPC frame tracing is off by default
#    for release installs (enable via -RpcTrace or the tray/web Settings toggle).
$dllLog = "C:\ProgramData\vcibridge.log"
if (-not (Test-Path $dllLog)) { New-Item -ItemType File -Path $dllLog | Out-Null }
icacls $dllLog /grant "*S-1-5-32-545:(M)" | Out-Null      # BUILTIN\Users: modify
icacls $data /grant "*S-1-5-32-545:(OI)(CI)(M)" | Out-Null
if ($RpcTrace) {
    [Environment]::SetEnvironmentVariable("VCIBRIDGE_RPC_TRACE", "1", "Machine")
} else {
    [Environment]::SetEnvironmentVariable("VCIBRIDGE_RPC_TRACE", $null, "Machine")
}

# 5. Start-menu shortcut, and start the tray now in the interactive user's
#    session (an on-demand task: WinRM/installer children can't show a tray).
#    The tray starts the manager (--no-tray) if none is running.
$trayExe = "$inst\x64\vcibridge-tray.exe"
$ws = New-Object -ComObject WScript.Shell
$lnk = $ws.CreateShortcut($shortcut)
$lnk.TargetPath = $trayExe
$lnk.Arguments = "--show"
$lnk.WorkingDirectory = "$inst\x64"
$lnk.Description = "VCI Bridge tray (J2534 connection manager)"
$lnk.Save()
"start-menu shortcut: $shortcut"
Remove-Item "$inst\start-manager.cmd" -ErrorAction SilentlyContinue
$user = (Get-CimInstance Win32_ComputerSystem).UserName
$action = New-ScheduledTaskAction -Execute $trayExe -WorkingDirectory "$inst\x64"
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0
Register-ScheduledTask -TaskName $task -Action $action -Principal $principal -Settings $settings -Force | Out-Null
Start-ScheduledTask -TaskName $task
"started the tray for $user (on-demand task $task, no logon trigger)"
# The manager the tray starts should answer within a few seconds. It doesn't connect
# by itself unless auto_connect is on in Settings (or DAS opens the DLL).
$up = $false
for ($i = 0; $i -lt 15; $i++) {
    Start-Sleep 1
    try { $s = Invoke-RestMethod http://127.0.0.1:25341/api/status -TimeoutSec 2; $up = $true; break } catch {}
}
if ($up) { "manager up: $($s.mode); adapters: " + (($s.adapters | ForEach-Object { $_.label }) -join ", ") } else { "WARNING: manager did not answer on 127.0.0.1:25341" }
"--- registry"
foreach ($b in $keys.Keys) { "$b $newKey -> " + (Get-ItemProperty "HKLM:\$($keys[$b])\$newKey" -ErrorAction SilentlyContinue).FunctionLibrary; "$b $oldKey present: " + (Test-Path "HKLM:\$($keys[$b])\$oldKey") }
