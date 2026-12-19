# Time of one process start, serial, n times each: git through Git for Windows' cmd\git.exe
# (the one on PATH in CI), the git.exe it starts, and a program that is not git.
param([string]$label)
$ErrorActionPreference = 'Stop'
$wrapper = (Get-Command git).Source
$root = Split-Path (Split-Path $wrapper)
Get-ChildItem $root -Recurse -Filter git.exe -Depth 3 | ForEach-Object { 'found ' + $_.FullName }
$inner = (Get-ChildItem $root -Recurse -Filter git.exe -Depth 3 |
  Where-Object { $_.FullName -match '\\(mingw64|ucrt64|clang64)\\bin\\git\.exe$' } | Select-Object -First 1).FullName
$bin = Join-Path $root 'bin\git.exe'
$n = 200
function Time([string]$what, [scriptblock]$body) {
  $t = Measure-Command { 1..$n | ForEach-Object $body }
  '{0,-8} {1,-34} {2,7:N1} ms' -f $label, $what, ($t.TotalMilliseconds / $n)
}
$repo = Join-Path $env:RUNNER_TEMP "spawn-$label"
& $wrapper init -q $repo
& $wrapper -C $repo -c user.name=a -c user.email=a@b commit -q --allow-empty -m x
Time 'cmd /c exit'                 { cmd /c exit }
Time 'cmd\git.exe --version'       { & $wrapper --version > $null }
if ($inner) { Time "$($inner.Substring($root.Length+1)) --version" { & $inner --version > $null } }
Time 'bin\git.exe --version'       { & $bin --version > $null }
Time 'git rev-parse HEAD'          { & $wrapper -C $repo rev-parse HEAD > $null }
Time 'git status'                  { & $wrapper -C $repo status --porcelain > $null }
$i = 0
Time 'git init (new dir)'          { $script:i++; & $wrapper init -q (Join-Path $env:RUNNER_TEMP "init-$label-$script:i") }
