<#
.SYNOPSIS
  Measures frame-time stutter and system load while you play, and explains each hitch.

.DESCRIPTION
  Logs frame times with PresentMon plus a once-per-second system timeline (CPU use and clock, interrupt/DPC
  time, busiest processes, memory, disk latency, GPU use, ping to your router and to the internet). After the
  run it lines up every frame over 25 ms with the timeline and ClipBuffer's log, so you can see what was
  happening at each hitch.

.EXAMPLE
  .\perfcheck.ps1 -Label clipbuffer-off -Seconds 600
  .\perfcheck.ps1 -Label clipbuffer-on  -Seconds 600
  .\perfcheck.ps1 -Compare

  Each run adds a row to %LOCALAPPDATA%\ClipBuffer\perf\summary.csv and writes <label>_<time>_hitches.txt and
  _timeline.csv next to the frame-time CSV. PresentMon (Intel, MIT licence) is downloaded once.
#>
param(
    [string]$Process = "Slippi Dolphin.exe",
    [int]$Seconds = 300,
    [string]$Label = "run",
    [int]$HitchMs = 25,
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

$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$csv = Join-Path $dir ("{0}_{1}.csv" -f $Label, $stamp)
$timelineFile = Join-Path $dir ("{0}_{1}_timeline.csv" -f $Label, $stamp)
$hitchFile = Join-Path $dir ("{0}_{1}_hitches.txt" -f $Label, $stamp)
$pmProc = Start-Process $pm -WindowStyle Hidden -PassThru -ArgumentList @(
    "--process_name", "`"$Process`"", "--output_file", "`"$csv`"", "--timed", $Seconds,
    "--terminate_after_timed", "--no_console_stats", "--date_time", "--stop_existing_session")

function Percentile($sorted, $p) {
    if ($sorted.Count -eq 0) { return 0 }
    $i = [math]::Min($sorted.Count - 1, [int][math]::Floor($p * $sorted.Count))
    $sorted[$i]
}
function Avg($l) { if ($l.Count) { [math]::Round(($l | Measure-Object -Average).Average, 1) } else { 0 } }
function Max($l) { if ($l.Count) { [math]::Round(($l | Measure-Object -Maximum).Maximum, 1) } else { 0 } }

$ping = [System.Net.NetworkInformation.Ping]::new()
$gateway = (Get-CimInstance Win32_NetworkAdapterConfiguration -Filter "IPEnabled=true" |
    ForEach-Object { $_.DefaultIPGateway } | Where-Object { $_ -match '^\d+\.\d+\.\d+\.\d+$' } | Select-Object -First 1)
function Ping-Ms($addr) {
    if (-not $addr) { return -1 }
    try { $r = $ping.Send($addr, 400); if ($r.Status -eq 'Success') { [int]$r.RoundtripTime } else { -1 } } catch { -1 }
}

$counters = @(
    '\Processor Information(_Total)\% Processor Time',
    '\Processor Information(_Total)\% Processor Performance',
    '\Processor Information(_Total)\% DPC Time',
    '\Processor Information(_Total)\% Interrupt Time',
    '\Memory\Available MBytes',
    '\Memory\Pages/sec',
    '\PhysicalDisk(_Total)\Avg. Disk sec/Transfer',
    '\Process(*)\% Processor Time',
    '\GPU Engine(*)\Utilization Percentage'
)
$cores = [Environment]::ProcessorCount
$timeline = [System.Collections.Generic.List[object]]::new()
$prevCb = @{}

"Recording $Seconds s for '$Label'. Play now (Ctrl+C stops early and still prints the summary)."
try {
    $end = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $end -and -not $pmProc.HasExited) {
        $gamePids = @(Get-Process -Name $proc -ErrorAction SilentlyContinue | ForEach-Object Id)
        $cb = Get-Process -Name clipbuffer -ErrorAction SilentlyContinue | Select-Object -First 1

        $s = (Get-Counter $counters -ErrorAction SilentlyContinue).CounterSamples
        $now = Get-Date
        $v = @{}
        foreach ($x in ($s | Where-Object { $_.Path -notmatch '\\process\(|gpu engine' })) { $v[($x.Path -replace '^.*\\([^\\]+\\[^\\]+)$', '$1')] = $x.CookedValue }

        $g3d = 0.0; $gAll = 0.0; $c3d = 0.0; $cEnc = 0.0
        foreach ($x in ($s | Where-Object Path -like '*gpu engine*')) {
            if ($x.InstanceName -match '^pid_(\d+)_') {
                $id = [int]$Matches[1]
                $isGame = $gamePids -contains $id
                if ($x.InstanceName -match 'engtype_3D') { $gAll += $x.CookedValue }
                if ($isGame -and $x.InstanceName -match 'engtype_3D') { $g3d += $x.CookedValue }
                elseif ($cb -and $id -eq $cb.Id) {
                    if ($x.InstanceName -match 'engtype_3D') { $c3d += $x.CookedValue }
                    elseif ($x.InstanceName -match 'engtype_Video Codec|engtype_VideoEncode') { $cEnc += $x.CookedValue }
                }
            }
        }

        $top = $s | Where-Object { $_.Path -like '*\process(*' -and $_.InstanceName -notmatch '^(_total|idle)$' } |
            Sort-Object CookedValue -Descending | Select-Object -First 4 |
            ForEach-Object { "{0}:{1:N0}%" -f ($_.InstanceName -replace '#\d+$', ''), ($_.CookedValue / $cores) }

        $cbCpu = 0.0
        if ($cb) {
            $t = $cb.TotalProcessorTime.TotalSeconds
            if ($prevCb.t) { $cbCpu = 100 * ($t - $prevCb.t) / (($now - $prevCb.n).TotalSeconds * $cores) }
            $prevCb = @{ t = $t; n = $now }
        }

        $timeline.Add([pscustomobject][ordered]@{
            Time        = $now.ToString("HH:mm:ss.fff")
            At          = $now
            Cpu         = [math]::Round($v['processor information(_total)\% processor time'], 1)
            CpuClockPct = [math]::Round($v['processor information(_total)\% processor performance'], 0)
            DpcPct      = [math]::Round($v['processor information(_total)\% dpc time'], 2)
            IntPct      = [math]::Round($v['processor information(_total)\% interrupt time'], 2)
            AvailMB     = [math]::Round($v['memory\available mbytes'], 0)
            PagesSec    = [math]::Round($v['memory\pages/sec'], 0)
            DiskMs      = [math]::Round(1000 * $v['physicaldisk(_total)\avg. disk sec/transfer'], 1)
            GpuAll3d    = [math]::Round($gAll, 1)
            Game3d      = [math]::Round($g3d, 1)
            Cb3d        = [math]::Round($c3d, 1)
            CbEnc       = [math]::Round($cEnc, 1)
            CbCpu       = [math]::Round($cbCpu, 2)
            CbMemMB     = if ($cb) { [math]::Round($cb.WorkingSet64 / 1MB, 0) } else { 0 }
            PingRouter  = Ping-Ms $gateway
            PingNet     = Ping-Ms '1.1.1.1'
            Top         = ($top -join ' ')
        })
    }
}
finally {
    if (-not $pmProc.WaitForExit(8000)) { Stop-Process -Id $pmProc.Id -Force; Start-Sleep 1 }
}

