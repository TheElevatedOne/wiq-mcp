$ErrorActionPreference = 'SilentlyContinue'
"== System"
$os = Get-CimInstance Win32_OperatingSystem
"$($os.Caption) $($os.Version), started $($os.LastBootUpTime)"
Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name): $($_.CurrentHorizontalResolution)x$($_.CurrentVerticalResolution), driver $($_.DriverVersion)" }
Get-PSDrive -PSProvider FileSystem | Where-Object Used | ForEach-Object { '{0}: {1:n1} GB free of {2:n1}' -f $_.Name, ($_.Free / 1GB), (($_.Used + $_.Free) / 1GB) }
""
"== Programs"
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' |
    Where-Object DisplayName | Sort-Object DisplayName -Unique | ForEach-Object { "$($_.DisplayName)  $($_.DisplayVersion)" }
""
"== Drivers that are not from Microsoft"
Get-CimInstance Win32_PnPSignedDriver | Where-Object { $_.DriverProviderName -and $_.DriverProviderName -ne 'Microsoft' } |
    ForEach-Object { "$($_.DeviceName)  $($_.DriverProviderName)  $($_.DriverVersion)" }
""
"== Services that are not from Windows"
Get-CimInstance Win32_Service | Where-Object { $_.PathName -and $_.PathName -notlike '*\Windows\*' } |
    ForEach-Object { "$($_.Name)  $($_.State)  $($_.PathName)" }
""
"== Tools"
foreach ($tool in 'winget', 'pwsh', 'python', 'node', 'git', 'claude', 'pktmon') {
    $path = (Get-Command $tool | Select-Object -First 1).Source
    "$tool`: $(if ($path) { $path } else { 'no' })"
}
"USBPcap: $(Test-Path "$env:ProgramFiles\USBPcap\USBPcapCMD.exe")"
exit 0
