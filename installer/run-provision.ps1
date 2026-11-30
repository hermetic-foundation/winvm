$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
try {
    $global:LASTEXITCODE = 0
    & (Join-Path $PSScriptRoot 'provision.ps1')
    if (-not $?) { throw 'Provisioning script failed.' }
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    exit 0
} catch {
    Write-Error -ErrorRecord $_ -ErrorAction Continue
    exit 1
}
