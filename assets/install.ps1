# Copies ClipBuffer to %LOCALAPPDATA%\Programs\ClipBuffer, creates Start Menu + Desktop shortcuts
# and tries to pin it to the taskbar. Works from the release zip (exe next to this script) or from
# the project folder after `cargo build --release`.
$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot 'clipbuffer.exe'
if (-not (Test-Path $source)) { $source = Join-Path (Split-Path $PSScriptRoot -Parent) 'target\release\clipbuffer.exe' }
if (-not (Test-Path $source)) { throw 'clipbuffer.exe not found next to this script or in target\release.' }
$dest = Join-Path $env:LOCALAPPDATA 'Programs\ClipBuffer'
New-Item -ItemType Directory $dest -Force | Out-Null

Get-Process clipbuffer -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.Id -Force }
Start-Sleep -Milliseconds 500
Copy-Item $source $dest -Force
$exe = Join-Path $dest 'clipbuffer.exe'

$shell = New-Object -ComObject WScript.Shell
$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\ClipBuffer.lnk'
foreach ($path in $startMenu, (Join-Path ([Environment]::GetFolderPath('Desktop')) 'ClipBuffer.lnk')) {
    $lnk = $shell.CreateShortcut($path)
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $dest
    $lnk.IconLocation = "$exe,0"
    $lnk.Description = 'ClipBuffer instant replay (opens Settings if already running)'
    $lnk.Save()
}

# Pinning is not officially scriptable on Windows 10; this verb works on some builds only.
$pinned = $false
try {
    $item = (New-Object -ComObject Shell.Application).Namespace((Split-Path $startMenu)).ParseName('ClipBuffer.lnk')
    $verb = $item.Verbs() | Where-Object { $_.Name.Replace('&', '') -match 'taskbar' -and $_.Name -notmatch 'npin|from' } | Select-Object -First 1
    if ($verb) { $verb.DoIt(); $pinned = $true }
} catch {}
"Installed: $exe"
"Pinned to taskbar automatically: $pinned"
Start-Process $exe
