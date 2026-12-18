<#
.SYNOPSIS
    Bounded stage runner + frame-latency capture template for nvdriver-windows
    live-test stages (see tools/perf/README.md and target/agent-notes/live-test-plan.md).

.DESCRIPTION
    Records stage metadata (UTC time, repo commit, .sys SHA-256), optionally runs a
    workload command under a HARD timeout, optionally captures an ETW kernel trace
    (default provider Microsoft-Windows-DxgKrnl) for later present/flip analysis,
    and appends one JSON line per stage to a stage log.

    TEMPLATE ONLY: run inside the disposable test environment (Tier-A VFIO VM or the
    user-approved Tier-B window), elevated, with KDNET/WinDbg attached. This script
    makes no driver, bcdedit, signing, or PCI changes itself. On ANY bugcheck/TDR/
    timeout: capture the dump + WinDbg trace FIRST, record the failure in the stage
    log, and stop (AGENTS.md section 2).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File tools\perf\capture_frame_latency.ps1 `
      -Tier A -Stage 2 -Workload "C:\vk\vkcube.exe" -TimeoutSeconds 120 -OutDir .\perf-out
#>
[CmdletBinding()]
param(
    [ValidateSet('A', 'B')]
    [string]$Tier = 'A',

    [Parameter(Mandatory = $true)]
    [string]$Stage,                       # '0'..'4', '3a'..'3d'

    [string]$Workload = '',               # optional command line to run bounded
    [int]$TimeoutSeconds = 120,           # hard bound on the workload
    [string]$EtwProvider = '',           # e.g. 'Microsoft-Windows-DxgKrnl'; '' = no ETW
    [string]$OutDir = '.',
    [string]$StageLog = ''                # default: <OutDir>\stage-log.jsonl
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($StageLog)) {
    $StageLog = Join-Path $OutDir 'stage-log.jsonl'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$Commit = ''
$git = Get-Command git -ErrorAction SilentlyContinue
if ($git) {
    $Commit = (& git -C $RepoRoot rev-parse HEAD 2>$null).Trim()
}

$SysPath = Join-Path $RepoRoot 'target\wddm\nvdriver_wddm.sys'
$SysSha = ''
if (Test-Path $SysPath) {
    $SysSha = (Get-FileHash -Algorithm SHA256 $SysPath).Hash
}

# Echo the values that MUST be pasted into HANDOFF.md before loading the driver.
Write-Host "HANDOFF pre-load record: commit=$Commit sys_sha256=$SysSha"

$record = [ordered]@{
    utc        = (Get-Date).ToUniversalTime().ToString('o')
    tier       = $Tier
    stage      = $Stage
    commit     = $Commit
    sys_sha256 = $SysSha
    workload   = $Workload
    timeout_s  = $TimeoutSeconds
    etw        = $EtwProvider
    exit_code  = $null
    result     = 'not-run'
    notes      = ''
}

$etlPath = Join-Path $OutDir ("stage-{0}-{1}.etl" -f $Stage, (Get-Date -Format 'yyyyMMdd-HHmmss'))
$traceName = "nvperf-$Stage-$(Get-Random -Minimum 1000 -Maximum 9999)"
$traceStarted = $false

if ($EtwProvider) {
    # Bounded ETW kernel trace; stopped again below in the finally block.
    & logman create $traceName -pn $EtwProvider -o $etlPath -ets | Out-Null
    if ($LASTEXITCODE -eq 0) { $traceStarted = $true }
}

try {
    if ($Workload) {
        Write-Host "Running workload bounded to ${TimeoutSeconds}s: $Workload"
        $job = Start-Process -FilePath 'cmd.exe' `
            -ArgumentList "/c $Workload" -PassThru -WindowStyle Hidden
        $exited = $job.WaitForExit($TimeoutSeconds * 1000)
        if (-not $exited) {
            # Hard timeout: kill the workload tree and record a timeout stop.
            try { Stop-Process -Id $job.Id -Force -ErrorAction SilentlyContinue } catch {}
            $record.exit_code = $null
            $record.result = 'timeout'
            $record.notes = 'hard timeout reached; capture dump + WinDbg trace FIRST, then stop (AGENTS.md)'
            Write-Warning "TIMEOUT after ${TimeoutSeconds}s — stop condition. Capture dump + trace first."
        } else {
            $record.exit_code = $job.ExitCode
            $record.result = if ($job.ExitCode -eq 0) { 'pass' } else { 'fail' }
        }
    } else {
        $record.result = 'metadata-only'
    }
} finally {
    if ($traceStarted) {
        & logman stop $traceName -ets | Out-Null
        Write-Host "ETW trace written to $etlPath (convert to present records before parsing)"
    }
    $record | ConvertTo-Json -Compress | Add-Content -Path $StageLog -Encoding UTF8
    Write-Host "Stage record appended to $StageLog"
}
