<#
.SYNOPSIS
  Build a local release binary of blirp (with embedded web UI) for safe pre-release testing.

.DESCRIPTION
  Builds web/dist and target/release/blirp.exe, verifies the binary responds to --version,
  and prints its SHA-256 so your running blirp app can install it with one click (and one-click rollback).

  Pass -Sandbox to launch the freshly built binary in a throwaway BLIRP_HOME on a random port
  without touching your real ~/.blirp database or live sessions.

  Pass -Install to run `target/release/blirp.exe update --from-local target/release/blirp.exe`,
  which backs up your currently installed binary and atomically installs the local build.
  By default, -Install spawns the updater detached from the caller's process tree/Job Object
  (safe from inside blirp sessions); pass -Foreground alongside -Install to run synchronously.
#>
[CmdletBinding()]
param(
  [switch]$Sandbox,
  [switch]$Install,
  [switch]$SkipBuild,
  [switch]$Foreground
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$BinPath = Join-Path $RepoRoot 'target\release\blirp.exe'

Push-Location $RepoRoot
try {
  if (-not $SkipBuild) {
    Write-Host '==> Building web UI (pnpm -C web build)...' -ForegroundColor Cyan
    pnpm -C web build
    if ($LASTEXITCODE -ne 0) { throw "pnpm -C web build failed ($LASTEXITCODE)" }

    Write-Host '==> Building release daemon (cargo build --release -p blirp)...' -ForegroundColor Cyan
    cargo build --release -p blirp
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p blirp failed ($LASTEXITCODE)" }
  }

  if (-not (Test-Path $BinPath)) {
    throw "Release binary not found at $BinPath"
  }

  $VerOut = (& $BinPath --version).Trim()
  if ($LASTEXITCODE -ne 0 -or -not $VerOut.StartsWith('blirp ')) {
    throw "Pre-flight --version check failed: $VerOut"
  }
  $Hash = (Get-FileHash -Algorithm SHA256 -Path $BinPath).Hash.ToLowerInvariant()
  $ShortHash = $Hash.Substring(0, 7)

  Write-Host ""
  Write-Host "Ready: $VerOut (sha256: $ShortHash)" -ForegroundColor Green
  Write-Host "Binary: $BinPath"

  if ($Sandbox) {
    $SandboxHome = Join-Path ([System.IO.Path]::GetTempPath()) ("blirp-sandbox-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
    New-Item -ItemType Directory -Path $SandboxHome -Force | Out-Null
    Write-Host ""
    Write-Host "==> Starting isolated sandbox daemon in $SandboxHome (Ctrl+C to stop)..." -ForegroundColor Yellow
    Write-Host "    Real ~/.blirp and active sessions are NOT touched."
    $env:BLIRP_HOME = $SandboxHome
    $env:BLIRP_LOOPBACK_ONLY = '1'
    & $BinPath daemon --port 0
    return
  }

  if ($Install) {
    Write-Host ""
    if ($Foreground) {
      Write-Host '==> Installing local build with automatic rollback backup...' -ForegroundColor Cyan
      & $BinPath update --from-local $BinPath
      if ($LASTEXITCODE -ne 0) { throw "blirp update --from-local failed ($LASTEXITCODE)" }
      return
    }

    Write-Host '==> Spawning detached local updater (safe from inside blirp sessions)...' -ForegroundColor Cyan
    $cmdLine = "`"$BinPath`" update --from-local `"$BinPath`""
    $envBlock = [string[]](Get-ChildItem Env: | ForEach-Object { "$($_.Name)=$($_.Value)" })
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -Namespace root/cimv2 -Property @{
      ShowWindow = [uint16]0
      EnvironmentVariables = $envBlock
    } -ClientOnly
    $res = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
      CommandLine = $cmdLine
      CurrentDirectory = $RepoRoot
      ProcessStartupInformation = $startup
    }
    if ($null -eq $res -or $res.ReturnValue -ne 0) {
      throw "Failed to spawn detached updater via Win32_Process.Create (ReturnValue=$($res.ReturnValue)). Run from an external terminal with -Install -Foreground."
    }
    Write-Host "Detached updater started (PID $($res.ProcessId))." -ForegroundColor Green
    Write-Host "The daemon will stop, swap blirp.exe, and restart shortly. Check ~/.blirp/logs/update.log and ~/.blirp/runtime.json."
    return
  }

  Write-Host ""
  Write-Host "Next steps:"
  Write-Host "  1. In blirp -> Settings -> About -> Local dev build, set path to: $RepoRoot"
  Write-Host "     Then click 'Install local build' (or click the top banner)."
  Write-Host "  2. Or preview safely in isolation:  .\scripts\local-stage.ps1 -Sandbox -SkipBuild"
  Write-Host "  3. Or bootstrap from CLI right now: .\scripts\local-stage.ps1 -Install -SkipBuild"
}
finally {
  Pop-Location
}
