<#
.SYNOPSIS
  Measures frame-time stutter and CPU/GPU load while you play, so you can compare runs with and without
  ClipBuffer (or with each capture method).

.EXAMPLE
  .\perfcheck.ps1 -Label "clipbuffer-off" -Seconds 600
  .\perfcheck.ps1 -Label "clipbuffer-duplication" -Seconds 600
  .\perfcheck.ps1 -Compare

  Start the script, switch to the game and play normally. Each run adds a row to
  %LOCALAPPDATA%\ClipBuffer\perf\summary.csv; -Compare prints all rows side by side.
  PresentMon (Intel, MIT licence) is downloaded once to %LOCALAPPDATA%\ClipBuffer\perf.
#>
param(
    [string]$Process = "Slippi Dolphin.exe",
    [int]$Seconds = 300,
    [string]$Label = "run",
    [switch]$Compare
)

$ErrorActionPreference = "Stop"
$dir = Join-Path $env:LOCALAPPDATA "ClipBuffer\perf"
New-Item -ItemType Directory -Force $dir | Out-Null
$summaryFile = Join-Path $dir "summary.csv"

if ($Compare) {
    if (-not (Test-Path $summaryFile)) { "No runs recorded yet."; return }
    Import-Csv $summaryFile | Format-Table -AutoSize -Wrap
    return
}

$pm = Join-Path $dir "PresentMon.exe"
if (-not (Test-Path $pm)) {
    "Downloading PresentMon (one time)..."
    $rel = Invoke-RestMethod "https://api.github.com/repos/GameTechDev/PresentMon/releases/latest"
    $asset = $rel.assets | Where-Object { $_.name -match '^PresentMon-.*-x64\.exe$' } | Select-Object -First 1
    Invoke-WebRequest $asset.browser_download_url -OutFile $pm
}

$proc = $Process -replace '\.exe$', ''
"Waiting for $Process to be running..."
while (-not (Get-Process -Name $proc -ErrorAction SilentlyContinue)) { Start-Sleep 2 }

$csv = Join-Path $dir ("{0}_{1}.csv" -f $Label, (Get-Date -Format "yyyyMMdd-HHmmss"))
$pmProc = Start-Process $pm -WindowStyle Hidden -PassThru -ArgumentList @(
    "--process_name", "`"$Process`"", "--output_file", "`"$csv`"", "--timed", $Seconds,
    "--terminate_after_timed", "--no_console_stats", "--stop_existing_session")

function Percentile($sorted, $p) {
    if ($sorted.Count -eq 0) { return 0 }
    $i = [math]::Min($sorted.Count - 1, [int][math]::Floor($p * $sorted.Count))
    $sorted[$i]
}

$cpu = [System.Collections.Generic.List[double]]::new()
$gameGpu = [System.Collections.Generic.List[double]]::new()
$cbGpu = [System.Collections.Generic.List[double]]::new()
$cbEnc = [System.Collections.Generic.List[double]]::new()
$cbCpu = [System.Collections.Generic.List[double]]::new()
$cbMem = [System.Collections.Generic.List[double]]::new()
$cores = [Environment]::ProcessorCount
$prev = @{}

"Recording $Seconds s for '$Label'. Play now (Ctrl+C stops early and still prints the summary)."
try {
    $end = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $end -and -not $pmProc.HasExited) {
        $gamePids = @(Get-Process -Name $proc -ErrorAction SilentlyContinue | ForEach-Object Id)
        $cb = Get-Process -Name clipbuffer -ErrorAction SilentlyContinue | Select-Object -First 1

        $s = (Get-Counter '\Processor(_Total)\% Processor Time', '\GPU Engine(*)\Utilization Percentage' -ErrorAction SilentlyContinue).CounterSamples
        $cpu.Add(($s | Where-Object Path -like '*processor(_total)*').CookedValue)
        $g = 0.0; $c = 0.0; $e = 0.0
        foreach ($x in ($s | Where-Object Path -like '*gpu engine*')) {
            if ($x.InstanceName -match '^pid_(\d+)_') {
                $id = [int]$Matches[1]
                if ($gamePids -contains $id -and $x.InstanceName -match 'engtype_3D') { $g += $x.CookedValue }
                elseif ($cb -and $id -eq $cb.Id) {
                    if ($x.InstanceName -match 'engtype_3D') { $c += $x.CookedValue }
                    elseif ($x.InstanceName -match 'engtype_Video Codec|engtype_VideoEncode') { $e += $x.CookedValue }
                }
            }
        }
        $gameGpu.Add($g); $cbGpu.Add($c); $cbEnc.Add($e)

        if ($cb) {
            $t = $cb.TotalProcessorTime.TotalSeconds; $now = Get-Date
            if ($prev.t) { $cbCpu.Add(100 * ($t - $prev.t) / (($now - $prev.n).TotalSeconds * $cores)) }
            $prev = @{ t = $t; n = $now }
            $cbMem.Add($cb.WorkingSet64 / 1MB)
        }
    }
}
finally {
    if (-not $pmProc.WaitForExit(8000)) { Stop-Process -Id $pmProc.Id -Force; Start-Sleep 1 }
}

if (-not (Test-Path $csv)) { "No frames were recorded (is the game presenting frames?)."; return }
$rows = Import-Csv $csv
$ft = @($rows | ForEach-Object { $_.MsBetweenPresents } | Where-Object { $_ -ne 'NA' } | ForEach-Object { [double]$_ })
if ($ft.Count -lt 10) { "Too few frames recorded."; return }
$sorted = $ft | Sort-Object
$median = Percentile $sorted 0.5
$avg = ($ft | Measure-Object -Average).Average
$avgOf = { param($l) if ($l.Count) { [math]::Round(($l | Measure-Object -Average).Average, 1) } else { 0 } }
$maxOf = { param($l) if ($l.Count) { [math]::Round(($l | Measure-Object -Maximum).Maximum, 1) } else { 0 } }

$result = [pscustomobject][ordered]@{
    Label          = $Label
    Seconds        = $Seconds
    Frames         = $ft.Count
    AvgFps         = [math]::Round(1000 / $avg, 1)
    MedianMs       = [math]::Round($median, 2)
    P99Ms          = [math]::Round((Percentile $sorted 0.99), 2)
    P999Ms         = [math]::Round((Percentile $sorted 0.999), 2)
    WorstMs        = [math]::Round($sorted[-1], 1)
    SpikesOver1_5x = @($ft | Where-Object { $_ -gt $median * 1.5 }).Count
    Over25ms       = @($ft | Where-Object { $_ -gt 25 }).Count
    Over50ms       = @($ft | Where-Object { $_ -gt 50 }).Count
    CpuAvgPct      = & $avgOf $cpu
    CpuMaxPct      = & $maxOf $cpu
    Game3dGpuAvg   = & $avgOf $gameGpu
    CbCpuAvgPct    = & $avgOf $cbCpu
    Cb3dGpuAvgPct  = & $avgOf $cbGpu
    CbEncoderPct   = & $avgOf $cbEnc
    CbMemMB        = & $maxOf $cbMem
}
$result | Export-Csv $summaryFile -Append -NoTypeInformation

""
"=== $Label ==="
$result | Format-List
"Frame-time CSV: $csv"
"Compare runs with: .\perfcheck.ps1 -Compare"
"Cb3dGpu competes with the game; CbEncoder is the separate hardware encoder block.`n" +
"Smooth play looks like: P99 close to the median, and few or no spikes/Over25ms."
