# Logs ping to the router and two internet hosts once a second, plus NIC throughput and CPU,
# then reports spikes and whether they hit the router (local) or only the internet (ISP side).
param([int]$Seconds = 1800, [string]$Label = 'net', [int]$SpikeMs = 60, [string[]]$Hosts)
$dir = Join-Path $env:LOCALAPPDATA 'ClipBuffer\perf'
New-Item -ItemType Directory -Force $dir | Out-Null
$gw = (Get-NetIPConfiguration | Where-Object IPv4DefaultGateway | Select-Object -First 1).IPv4DefaultGateway.NextHop
if (-not $Hosts) { $Hosts = @($gw, '1.1.1.1', '8.8.8.8') }
$stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
$csv = Join-Path $dir "${Label}_$stamp.csv"
$nic = (Get-NetAdapter | Where-Object Status -eq 'Up' | Select-Object -First 1).InterfaceDescription -replace '[\(\)#]', '[$0]'
$rows = New-Object System.Collections.Generic.List[object]
$ping = @($Hosts | ForEach-Object { New-Object System.Net.NetworkInformation.Ping })
$end = (Get-Date).AddSeconds($Seconds)
$next = Get-Date
while ((Get-Date) -lt $end) {
    $r = [ordered]@{ Time = (Get-Date -Format 'HH:mm:ss') }
    for ($i = 0; $i -lt $Hosts.Count; $i++) {
        try { $p = $ping[$i].Send($Hosts[$i], 1000); $r["ms_$($Hosts[$i])"] = if ($p.Status -eq 'Success') { $p.RoundtripTime } else { -1 } }
        catch { $r["ms_$($Hosts[$i])"] = -1 }
    }
    try {
        $c = (Get-Counter "\Network Interface(*)\Bytes Total/sec", '\Processor(_Total)\% Processor Time' -ErrorAction Stop).CounterSamples
        $r.KBps = [int](($c | Where-Object Path -like '*bytes total*' | Measure-Object CookedValue -Sum).Sum / 1KB)
        $r.Cpu = [int]($c | Where-Object Path -like '*processor time*').CookedValue
    } catch { $r.KBps = 0; $r.Cpu = 0 }
    $rows.Add([pscustomobject]$r)
    $next = $next.AddSeconds(1)
    $d = ($next - (Get-Date)).TotalMilliseconds
    if ($d -gt 0) { Start-Sleep -Milliseconds ([int]$d) } else { $next = Get-Date }
}
$rows | Export-Csv $csv -NoTypeInformation
$out = @("Net check '$Label': $($rows.Count) samples")
foreach ($h in $Hosts) {
    $v = @($rows | ForEach-Object { [int]$_."ms_$h" })
    $ok = @($v | Where-Object { $_ -ge 0 } | Sort-Object)
    $lost = ($v | Where-Object { $_ -lt 0 }).Count
    $out += "{0,-14} median {1} ms  p99 {2} ms  max {3} ms  lost {4}  spikes>{5}ms {6}" -f $h, $ok[[int]($ok.Count / 2)], $ok[[int]($ok.Count * 0.99)], $ok[-1], $lost, $SpikeMs, ($v | Where-Object { $_ -gt $SpikeMs }).Count
}
$out += ''
$out += "Spike times (any host > $SpikeMs ms or lost):"
foreach ($row in $rows) {
    $bad = @($Hosts | Where-Object { [int]$row."ms_$_" -gt $SpikeMs -or [int]$row."ms_$_" -lt 0 })
    if ($bad) { $out += "{0}  {1}   {2} KB/s  cpu {3}%" -f $row.Time, (($Hosts | ForEach-Object { "$_=$($row."ms_$_")" }) -join '  '), $row.KBps, $row.Cpu }
}
$out | Set-Content (Join-Path $dir "${Label}_$stamp.txt")
