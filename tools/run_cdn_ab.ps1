# 真实 CDN ≥100MB A/B 基准：两个 exe 交替运行，结果写到 bench-results\<Out>
#
# 默认场景：npmmirror 上的 Electron 33.0.0 Windows 压缩包（115,011,581 字节，~110MB，
# registry.npmmirror.com 302 跳到 cdn.npmmirror.com，支持 Range + ETag + Last-Modified）：
#   - cdn-electron110M-c32：32 路，--repeat 2（第二轮在同一进程内，验证最终跳转地址缓存）
#   - cdn-electron110M-c8 ：8 路，--repeat 1
#
# 用法：
#   .\tools\run_cdn_ab.ps1 -ExeA "$env:TEMP\dlkit-s3-v3.exe" -NameA baseline `
#                          -ExeB "$env:TEMP\dlkit-a23-2.exe" -NameB new `
#                          -Rounds 5 -Tag a1-cdn-100m
param(
    [Parameter(Mandatory=$true)][string]$ExeA,
    [string]$NameA = 'baseline',
    [Parameter(Mandatory=$true)][string]$ExeB,
    [string]$NameB = 'new',
    [int]$Rounds = 5,
    [string]$Tag = 'a1-cdn-100m',
    [string]$Url = 'https://registry.npmmirror.com/-/binary/electron/33.0.0/electron-v33.0.0-win32-x64.zip',
    [string]$Out = ''
)
$ErrorActionPreference = 'Stop'
if (-not (Test-Path $ExeA)) { throw "missing $ExeA" }
if (-not (Test-Path $ExeB)) { throw "missing $ExeB" }
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Out) { $Out = Join-Path $repo "bench-results\$Tag.jsonl" }
$scenarios = @(
    @{ name = 'cdn-electron110M-c32'; url = $Url; c = 32; repeat = 2 }
    @{ name = 'cdn-electron110M-c8';  url = $Url; c = 8;  repeat = 1 }
)
if (Test-Path $Out) { Remove-Item $Out -Force }
# PowerShell 5.1 的 Add-Content -Encoding UTF8 会写 BOM，JSONL 里带 BOM 会导致
# Python json.loads 报错；统一用无 BOM 的 UTF-8 追加
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$script:rows = @()
function Run-One($exe, $name, $round, $s) {
    $oFile = Join-Path $env:TEMP "cdn-ab-out.txt"
    $eFile = Join-Path $env:TEMP "cdn-ab-err.txt"
    Remove-Item $oFile, $eFile -ErrorAction SilentlyContinue
    $argList = @('--bench', $s.url, '-c', [string]$s.c, '--repeat', [string]$s.repeat)
    $proc = Start-Process -FilePath $exe -ArgumentList $argList -RedirectStandardOutput $oFile -RedirectStandardError $eFile -PassThru -Wait -NoNewWindow
    $n = 0
    foreach ($l in ([IO.File]::ReadAllLines($oFile, [Text.Encoding]::UTF8) + [IO.File]::ReadAllLines($eFile, [Text.Encoding]::UTF8))) {
        if ($l -notmatch '^\s*\{') { continue }
        $trim = $l.Trim()
        $rec = '{"scenario":"' + $s.name + '","exe":"' + $name + '","round":' + $round + ',' + $trim.Substring(1)
        [IO.File]::AppendAllText($Out, $rec + "`r`n", $utf8NoBom)
        $script:rows += ($rec | ConvertFrom-Json)
        $n++
    }
    if ($n -eq 0) { Write-Host "  [warn] no output from $name round $round $($s.name) exit=$($proc.ExitCode)" }
    return $n
}
for ($r = 1; $r -le $Rounds; $r++) {
    # 奇偶轮换运行顺序，抵消 CDN 缓存/时段波动
    if ($r % 2 -eq 1) {
        $order = @(@($ExeA, $NameA), @($ExeB, $NameB))
    } else {
        $order = @(@($ExeB, $NameB), @($ExeA, $NameA))
    }
    foreach ($pair in $order) {
        foreach ($s in $scenarios) {
            $sw = [Diagnostics.Stopwatch]::StartNew()
            Run-One $pair[0] $pair[1] $r $s | Out-Null
            $sw.Stop()
            Write-Host ("round {0} {1} {2} done in {3:n1}s" -f $r, $pair[1], $s.name, $sw.Elapsed.TotalSeconds)
        }
    }
}
# 汇总：每个场景 × exe × run 取中位数
$rows = $script:rows
$groups = $rows | Group-Object scenario, exe, run | Sort-Object Name
Write-Host ""
Write-Host ("{0,-26} {1,-10} {2,-5} {3,8} {4,10} {5,10} {6,10} {7,10}" -f 'scenario', 'exe', 'run', 'n', 'med_avg', 'med_time', 'med_tail', 'med_ttfb')
foreach ($g in $groups) {
    $avg = @($g.Group | ForEach-Object { [double]$_.avg_mbps } | Sort-Object)
    $time = @($g.Group | ForEach-Object { [double]$_.time_ms } | Sort-Object)
    $tail = @($g.Group | Where-Object { $_.PSObject.Properties['tail_avg_mbps'] } | ForEach-Object { [double]$_.tail_avg_mbps } | Sort-Object)
    $ttfb = @($g.Group | ForEach-Object { [double]$_.ttfb_ms } | Sort-Object)
    $med = { param($a) if ($a.Count -eq 0) { 0 } else { $a[[int][math]::Floor($a.Count / 2)] } }
    $first = $g.Group[0]
    $run = ($g.Group | Select-Object -ExpandProperty run -Unique) -join ','
    Write-Host ("{0,-26} {1,-10} {2,-5} {3,8} {4,10:n2} {5,10:n0} {6,10:n2} {7,10:n0}" -f `
        $first.scenario, $first.exe, $run, $g.Count, (& $med $avg), (& $med $time), (& $med $tail), (& $med $ttfb))
}
Write-Host ""
Write-Host "raw: $Out"
