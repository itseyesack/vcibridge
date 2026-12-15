VCI Bridge on Windows: J2534 pass-thru driver, connection manager and tray app
for Bluetooth VCIs (Autel AP200 and AP2500, Topdon TopScan). Windows 10 or later.

Pair the adapter in Windows Bluetooth settings first.

INSTALL (pick one)

1. MSI (simplest): VCI-Bridge-<version>-x64.msi on 64-bit Windows (installs
   the 64-bit and the 32-bit driver; DAS/Xentry are 32-bit),
   VCI-Bridge-<version>-x86.msi on 32-bit Windows. It registers "VCI Bridge",
   sets log folder permissions, and starts the tray without overwriting
   existing third-party app configs (use VCI Bridge's Clients UI to configure
   DAS/Xentry on demand; silent installs via `msiexec /i ... /qn` skip the
   interactive dialog and tray launch).

2. Zip + script (the tested path, and reversible): unzip
   VCI-Bridge-<version>-windows.zip, then in an elevated PowerShell:

       powershell -ExecutionPolicy Bypass -File windows_install.ps1

   It installs to C:\Program Files\VCI Bridge J2534\{x64,x86}, registers the
   driver for both bitnesses, points DAS/Xentry and FORScan at it, retires an old
   "Autel AP200" install (backed up first) and starts the tray.
   Undo:  powershell -ExecutionPolicy Bypass -File windows_install.ps1 -Restore

3. Driver registration only (files already in place, e.g. C:\VciBridge\x64
   and C:\VciBridge\x86):

       powershell -ExecutionPolicy Bypass -File install-driver.ps1 -InstallDir C:\VciBridge
       # Windows VM using the manager on the Mac host:
       powershell -ExecutionPolicy Bypass -File install-driver.ps1 -InstallDir C:\VciBridge -DaemonHost 192.168.64.1:25340
       powershell -ExecutionPolicy Bypass -File install-driver.ps1 -Uninstall

USING IT

- J2534 applications select "VCI Bridge" (one device name for every
  supported adapter; installs before 2026-11-16 called it "VCI Bridge AP200",
  and the installers replace that entry). Loading the driver starts the manager if it
  isn't running, and the manager starts the tray.
- The tray icon (notification area): left-click opens the flyout (adapters,
  connect, pins, settings, log); right-click opens the menu. "VCI Bridge" in
  the Start menu opens the flyout.
- The manager connects the most recently used adapter. Launch at login is off
  by default (tray Settings).
- Logs: C:\ProgramData\VCI Bridge\manager.log (manager) and
  C:\ProgramData\vcibridge.log (driver).

REGISTRY (per bitness; 32-bit apps read HKLM\SOFTWARE\WOW6432Node\...)

    HKLM\SOFTWARE\PassThruSupport.04.04\VCI Bridge
        Name, Vendor, FunctionLibrary (vcibridge.dll), ConfigApplication
        (vcibridge-manager.exe), and protocol DWORDs (CAN, ISO15765, ISO9141,
        ISO14230, J1850VPW, J1850PWM, their _PS variants, plus SW_CAN_PS,
        SW_ISO15765_PS, FT_CAN_PS, FT_ISO15765_PS, FD_CAN_PS and
        FD_ISO15765_PS = 1).

Some scan tools pre-filter on the protocol DWORDs; support is confirmed at
PassThruConnect.
