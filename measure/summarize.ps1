# Summary of a shim log: number of git processes, time inside them, and by first argument.
param([string]$log)
$rows = Get-Content $log | ForEach-Object {
  $f = $_ -split ' '
  [pscustomobject]@{ ms = ([double]$f[1] - [double]$f[0]) / 1000; cmd = $f[2] }
}
'{0}: {1} processes, {2:N1} s inside git, {3:N1} ms each' -f $log, $rows.Count,
  (($rows | Measure-Object ms -Sum).Sum / 1000), (($rows | Measure-Object ms -Average).Average)
$rows | Group-Object cmd | Sort-Object Count -Descending | Select-Object -First 12 |
  ForEach-Object { '{0,7} {1,8:N1} ms avg  {2}' -f $_.Count, (($_.Group | Measure-Object ms -Average).Average), $_.Name }