$timeline | Select-Object * -ExcludeProperty At | Export-Csv $timelineFile -NoTypeInformation

if (-not (Test-Path $csv)) { "No frames were recorded (is the game presenting frames?)."; return }
$inv = [System.Globalization.CultureInfo]::InvariantCulture
# PresentMon prints a 12-hour clock without AM/PM, so pick the AM/PM reading closest to the timeline.
$ref = if ($timeline.Count) { $timeline[0].At } else { Get-Date }
$rows = Import-Csv $csv | Where-Object { $_.MsBetweenPresents -ne 'NA' } | ForEach-Object {
    $at = [datetime]::Parse(($_.CPUStartDateTime -replace '(\.\d{7})\d*', '$1'), $inv,
        [System.Globalization.DateTimeStyles]'AssumeUniversal,AdjustToUniversal').ToLocalTime()
    while (($at - $ref).TotalHours -lt -6) { $at = $at.AddHours(12) }
    while (($at - $ref).TotalHours -gt 6) { $at = $at.AddHours(-12) }
    [pscustomobject]@{ Ms = [double]$_.MsBetweenPresents; CpuBusy = $_.MsCPUBusy; GpuTime = $_.MsGPUTime; At = $at }
}
$ft = @($rows | ForEach-Object Ms)
if ($ft.Count -lt 10) { "Too few frames recorded."; return }
$sorted = $ft | Sort-Object
$median = Percentile $sorted 0.5
$avg = ($ft | Measure-Object -Average).Average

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
    CpuAvgPct      = Avg @($timeline | ForEach-Object Cpu)
    CpuMaxPct      = Max @($timeline | ForEach-Object Cpu)
    Game3dGpuAvg   = Avg @($timeline | ForEach-Object Game3d)
    CbCpuAvgPct    = Avg @($timeline | ForEach-Object CbCpu)
    Cb3dGpuAvgPct  = Avg @($timeline | ForEach-Object Cb3d)
    CbEncoderPct   = Avg @($timeline | ForEach-Object CbEnc)
    PingNetMax     = Max @($timeline | ForEach-Object PingNet)
    PingLost       = @($timeline | Where-Object PingNet -lt 0).Count
}
$result | Export-Csv $summaryFile -Append -NoTypeInformation

