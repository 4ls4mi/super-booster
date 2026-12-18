[CmdletBinding()]
param(
    # Folder to fill with the files the installer ships. It is emptied first.
    [Parameter(Mandatory)]
    [string] $StageDirectory,

    [string] $Target = 'x86_64-pc-windows-gnu',

    # Use executables that were already built instead of running cargo build.
    [switch] $NoBuild
)

# Stages the Rust build of Super Booster: both executables, the third-party
# notices, and the license files of every crate compiled into them.

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$app = Join-Path $repo 'app'
$manifest = Join-Path $app 'Cargo.toml'

if (-not $NoBuild) {
    & cargo build --release --locked --target $Target --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE." }
}

$stage = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($StageDirectory)
if (Test-Path -LiteralPath $stage) {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Path $stage | Out-Null

$built = Join-Path $app "target\$Target\release"
foreach ($exe in 'super_booster.exe', 'super_booster_update_helper.exe') {
    Copy-Item -LiteralPath (Join-Path $built $exe) -Destination $stage
}
# The mic effect: copied to Program Files and registered only when the user installs it from the app.
Copy-Item -LiteralPath (Join-Path $repo "mic_effect\target\$Target\release\super_booster_mic_effect.dll") -Destination $stage

# Notices written for this project.
$notices = Join-Path $stage 'third-party'
New-Item -ItemType Directory -Path $notices | Out-Null
Copy-Item -LiteralPath (Join-Path $repo 'third-party\README.md') -Destination $notices
Copy-Item -LiteralPath (Join-Path $repo 'third-party\rust\Rust-LICENSE-MIT.txt') -Destination $notices
Copy-Item -LiteralPath (Join-Path $repo 'third-party\rust\Rust-LICENSE-APACHE.txt') -Destination $notices
Copy-Item -LiteralPath (Join-Path $repo 'third-party\mingw') -Destination $notices -Recurse

# Every crate in the normal (shipped) dependency graph for this target, with its license files.
$metadata = & cargo metadata --format-version 1 --locked --filter-platform $Target --manifest-path $manifest | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed with exit code $LASTEXITCODE." }
$packages = @{}
foreach ($package in $metadata.packages) { $packages[$package.id] = $package }
$nodes = @{}
foreach ($node in $metadata.resolve.nodes) { $nodes[$node.id] = $node }

$root = ($metadata.packages | Where-Object { $_.name -eq 'super_booster' -and $_.source -eq $null }).id
$shipped = [System.Collections.Generic.HashSet[string]]::new()
$queue = [System.Collections.Generic.Queue[string]]::new()
$queue.Enqueue($root)
while ($queue.Count -gt 0) {
    $id = $queue.Dequeue()
    foreach ($dep in $nodes[$id].deps) {
        # Build scripts and macros run only on the build machine; their code is not shipped.
        $normal = $dep.dep_kinds | Where-Object { $_.kind -eq $null }
        if (-not $normal) { continue }
        if ($shipped.Add($dep.pkg)) { $queue.Enqueue($dep.pkg) }
    }
}

$crates = Join-Path $notices 'crates'
New-Item -ItemType Directory -Path $crates | Out-Null
$index = [System.Text.StringBuilder]::new()
[void] $index.AppendLine('# Rust crates in this build')
[void] $index.AppendLine()
[void] $index.AppendLine('| Crate | Version | License | Source |')
[void] $index.AppendLine('| --- | --- | --- | --- |')
$missing = @()
foreach ($id in ($shipped | Sort-Object { $packages[$_].name })) {
    $package = $packages[$id]
    if ($package.source -eq $null) { continue } # this repository's own crates
    $folderName = "$($package.name)-$($package.version)"
    $source = Split-Path -Parent $package.manifest_path
    $licenses = Get-ChildItem -LiteralPath $source -File |
        Where-Object { $_.Name -match '^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE)' }
    if ($package.license_file) {
        $licenses = @($licenses) + @(Get-Item -LiteralPath (Join-Path $source $package.license_file))
    }
    # Some crates (Slint, for example) keep their license texts in a LICENSES folder.
    $licenseFolder = Join-Path $source 'LICENSES'
    if (Test-Path -LiteralPath $licenseFolder -PathType Container) {
        $licenses = @($licenses) + @(Get-ChildItem -LiteralPath $licenseFolder -File)
    }
    $licenses = @($licenses | Where-Object { $_ })
    if (-not $licenses) {
        $missing += $folderName
    } else {
        $folder = Join-Path $crates $folderName
        New-Item -ItemType Directory -Path $folder | Out-Null
        foreach ($file in ($licenses | Sort-Object FullName -Unique)) {
            Copy-Item -LiteralPath $file.FullName -Destination $folder
        }
    }
    $link = if ($package.repository) { $package.repository } else { "https://crates.io/crates/$($package.name)" }
    [void] $index.AppendLine("| $($package.name) | $($package.version) | $($package.license) | $link |")
}
if ($missing) {
    [void] $index.AppendLine()
    [void] $index.AppendLine('These crates publish no separate license file. Their license is the SPDX expression above, and its standard text applies:')
    [void] $index.AppendLine()
    foreach ($name in $missing) { [void] $index.AppendLine("- $name") }
}
Set-Content -LiteralPath (Join-Path $crates 'README.md') -Value $index.ToString() -Encoding utf8

Write-Host "Staged $($shipped.Count) crates into $stage"
Get-ChildItem -LiteralPath $stage
