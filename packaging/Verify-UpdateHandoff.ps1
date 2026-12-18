[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $InstallerPath,
    [Parameter(Mandatory)] [string] $StageDirectory,
    [Parameter(Mandatory)] [string] $TempBase
)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'The upgrade verification requires a fresh GitHub-hosted Windows profile.'
}

$previousVersion = '2.1.2'
$previousSha256 = 'CD5018FBFA7CA56A172B40F8C242E5AE2050D655F370FA404FF09B15131DFFDF'
$candidate = Get-Item -LiteralPath $InstallerPath
if ($candidate.Name -cnotmatch '^SuperBooster-([0-9]+\.[0-9]+\.[0-9]+)-windows-x64-setup\.exe$') {
    throw 'The candidate installer filename does not match its release.'
}
$expectedVersion = $Matches[1]
if ([version] $expectedVersion -le [version] $previousVersion) {
    throw 'The candidate is not newer than the pinned previous release.'
}
$stage = (Resolve-Path -LiteralPath $StageDirectory).Path
$exeDigest = (Get-FileHash -LiteralPath (Join-Path $stage 'super_booster.exe')).Hash
$sourceHelper = Join-Path $stage 'super_booster_update_helper.exe'
if (-not (Test-Path -LiteralPath $sourceHelper -PathType Leaf)) {
    throw 'The staged release is missing its update helper.'
}

$registry = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{2FB21D94-87B2-432C-A6D9-6359C478234D}_is1'
$startLink = Join-Path ([Environment]::GetFolderPath('Programs', 'DoNotVerify')) 'Super Booster.lnk'
$desktopLink = Join-Path ([Environment]::GetFolderPath('DesktopDirectory', 'DoNotVerify')) 'Super Booster.lnk'
foreach ($path in $registry, $startLink, $desktopLink) {
    if (Test-Path -LiteralPath $path) { throw 'Super Booster is already registered in this profile.' }
}

$base = New-Item -ItemType Directory -Path $TempBase -Force
$work = New-Item -ItemType Directory -Path (Join-Path $base.FullName ('handoff-' + [guid]::NewGuid().ToString('N')))
$installDir = Join-Path $work.FullName 'Super Booster'
$exe = Join-Path $installDir 'super_booster.exe'
$scratch = New-Item -ItemType Directory -Path (Join-Path $work.FullName 'update scratch')
$priorInstaller = Join-Path $work.FullName "SuperBooster-$previousVersion-windows-x64-setup.exe"
$ready = Join-Path $scratch.FullName 'update-ready'
$confirmed = Join-Path $scratch.FullName 'update-confirm'
$cancel = Join-Path $scratch.FullName 'update-cancel'
$cancelled = Join-Path $scratch.FullName 'update-cancelled'
$errorMarker = Join-Path $scratch.FullName 'update-error.txt'
$setupLog = Join-Path $scratch.FullName 'setup.log'
$cleanupLog = Join-Path $work.FullName 'uninstall.log'
$silent = '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'
$oldProcess = $null
$handoff = $null
$previousQtBackend = $env:QT_QUICK_BACKEND

# The windows a process shows on screen with a title. The Rust UI library keeps a tiny,
# untitled message window that Windows reports as visible, so a process's
# MainWindowHandle is not a reliable sign that the app is on screen.
Add-Type -Namespace SuperBoosterVerify -Name Windows -MemberDefinition @"
public delegate bool EnumProc(System.IntPtr window, System.IntPtr data);
[DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc callback, System.IntPtr data);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr window, out uint processId);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(System.IntPtr window);
[DllImport("user32.dll")] public static extern int GetWindowTextLength(System.IntPtr window);
"@

function Get-VisibleTitledWindows([int] $ProcessId) {
    $windows = [System.Collections.Generic.List[IntPtr]]::new()
    $callback = [SuperBoosterVerify.Windows+EnumProc] {
        param($window, $data)
        $owner = [uint32] 0
        [void] [SuperBoosterVerify.Windows]::GetWindowThreadProcessId($window, [ref] $owner)
        if ($owner -eq $ProcessId -and [SuperBoosterVerify.Windows]::IsWindowVisible($window) -and
            [SuperBoosterVerify.Windows]::GetWindowTextLength($window) -gt 0) {
            $windows.Add($window)
        }
        $true
    }
    [void] [SuperBoosterVerify.Windows]::EnumWindows($callback, [IntPtr]::Zero)
    , $windows
}
function Wait-ForCondition([scriptblock] $Check, [int] $Seconds, [string] $Failure) {
    $time = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Check) { return }
        Start-Sleep -Milliseconds 200
    } while ($time.Elapsed.TotalSeconds -lt $Seconds)
    throw $Failure
}

function Wait-ForProcess([Diagnostics.Process] $Process, [int] $Seconds, [string] $Stage) {
    if (-not $Process.WaitForExit($Seconds * 1000)) {
        if (-not $Process.HasExited) { $Process.Kill($true) }
        throw "$Stage timed out."
    }
    if ($Process.ExitCode -ne 0) { throw "$Stage returned exit code $($Process.ExitCode)." }
}