# Hitch report: group frames over the threshold that are within 1.5 s of each other.
$hitches = @($rows | Where-Object { $_.Ms -gt $HitchMs })
$groups = [System.Collections.Generic.List[object]]::new()
foreach ($h in $hitches) {
    $last = if ($groups.Count) { $groups[$groups.Count - 1] } else { $null }
    if ($last -and ($h.At - $last.End).TotalSeconds -lt 1.5) { $last.Frames.Add($h); $last.End = $h.At }
    else { $groups.Add([pscustomobject]@{ Start = $h.At; End = $h.At; Frames = [System.Collections.Generic.List[object]]@($h) }) }
}

$logLines = @()
$logPath = Join-Path $env:APPDATA "ClipBuffer\log.txt"
if (Test-Path $logPath) { $logLines = Get-Content $logPath | Where-Object { $_ -match '^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d ' } }

$med = @{
    Cpu = Avg @($timeline | ForEach-Object Cpu); Dpc = Avg @($timeline | ForEach-Object DpcPct)
    Clock = Avg @($timeline | ForEach-Object CpuClockPct)
}
$out = [System.Collections.Generic.List[string]]::new()
$out.Add("Hitch report for '$Label' (frames over $HitchMs ms; run median $([math]::Round($median,1)) ms)")
$out.Add("Run averages: CPU $($med.Cpu)%, DPC $($med.Dpc)%, clock $($med.Clock)% of base")
$out.Add("Hitch groups: $($groups.Count)")
$out.Add("")
foreach ($g in $groups) {
    $worst = $g.Frames | Sort-Object Ms -Descending | Select-Object -First 1
    $cover = $timeline | Where-Object { $_.At -ge $g.Start.AddSeconds(-0.2) } | Select-Object -First 2
    $out.Add(("--- {0}  {1} frame(s), worst {2:N0} ms (game CPU busy {3} ms, GPU {4} ms)" -f
        $g.Start.ToString("HH:mm:ss.f"), $g.Frames.Count, $worst.Ms, $worst.CpuBusy, $worst.GpuTime))
    foreach ($c in $cover) {
        $out.Add(("    [{0}] CPU {1}%  clock {2}%  DPC {3}%  INT {4}%  avail {5} MB  pages/s {6}  disk {7} ms  GPU3d {8}%  ping router {9} / net {10} ms" -f
            $c.Time, $c.Cpu, $c.CpuClockPct, $c.DpcPct, $c.IntPct, $c.AvailMB, $c.PagesSec, $c.DiskMs, $c.GpuAll3d, $c.PingRouter, $c.PingNet))
        $out.Add("        busiest: $($c.Top)")
    }
    $near = $logLines | Where-Object {
        $t = [datetime]::ParseExact($_.Substring(0, 19), 'yyyy-MM-dd HH:mm:ss', $inv)
        [math]::Abs(($t - $g.Start).TotalSeconds) -le 3
    }
    if ($near) { $near | ForEach-Object { $out.Add("    ClipBuffer log: $_") } }
    $out.Add("")
}
Set-Content $hitchFile $out

""
"=== $Label ==="
$result | Format-List
""
$out | Select-Object -First 60
""
"Frame-time CSV: $csv"
"Timeline:       $timelineFile"
"Hitch report:   $hitchFile"
"Compare runs with: .\perfcheck.ps1 -Compare"
