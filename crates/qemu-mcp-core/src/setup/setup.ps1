# Runs inside the guest, from the small disk that `qemu-mcp setup` attaches. Can be
# repeated: every step looks first whether it is needed.
$ErrorActionPreference = 'Continue'
$dir = 'C:\ProgramData\qemu-mcp'
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    Start-Process powershell.exe -Verb RunAs -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit
}

New-Item -ItemType Directory -Force -Path $dir, "$dir\inbox", "$dir\captures", "$dir\jobs" | Out-Null
# What lies here runs as administrator, so programs of a normal user may not put anything beside it.
# Only the folder of the jobs takes new files from them, as folders in ProgramData usually do.
icacls $dir /inheritance:r /grant '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
icacls "$dir\jobs" /grant '*S-1-5-32-545:(CI)(WD,AD,WEA,WA)' '*S-1-3-0:(OI)(CI)(IO)F' | Out-Null
Start-Transcript -Path "$dir\setup.log" -Force | Out-Null
$here = Split-Path -Parent $PSCommandPath

function Step($text) { Write-Output "== $text" }

Step 'virtio serial driver'
$haveDriver = Get-CimInstance Win32_PnPSignedDriver | Where-Object { $_.InfName -and $_.DeviceName -like '*VirtIO Serial*' }
if (-not $haveDriver) {
    $cd = Get-PSDrive -PSProvider FileSystem | ForEach-Object { $_.Root } |
        Where-Object { Test-Path "$($_)vioserial\w11\amd64\vioser.inf" } | Select-Object -First 1
    if ($cd) {
        foreach ($name in 'vioserial', 'Balloon') {
            $inf = Get-ChildItem "$cd$name\w11\amd64\*.inf" | Select-Object -First 1
            # Windows asks whether to trust an unknown publisher, unless its certificate is known.
            $cat = Get-ChildItem "$cd$name\w11\amd64\*.cat" | Select-Object -First 1
            $cert = (Get-AuthenticodeSignature $cat.FullName).SignerCertificate
            if ($cert) {
                $store = New-Object Security.Cryptography.X509Certificates.X509Store 'TrustedPublisher', 'LocalMachine'
                $store.Open('ReadWrite'); $store.Add($cert); $store.Close()
            }
            pnputil.exe /add-driver $inf.FullName /install
        }
    } else {
        winget install --exact --id RedHat.VirtIO --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
    }
} else { 'already there' }

Step 'QEMU guest agent'
if (-not (Get-Service 'QEMU-GA' -ErrorAction SilentlyContinue)) {
    $msi = Get-PSDrive -PSProvider FileSystem | ForEach-Object { "$($_.Root)guest-agent\qemu-ga-x86_64.msi" } |
        Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($msi) {
        $p = Start-Process msiexec.exe -ArgumentList "/i `"$msi`" /qn /norestart" -Wait -PassThru
        "msiexec: $($p.ExitCode)"
    } else { 'no installer found: attach the virtio-win CD' }
}
Set-Service 'QEMU-GA' -StartupType Automatic -ErrorAction SilentlyContinue
Start-Service 'QEMU-GA' -ErrorAction SilentlyContinue

Step 'helper'
# Without the program beside this script, it is the running helper that has started the script.
$isNew = Test-Path "$here\qemu-mcp-guest.exe"
if ($isNew) {
    Stop-ScheduledTask -TaskName 'qemu-mcp helper' -ErrorAction SilentlyContinue
    Get-Process 'qemu-mcp-guest' -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 500
    Copy-Item "$here\qemu-mcp-guest.exe" "$dir\qemu-mcp-guest.exe" -Force
}
$user = [Security.Principal.WindowsIdentity]::GetCurrent().Name
$action = New-ScheduledTaskAction -Execute "$dir\qemu-mcp-guest.exe"
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit 0 `
    -RestartCount 10 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew -Priority 4
Register-ScheduledTask -TaskName 'qemu-mcp helper' -Action $action -Trigger $trigger -Principal $principal `
    -Settings $settings -Force | Out-Null
if ($isNew) { Start-ScheduledTask -TaskName 'qemu-mcp helper' }

Step 'no sleep, lock screen or screen saver'
powercfg.exe /change monitor-timeout-ac 0
powercfg.exe /change standby-timeout-ac 0
powercfg.exe /change hibernate-timeout-ac 0
Set-ItemProperty 'HKCU:\Control Panel\Desktop' ScreenSaveActive '0'
New-Item 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization' -Force | Out-Null
Set-ItemProperty 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization' NoLockScreen 1 -Type DWord

Step 'no restarts by Windows Update'
New-Item 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' -Force | Out-Null
Set-ItemProperty 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' NoAutoUpdate 1 -Type DWord
Set-ItemProperty 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' NoAutoRebootWithLoggedOnUsers 1 -Type DWord

Step 'sign in without a question'
$local = Get-LocalUser -Name $env:USERNAME -ErrorAction SilentlyContinue
if ($local -and -not $local.PasswordRequired) {
    $winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
    Set-ItemProperty $winlogon AutoAdminLogon '1'
    Set-ItemProperty $winlogon DefaultUserName $env:USERNAME
    Set-ItemProperty $winlogon DefaultDomainName $env:COMPUTERNAME
} else { 'the account has a password, so Windows will ask for it after a boot' }

Step 'done'
Stop-Transcript | Out-Null