function Get-FixtureProcesses {
    foreach ($process in (Get-Process -Name 'super_booster' -ErrorAction SilentlyContinue)) {
        try {
            if (-not $process.HasExited -and $process.MainModule.FileName -ieq $exe) {
                $process
            }
        } catch [InvalidOperationException] {
        } catch [System.ComponentModel.Win32Exception] {
        }
    }
}

function Assert-DesktopOnly {
    if ((Test-Path -LiteralPath $startLink) -or -not (Test-Path -LiteralPath $desktopLink -PathType Leaf)) {
        throw 'The Desktop-only shortcut selection was not preserved.'
    }
    $shell = New-Object -ComObject WScript.Shell
    try {
        $link = $shell.CreateShortcut($desktopLink)
        try {
            if ($link.TargetPath -ine $exe) { throw 'The Desktop shortcut does not target the fixture.' }
        } finally { [void] [Runtime.InteropServices.Marshal]::ReleaseComObject($link) }
    } finally { [void] [Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }
}

function Wait-ForHandoffReadiness([Diagnostics.Process] $Helper) {
    Wait-ForCondition {
        if ($Helper.HasExited -or $oldProcess.HasExited -or (Test-Path -LiteralPath $errorMarker)) {
            throw 'The handoff or prior-release process stopped before readiness.'
        }
        Test-Path -LiteralPath $ready -PathType Leaf
    } 30 'The helper did not signal readiness.'
    if ((Test-Path -LiteralPath $setupLog) -or
        (Get-ItemPropertyValue -LiteralPath $registry -Name DisplayVersion) -cne $previousVersion) {
        throw 'Setup began before the fixture had confirmed and exited.'
    }
}

try {
    $previousUrl = "https://github.com/4ls4mi/super-booster/releases/download/v$previousVersion/SuperBooster-$previousVersion-windows-x64-setup.exe"
    Invoke-WebRequest -Uri $previousUrl -OutFile $priorInstaller -MaximumRedirection 3
    if ((Get-FileHash -LiteralPath $priorInstaller).Hash -cne $previousSha256) {
        throw 'The prior installer SHA-256 does not match the pinned release.'
    }
    $initialOptions = $silent + @('/SP-', '/TASKS=desktopicon', ('/DIR="{0}"' -f $installDir))
    $initialSetup = Start-Process -FilePath $priorInstaller -ArgumentList $initialOptions -WindowStyle Hidden -PassThru
    try { Wait-ForProcess $initialSetup 120 'Pinned baseline installer' }
    finally { $initialSetup.Dispose() }

    $baseline = Get-ItemProperty -LiteralPath $registry
    if ($baseline.DisplayVersion -cne $previousVersion -or $baseline.InstallLocation.TrimEnd('\') -ine $installDir) {
        throw 'The prior release did not register the expected fixture location.'
    }
    Assert-DesktopOnly

    # Disable engine, hotkeys and update traffic in the disposable runner installation.
    $settings = Join-Path $installDir 'booster_settings.json'
    $routing = Join-Path $installDir 'booster_audio_route.json'
    $update = Join-Path $installDir 'booster_update.ini'
    Set-Content -LiteralPath $settings -Value '{"volume":173,"engine_active":false,"hotkeys_enabled":false}' -Encoding ascii
    Set-Content -LiteralPath $routing -Value '{"upgrade_fixture":true}' -Encoding ascii
    Set-Content -LiteralPath $update -Value '[General]', 'automatic=false', 'notificationMode=quiet' -Encoding ascii
    $dataDigests = @{}
    foreach ($file in $settings, $routing, $update) {
        $dataDigests[$file] = (Get-FileHash -LiteralPath $file).Hash
    }

    # The pinned baseline is a Qt release. Runners have no GPU, so it renders in software.
    $env:QT_QUICK_BACKEND = 'software'
    $oldProcess = Start-Process -FilePath $exe -ArgumentList '--minimized' -WorkingDirectory $installDir -WindowStyle Hidden -PassThru
    if ($oldProcess.HasExited -or $oldProcess.MainModule.FileName -ine $exe) {
        throw 'The prior-release fixture process could not be started.'
    }
    $candidateCopy = Join-Path $scratch.FullName $candidate.Name
    $helperCopy = Join-Path $scratch.FullName 'super_booster_update_helper.exe'
    Copy-Item -LiteralPath $candidate.FullName -Destination $candidateCopy
    Copy-Item -LiteralPath $sourceHelper -Destination $helperCopy
    $candidateDigest = (Get-FileHash -LiteralPath $candidate.FullName).Hash.ToLowerInvariant()
    $handoffArgs = @([string] $oldProcess.Id, ('"{0}"' -f $installDir),
        ('"{0}"' -f $candidateCopy), $candidateDigest, [string] $candidate.Length, $expectedVersion, '--background')
    $startHelperOptions = @{
        FilePath = $helperCopy
        ArgumentList = $handoffArgs
        WorkingDirectory = $scratch.FullName
        WindowStyle = 'Hidden'
        PassThru = $true
    }
    $handoff = Start-Process @startHelperOptions
    Wait-ForHandoffReadiness $handoff
    Set-Content -LiteralPath $cancel -Value 'cancelled' -Encoding ascii
    Wait-ForProcess $handoff 15 'Deferred background update helper'
    if (-not (Test-Path -LiteralPath $cancelled) -or (Test-Path -LiteralPath $setupLog) -or $oldProcess.HasExited) {
        throw 'Deferring a background update should keep the installed app running without launching setup.'
    }
    $handoff.Dispose()
    $handoff = $null
    Remove-Item -LiteralPath $ready, $cancel, $cancelled

    $handoff = Start-Process @startHelperOptions
    Wait-ForHandoffReadiness $handoff
    Set-Content -LiteralPath $confirmed -Value 'confirmed' -NoNewline -Encoding ascii
    # The fixture exposes no noninteractive Quit command. Stop only its exact process handle.
    $oldProcess.Kill()
    if (-not $oldProcess.WaitForExit(10000)) { throw 'The prior-release fixture did not exit.' }
    Wait-ForProcess $handoff 180 'Verified update helper'

    $updated = Get-ItemProperty -LiteralPath $registry
    if ($updated.DisplayVersion -cne $expectedVersion -or $updated.InstallLocation.TrimEnd('\') -ine $installDir) {
        throw 'The handoff updated the wrong version or installation location.'
    }
    if ((Get-FileHash -LiteralPath $exe).Hash -cne $exeDigest) {
        throw 'The installed application differs from the candidate staging payload.'
    }
    Assert-DesktopOnly
    foreach ($file in $dataDigests.Keys) {
        if ((Get-FileHash -LiteralPath $file).Hash -cne $dataDigests[$file]) {
            throw 'The upgrade did not preserve settings or audio routing data.'
        }
    }
    # Version 3 replaced the Qt build. Its libraries and plugin folders must not survive the upgrade.
    foreach ($leftover in 'Qt6Core.dll', 'libstdc++-6.dll', 'qt.conf', 'platforms', 'qml') {
        if (Test-Path -LiteralPath (Join-Path $installDir $leftover)) {
            throw "The upgrade left the earlier Qt file $leftover in place."
        }
    }
    Wait-ForCondition {
        $newProcess = Get-FixtureProcesses | Select-Object -First 1
        if (-not $newProcess) { return $false }
        try {
            $child = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId = $($newProcess.Id)"
            $child.CommandLine -match '(?<!\S)--minimized(?!\S)' -and (Get-VisibleTitledWindows $newProcess.Id).Count -eq 0
        } finally { $newProcess.Dispose() }
    } 15 'The background helper did not relaunch the installed application hidden.'
    'Passed pinned baseline upgrade, deferred and verified silent handoff, hidden relaunch, and preserved shortcut and settings.'
} catch {
    if (Test-Path -LiteralPath $errorMarker) { Write-Host (Get-Content -LiteralPath $errorMarker -Raw) }
    if (Test-Path -LiteralPath $setupLog) { Get-Content -LiteralPath $setupLog -Tail 12 | Write-Host }
    throw
} finally {
    if ($handoff) {
        if (-not $handoff.HasExited) { $handoff.Kill($true); [void] $handoff.WaitForExit(10000) }
        $handoff.Dispose()
    }
    if ($oldProcess) { $oldProcess.Dispose() }
    foreach ($process in (Get-FixtureProcesses)) {
        try {
            if (-not $process.HasExited) { $process.Kill(); [void] $process.WaitForExit(10000) }
        } finally { $process.Dispose() }
    }
    $env:QT_QUICK_BACKEND = $previousQtBackend

    $entry = Get-ItemProperty -LiteralPath $registry -ErrorAction SilentlyContinue
    if ($entry -and $entry.InstallLocation.TrimEnd('\') -ieq $installDir -and
        [string] $entry.UninstallString -match '^"([^"]+)"') {
        $uninstaller = $Matches[1]
        if ([IO.Path]::GetDirectoryName($uninstaller) -ine $installDir) {
            throw 'The registered uninstaller is outside the isolated fixture.'
        }
        $options = $silent + @('/PURGEDATA', ('/LOG="{0}"' -f $cleanupLog))
        $cleanup = Start-Process -FilePath $uninstaller -ArgumentList $options -WindowStyle Hidden -PassThru
        try { Wait-ForProcess $cleanup 120 'Fixture uninstaller' }
        finally { $cleanup.Dispose() }
        Wait-ForCondition {
            (Test-Path -LiteralPath $cleanupLog) -and
            (Select-String -LiteralPath $cleanupLog -SimpleMatch 'Super Booster uninstall completed.' -Quiet)
        } 20 'The fixture uninstaller did not finish cleaning up.'
        foreach ($path in $registry, $startLink, $desktopLink, $exe) {
            if (Test-Path -LiteralPath $path) { throw 'The fixture uninstaller left registration, a shortcut, or the app.' }
        }
    }
}
