# 跑一组可对比的基准场景，结果写到 bench-results\<tag>.jsonl
#
# 前置：本地 bench server 已启动（两套都起）：
#   原版 ThreadingHTTPServer（128 线程时自身先打满 ~20-30MB/s，适合和早期结果纵向对比）：
#     python tools/bench_server.py --port 8901 --rate-mbps 0    --latency-ms 0
#     python tools/bench_server.py --port 8902 --rate-mbps 0.32 --latency-ms 20
#     python tools/bench_server.py --port 8903 --rate-mbps 1    --latency-ms 20
#   asyncio 版（每连接独立协程限速，可扛 128+ 并发，用来验证高并发扩容的真实上限）：
#     python tools/bench_server_fast.py --port 8920 --rate-mbps 0    --latency-ms 0
#     python tools/bench_server_fast.py --port 8921 --rate-mbps 0.32 --latency-ms 20
#     python tools/bench_server_fast.py --port 8922 --rate-mbps 1    --latency-ms 20
#
# 分组：-Only local（8901-8903 原版）/ fast（8920-8922 不限速+64M/100M/32M）/
#       small（8921 8MB 小文件冷启动）/ cdn（npmmirror 34MB）/ all（全部）
#
# 用法：
#   .\tools\run_bench.ps1 -Tag baseline
#   .\tools\run_bench.ps1 -Tag after-tail-split -Only local
#   .\tools\run_bench.ps1 -Tag fast-final -Only fast
#   .\tools\run_bench.ps1 -Tag small-final -Only small
#
# 输出列：avg_mbps / peak_mbps / time_s / ttfb_ms / tail_ms（最后 10% 耗时）/
#         tail_avg（最后 10% 平均速度 MB/s）/ samples（每流速度直方图采样数）/ hist（档位:次数）

param(
    [string]$Tag = 'run',
    [string]$Exe = 'C:\dlkit-build\release\dlkit.exe',
    [ValidateSet('all', 'local', 'cdn', 'fast', 'small')]
    [string]$Only = 'all'
)

$ErrorActionPreference = 'Stop'
if (-not (Test-Path $Exe)) { throw "找不到 $Exe，先跑 .\build.ps1 -Enhanced" }

$scenarios = @(
    @{ name = 'local-unlimited-100M-c32'; group = 'local'; url = 'http://127.0.0.1:8901/file.bin?size=104857600'; c = 32; repeat = 2 }
    @{ name = 'local-0.32MBps-64M-c8';    group = 'local'; url = 'http://127.0.0.1:8902/file.bin?size=67108864';  c = 8;  repeat = 2 }
    @{ name = 'local-0.32MBps-64M-c32';   group = 'local'; url = 'http://127.0.0.1:8902/file.bin?size=67108864';  c = 32; repeat = 1 }
    @{ name = 'local-1MBps-100M-c32';     group = 'local'; url = 'http://127.0.0.1:8903/file.bin?size=104857600'; c = 32; repeat = 1 }
    @{ name = 'fast-unlimited-100M-c32';  group = 'fast';  url = 'http://127.0.0.1:8920/file.bin?size=104857600'; c = 32; repeat = 2 }
    @{ name = 'fast-0.32-64M-c8';         group = 'fast';  url = 'http://127.0.0.1:8921/file.bin?size=67108864';  c = 8;  repeat = 2 }
    @{ name = 'fast-0.32-64M-c32';        group = 'fast';  url = 'http://127.0.0.1:8921/file.bin?size=67108864';  c = 32; repeat = 2 }
    @{ name = 'fast-1-100M-c32';          group = 'fast';  url = 'http://127.0.0.1:8922/file.bin?size=104857600'; c = 32; repeat = 2 }
    @{ name = 'fast-0.32-32M-c8';         group = 'fast';  url = 'http://127.0.0.1:8921/file.bin?size=33554432';  c = 8;  repeat = 2 }
    @{ name = 'fast-0.32-8M-c8';          group = 'small'; url = 'http://127.0.0.1:8921/file.bin?size=8388608';   c = 8;  repeat = 2 }
    @{ name = 'fast-0.32-8M-c32';         group = 'small'; url = 'http://127.0.0.1:8921/file.bin?size=8388608';   c = 32; repeat = 2 }
    @{ name = 'cdn-node34M-c32';          group = 'cdn';   url = 'https://registry.npmmirror.com/-/binary/node/v22.11.0/node-v22.11.0-win-x64.zip'; c = 32; repeat = 2 }
    @{ name = 'cdn-node34M-c8';           group = 'cdn';   url = 'https://registry.npmmirror.com/-/binary/node/v22.11.0/node-v22.11.0-win-x64.zip'; c = 8;  repeat = 1 }
)

$root = Split-Path -Parent $PSScriptRoot
$outDir = Join-Path $root 'bench-results'
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$outFile = Join-Path $outDir "$Tag.jsonl"
if (Test-Path $outFile) { Remove-Item $outFile -Force }

$rows = @()
foreach ($s in $scenarios) {
    if ($Only -ne 'all' -and $s.group -ne $Only) { continue }
    Write-Host "== $($s.name)  (-c $($s.c), repeat $($s.repeat))"
    # 注意：dlkit 是 GUI 子系统程序，PowerShell 里直接赋值调用不会等待进程结束
    # （会立刻返回空结果），所以统一用 Start-Process 重定向到文件并 -Wait。
    $oFile = Join-Path $env:TEMP "dlkit-bench-out.txt"
    $eFile = Join-Path $env:TEMP "dlkit-bench-err.txt"
    Remove-Item $oFile, $eFile -ErrorAction SilentlyContinue
    $argList = @('--bench', $s.url, '-c', [string]$s.c, '--repeat', [string]$s.repeat)
    $proc = Start-Process -FilePath $Exe -ArgumentList $argList -RedirectStandardOutput $oFile -RedirectStandardError $eFile -PassThru -Wait -NoNewWindow
    $lines = @()
    foreach ($f in @($oFile, $eFile)) {
        if (Test-Path $f) { $lines += [IO.File]::ReadAllLines($f, [Text.Encoding]::UTF8) }
    }
    if ($lines.Count -eq 0) { Write-Host "  [警告] 没有输出，exit=$($proc.ExitCode)" }
    foreach ($l in $lines) {
        $l = [string]$l
        if ($l -notmatch '^\s*\{') { continue }
        $trimmed = $l.TrimStart()
        $jsonLine = '{"scenario":"' + $s.name + '","tag":"' + $Tag + '",' + $trimmed.Substring(1)
        Add-Content -Path $outFile -Value $jsonLine -Encoding UTF8
        try {
            $o = $l | ConvertFrom-Json
            $rows += [pscustomobject]@{
                scenario = $s.name
                run      = $o.run
                status   = $o.status
                avg_mbps = $o.avg_mbps
                peak_mbps= $o.peak_mbps
                time_s   = [math]::Round($o.time_ms / 1000.0, 2)
                ttfb_ms  = $o.ttfb_ms
                tail_ms  = $o.tail_ms
                tail_avg = $o.tail_avg_mbps
                samples  = $o.flow_samples
                hist     = if ($o.flow_hist) { (($o.flow_hist.PSObject.Properties | ForEach-Object { "$($_.Name):$($_.Value)" }) -join ' ') } else { '' }
                msg      = $o.message
            }
        } catch { Write-Host "  解析失败: $l" }
    }
}

$rows | Format-Table -AutoSize | Out-String -Width 220 | Write-Host
Write-Host "已写入 $outFile"
