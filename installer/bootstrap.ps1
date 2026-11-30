param([switch]$Stage)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$state = 'C:\ProgramData\winvm'
$transcribing = $false

function Invoke-CheckedProcess {
    param([string]$FilePath, [string]$Arguments, [int[]]$SuccessCodes = @(0))
    Write-Output "Running $FilePath"
    $process = Start-Process -FilePath $FilePath -ArgumentList $Arguments -Wait -PassThru -NoNewWindow
    if ($SuccessCodes -notcontains $process.ExitCode) {
        throw "$FilePath failed with exit code $($process.ExitCode)."
    }
    if ($process.ExitCode -eq 3010) {
        Write-Output 'The installer reported a pending restart.'
    }
}

try {
    New-Item -ItemType Directory -Path $state -Force | Out-Null
    & "$env:SystemRoot\System32\icacls.exe" $state '/inheritance:r' '/grant:r' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not restrict access to provisioning logs.' }
    Remove-Item -LiteralPath "$state\provisioned", "$state\provision-error" -Force -ErrorAction SilentlyContinue
    Start-Transcript -LiteralPath "$state\bootstrap.log" -Append | Out-Null
    $transcribing = $true
    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    if ($identity.User.Value -ne 'S-1-5-18') { throw 'Bootstrap must run as SYSTEM.' }
    if (-not [Environment]::Is64BitProcess) { throw 'Bootstrap requires 64-bit PowerShell.' }

    $answerDisks = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType = 5' | Where-Object { $_.VolumeName -eq 'WINVM' })
    if ($answerDisks.Count -ne 1) { throw 'Exactly one attached answer CD must be labeled WINVM.' }
    $answerRoot = $answerDisks[0].DeviceID + '\'
    if ($PSScriptRoot.TrimEnd('\') -ine $answerRoot.TrimEnd('\')) { throw 'Bootstrap must run from the WINVM answer CD.' }
    if ($Stage) {
        $scripts = Join-Path $env:SystemRoot 'Setup\Scripts'
        New-Item -ItemType Directory -Path $scripts -Force | Out-Null
        $source = Join-Path $answerRoot 'SetupComplete.cmd'
        $destination = Join-Path $scripts 'SetupComplete.cmd'
        if (Test-Path -LiteralPath $destination) {
            if ([System.IO.File]::ReadAllText($destination) -cne [System.IO.File]::ReadAllText($source)) {
                throw 'Refusing to replace an existing different SetupComplete.cmd.'
            }
        } else {
            Copy-Item -LiteralPath $source -Destination $destination
        }
        Write-Output 'Staged SetupComplete.cmd. Guest integration and provisioning will run after Setup.'
        Stop-Transcript | Out-Null
        $transcribing = $false
        exit 0
    }

    # QGA installs its VSS COM+ component after Setup, when registration is available.
    $driverDisks = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType = 5' | Where-Object {
        (Test-Path -LiteralPath ($_.DeviceID + '\vioserial\w11\amd64\vioser.inf')) -and
        (Test-Path -LiteralPath ($_.DeviceID + '\guest-agent\qemu-ga-x86_64.msi'))
    })
    if ($driverDisks.Count -ne 1) { throw 'Exactly one pinned virtio-win CD with w11 amd64 vioserial and x64 QGA is required.' }
    $virtio = $driverDisks[0].DeviceID
    Invoke-CheckedProcess -FilePath "$env:SystemRoot\System32\pnputil.exe" -Arguments ('/add-driver "' + $virtio + '\vioserial\w11\amd64\vioser.inf" /install') -SuccessCodes @(0, 3010)
    Invoke-CheckedProcess -FilePath "$env:SystemRoot\System32\msiexec.exe" -Arguments ('/i "' + $virtio + '\guest-agent\qemu-ga-x86_64.msi" /qn /norestart /L*v "' + $state + '\qemu-ga-install.log"') -SuccessCodes @(0, 3010)
    Set-Service -Name 'QEMU-GA' -StartupType Automatic
    Start-Service -Name 'QEMU-GA'
    $service = Get-Service -Name 'QEMU-GA'
    $service.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Running, [TimeSpan]::FromSeconds(60))

    $provision = Join-Path $answerRoot 'provision.ps1'
    if (Test-Path -LiteralPath $provision) {
        Write-Output 'Running the supplied provisioning script as SYSTEM.'
        $process = Start-Process -FilePath "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" `
            -ArgumentList ('-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $answerRoot + 'run-provision.ps1"') `
            -Wait -PassThru -NoNewWindow -RedirectStandardOutput "$state\provision.log" -RedirectStandardError "$state\provision-stderr.log"
        if ($process.ExitCode -ne 0) { throw "Provisioning script failed with exit code $($process.ExitCode). See provision.log and provision-stderr.log." }
    }

    if ($transcribing) {
        Stop-Transcript | Out-Null
        $transcribing = $false
    }
    [System.IO.File]::WriteAllText("$state\provisioned.tmp", 'Provisioning completed. OOBE completion and the local account must be checked separately.')
    Move-Item -LiteralPath "$state\provisioned.tmp" -Destination "$state\provisioned" -Force
    exit 0
} catch {
    $failure = $_ | Out-String
    try {
        New-Item -ItemType Directory -Path $state -Force | Out-Null
        Remove-Item -LiteralPath "$state\provisioned", "$state\provisioned.tmp" -Force -ErrorAction SilentlyContinue
        [System.IO.File]::WriteAllText("$state\provision-error", $failure)
    } catch {
        [Console]::Error.WriteLine('Could not write C:\ProgramData\winvm\provision-error.')
    }
    if ($transcribing) {
        try { Stop-Transcript | Out-Null } catch { }
    }
    [Console]::Error.WriteLine($failure)
    exit 1
}
