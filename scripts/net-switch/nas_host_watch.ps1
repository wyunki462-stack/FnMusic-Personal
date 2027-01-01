# FnMusic NAS 域名自动切换
# 规则：网线可直连 NAS（10.10.10.1:5666 可连通）时，把 wyunki-nas.asia 指向 10.10.10.1；
#       否则（网线被拔掉/断开）改回 192.168.3.33（局域网 WiFi 地址）。
# 地址变化时只切换 hosts 并刷新 DNS，不强制结束或重启 FnMusic，避免应用被误杀退出。
# 连续多次探测结果一致后才切换，防止瞬时网络抖动导致地址来回变化。

$ErrorActionPreference = 'SilentlyContinue'
$created = $false
$mutex = New-Object System.Threading.Mutex($true, 'Global\FnMusicNasHostSwitch', [ref]$created)
if (-not $created) { exit 0 }

$hostsPath = Join-Path $env:SystemRoot 'System32\drivers\etc\hosts'
$hostName = 'wyunki-nas.asia'
$wiredIp = '10.10.10.1'
$fallbackIp = '192.168.3.33'
$port = 5666
$probeTimeoutMs = 1000
$confirmations = 3
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
$log = Join-Path $dir 'switch.log'
$stateFile = Join-Path $dir 'current.txt'

function Write-Log([string]$msg) {
    try {
        $line = '[{0}] {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg
        Add-Content -LiteralPath $log -Value $line -Encoding UTF8
        if ((Get-Item -LiteralPath $log).Length -gt 200KB) {
            $tail = Get-Content -LiteralPath $log -Tail 300
            Set-Content -LiteralPath $log -Value $tail -Encoding UTF8
        }
    } catch {}
}

function Test-NasWired {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $task = $client.ConnectAsync($wiredIp, $port)
        if ($task.Wait($probeTimeoutMs) -and $client.Connected) { return $true }
        return $false
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Get-CurrentIp {
    try {
        foreach ($line in [System.IO.File]::ReadAllLines($hostsPath)) {
            if ($line -match ('^\s*([0-9]{1,3}(\.[0-9]{1,3}){3})\s+' + [regex]::Escape($hostName) + '\s*$')) {
                return $Matches[1]
            }
        }
    } catch {}
    return $null
}

function Set-Mapping([string]$ip) {
    $lines = [System.IO.File]::ReadAllLines($hostsPath)
    $out = New-Object System.Collections.Generic.List[string]
    $found = $false
    foreach ($line in $lines) {
        if ($line -match ('^\s*[0-9]{1,3}(\.[0-9]{1,3}){3}\s+' + [regex]::Escape($hostName) + '\s*$')) {
            if (-not $found) {
                $out.Add("$ip $hostName")
                $found = $true
            }
        } else {
            $out.Add($line)
        }
    }
    if (-not $found) {
        if ($out.Count -gt 0 -and $out[$out.Count - 1].Trim() -ne '') { $out.Add('') }
        $out.Add("$ip $hostName")
    }
    $enc = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllLines($hostsPath, $out, $enc)
}

# 初始状态：如果刚启动时映射和实际线路不一致，立刻纠正（不重启应用）。
$state = 'fallback'
if (Test-Path -LiteralPath $stateFile) { $state = (Get-Content -LiteralPath $stateFile -Raw).Trim() }
if ($state -ne 'wired' -and $state -ne 'fallback') { $state = 'fallback' }
Write-Log 'watcher started'
$pendingState = $null
$pendingCount = 0

while ($true) {
    try {
        $wiredUp = Test-NasWired
        $desiredState = if ($wiredUp) { 'wired' } else { 'fallback' }
        $desiredIp = if ($wiredUp) { $wiredIp } else { $fallbackIp }
        $currentIp = Get-CurrentIp
        if ($currentIp -eq $desiredIp -and $state -eq $desiredState) {
            $pendingState = $null
            $pendingCount = 0
        } else {
            if ($desiredState -eq $pendingState) {
                $pendingCount++
            } else {
                $pendingState = $desiredState
                $pendingCount = 1
            }
            if ($pendingCount -ge $confirmations) {
                Set-Mapping $desiredIp
                & ipconfig /flushdns | Out-Null
                Set-Content -LiteralPath $stateFile -Value $desiredState -Encoding ASCII
                $state = $desiredState
                Write-Log ('{0} -> {1} (was {2})' -f $desiredState, $desiredIp, $currentIp)
                $pendingState = $null
                $pendingCount = 0
            }
        }
    } catch {
        Write-Log ('loop error: ' + $_.Exception.Message)
    }
    Start-Sleep -Seconds 5
}