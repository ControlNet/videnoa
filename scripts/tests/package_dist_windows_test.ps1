#!/usr/bin/env pwsh
param([Parameter(Mandatory = $true)][string]$FrontendDist)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repoRoot = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$packageScript = Join-Path $repoRoot 'scripts/package_dist.ps1'
$parseTokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($packageScript, [ref]$parseTokens, [ref]$parseErrors)
if ($parseErrors.Count -ne 0) { throw ($parseErrors | Out-String) }

# Load only the production helpers; do not execute the packaging entry point.
foreach ($name in @('Build-FrontendAssets', 'Copy-DirectoryContents', 'Get-LinkTargetPath', 'Get-PhysicalPath', 'Get-NormalizedFullPath', 'Get-PathComparison', 'Test-PathInside', 'Assert-WorkDirOutsideSourceDir', 'Assert-DeletionSparesSourceDir', 'Assert-DeletionTargetsSpareCheckouts', 'Get-CargoBinaryPath', 'Write-Log', 'Fail')) {
    $function = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if ($null -eq $function) { throw "Missing packaging helper: $name" }
    Invoke-Expression $function.Extent.Text
}
$build = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.CommandAst] -and $node.GetCommandName() -eq 'cargo' -and $node.CommandElements[1].Extent.Text -eq 'build' }, $true)
$buildCommand = ($build.CommandElements | ForEach-Object { $_.Extent.Text }) -join ' '
$expectedCommand = 'cargo build --release --locked -p videnoa-app -p videnoa-desktop --message-format=json-render-diagnostics'
if ($buildCommand -ne $expectedCommand) { throw "Unexpected distribution build scope: $buildCommand" }
if (-not (Get-Content (Join-Path $repoRoot 'scripts/package_dist.sh') -Raw).Contains($expectedCommand)) {
    throw 'Linux and Windows distribution build scopes differ'
}
# The scripts build the WebUI themselves; cargo must embed it instead of rebuilding it.
if (-not (Get-Content $packageScript -Raw).Contains("`$env:VIDENOA_WEB_PREBUILT = '1'")) {
    throw 'package_dist.ps1 lets cargo rebuild the frontend'
}
if (-not (Get-Content (Join-Path $repoRoot 'scripts/package_dist.sh') -Raw).Contains("VIDENOA_WEB_PREBUILT=1 $expectedCommand")) {
    throw 'package_dist.sh lets cargo rebuild the frontend'
}

$source = (Resolve-Path -LiteralPath $FrontendDist).Path
if (-not (Test-Path -LiteralPath (Join-Path $source 'index.html') -PathType Leaf)) {
    throw 'This test requires real built frontend assets with index.html'
}
$temp = Join-Path ([System.IO.Path]::GetTempPath()) ([System.Guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Path (Join-Path $temp 'web') -Force > $null
    Build-FrontendAssets -RepoRoot $temp -PrebuiltDist $source
    foreach ($file in Get-ChildItem -LiteralPath $source -Recurse -File) {
        $relative = [System.IO.Path]::GetRelativePath($source, $file.FullName)
        $copied = Join-Path (Join-Path $temp 'web/dist') $relative
        if ((Get-FileHash -LiteralPath $file.FullName).Hash -ne (Get-FileHash -LiteralPath $copied).Hash) {
            throw "Prebuilt asset content changed: $relative"
        }
    }
    $rejected = $false
    try { Build-FrontendAssets -RepoRoot $temp -PrebuiltDist (Join-Path $temp 'web') }
    catch {
        if ($_.Exception.Message -notmatch 'prebuilt frontend is missing index.html') { throw }
        $rejected = $true
    }
    if (-not $rejected) { throw 'Incomplete frontend assets were accepted' }

    $sourceTree = Join-Path $temp 'source-tree'
    $copyDest = Join-Path $temp 'copied-tree'
    $siblingWork = "$sourceTree-work"
    foreach ($dir in @(
        'web/src/lib',
        'crates/controller/src/persistence/models',
        'web/src/pages/models',
        'target/release',
        'data',
        'lib',
        'models',
        'trt_cache',
        'ort-dist',
        'bin',
        'node_modules/pkg',
        'web/node_modules/pkg',
        'dist',
        'web/dist'
    )) {
        New-Item -ItemType Directory -Path (Join-Path $sourceTree $dir) -Force > $null
    }
    Set-Content -LiteralPath (Join-Path $sourceTree 'web/src/lib/utils.ts') -Value 'ok'
    Set-Content -LiteralPath (Join-Path $sourceTree 'crates/controller/src/persistence/models/mod.rs') -Value 'ok'
    Set-Content -LiteralPath (Join-Path $sourceTree 'web/src/pages/models/ModelsPage.tsx') -Value 'ok'
    Set-Content -LiteralPath (Join-Path $sourceTree 'target/release/videnoa.exe') -Value 'ignored'
    Set-Content -LiteralPath (Join-Path $sourceTree 'lib/onnxruntime.dll') -Value 'ignored'
    Set-Content -LiteralPath (Join-Path $sourceTree 'models/model.onnx') -Value 'ignored'
    Set-Content -LiteralPath (Join-Path $sourceTree 'web/node_modules/pkg/index.js') -Value 'ignored'
    Set-Content -LiteralPath (Join-Path $sourceTree 'web/dist/index.html') -Value 'ignored'

    Copy-DirectoryContents `
        -SourceDir $sourceTree `
        -DestinationDir $copyDest `
        -ExcludeTopLevelDirs @('target', 'data', 'lib', 'models', 'trt_cache', 'ort-dist', 'bin') `
        -ExcludeAnyDepthDirs @('node_modules', 'dist')

    foreach ($excluded in @('target', 'data', 'lib', 'models', 'trt_cache', 'ort-dist', 'bin', 'node_modules', 'web/node_modules', 'dist', 'web/dist')) {
        if (Test-Path -LiteralPath (Join-Path $copyDest $excluded)) {
            throw "Ignored directory was copied: $excluded"
        }
    }
    foreach ($preserved in @('web/src/lib/utils.ts', 'crates/controller/src/persistence/models/mod.rs', 'web/src/pages/models/ModelsPage.tsx')) {
        if (-not (Test-Path -LiteralPath (Join-Path $copyDest $preserved) -PathType Leaf)) {
            throw "Required nested file was unexpectedly excluded: $preserved"
        }
    }

    foreach ($badWork in @($sourceTree, (Join-Path $sourceTree 'nested-work'))) {
        $containmentRejected = $false
        try { Assert-WorkDirOutsideSourceDir -WorkDir $badWork -ResolvedSourceDir $sourceTree }
        catch { $containmentRejected = $true }
        if (-not $containmentRejected) {
            throw "WorkDir inside SourceDir was accepted: $badWork"
        }
    }
    Assert-WorkDirOutsideSourceDir -WorkDir $siblingWork -ResolvedSourceDir $sourceTree

    # -WorkDir <parent> makes <parent>/repo the source; -OutputDir <parent> makes <parent>/videnoa the source.
    foreach ($case in @(
            @{ Source = (Join-Path $temp 'parent/repo'); Target = (Join-Path $temp 'parent/repo') },
            @{ Source = (Join-Path $temp 'out/videnoa'); Target = (Join-Path $temp 'out/videnoa') },
            @{ Source = (Join-Path $temp 'out/videnoa/nested/checkout'); Target = (Join-Path $temp 'out/videnoa') }
        )) {
        $deletionRejected = $false
        try { Assert-DeletionSparesSourceDir -Target $case.Target -ResolvedSourceDir $case.Source }
        catch {
            if ($_.Exception.Message -notmatch 'refusing to delete') { throw }
            $deletionRejected = $true
        }
        if (-not $deletionRejected) {
            throw "Deleting $($case.Target) would remove SourceDir $($case.Source)"
        }
    }
    Assert-DeletionSparesSourceDir -Target (Join-Path $sourceTree 'videnoa') -ResolvedSourceDir $sourceTree
    Assert-DeletionSparesSourceDir -Target (Join-Path $siblingWork 'repo') -ResolvedSourceDir $sourceTree

    function Assert-Rejected([scriptblock]$Check, [string]$Pattern, [string]$Description) {
        $rejected = $false
        try { & $Check }
        catch {
            if ($_.Exception.Message -notmatch $Pattern) { throw }
            $rejected = $true
        }
        if (-not $rejected) { throw $Description }
    }

    # An NTFS junction (a directory symlink elsewhere) must not hide the checkout.
    $linkedSource = Join-Path $temp 'linked-parent/repo'
    New-Item -ItemType Directory -Path $linkedSource -Force > $null
    $parentLink = Join-Path $temp 'parent-link'
    $sourceLink = Join-Path $temp 'source-link'
    $linkType = if ($IsWindows) { 'Junction' } else { 'SymbolicLink' }
    New-Item -ItemType $linkType -Path $parentLink -Target (Join-Path $temp 'linked-parent') > $null
    New-Item -ItemType $linkType -Path $sourceLink -Target $linkedSource > $null
    Assert-Rejected { Assert-DeletionSparesSourceDir -Target (Join-Path $parentLink 'repo') -ResolvedSourceDir $linkedSource } 'refusing to delete' "$linkType to the source parent bypassed the deletion guard"
    Assert-Rejected { Assert-DeletionSparesSourceDir -Target $sourceLink -ResolvedSourceDir (Join-Path $temp 'linked-parent/repo') } 'refusing to delete' "$linkType to the source bypassed the deletion guard"
    Assert-Rejected { Assert-WorkDirOutsideSourceDir -WorkDir (Join-Path $parentLink 'repo/missing/work') -ResolvedSourceDir $linkedSource } 'must not resolve inside' "$linkType to the source parent bypassed the work-dir guard"
    Assert-Rejected { Assert-WorkDirOutsideSourceDir -WorkDir (Join-Path $sourceLink 'nested-work') -ResolvedSourceDir $linkedSource } 'must not resolve inside' "$linkType to the source bypassed the work-dir guard"
    Assert-WorkDirOutsideSourceDir -WorkDir (Join-Path $parentLink 'repo-work') -ResolvedSourceDir $linkedSource

    # The checkout holding the script is protected without -SourceDir: running
    # <parent>/videnoa/scripts/package_dist.ps1 -OutputDir <parent> -Force or
    # <parent>/repo/scripts/package_dist.ps1 -WorkDir <parent> must not delete it.
    Assert-Rejected { Assert-DeletionTargetsSpareCheckouts -OutputDir (Join-Path $temp 'script-out') -ProtectedDirs @((Join-Path $temp 'script-out/videnoa')) } 'refusing to delete' 'OutputDir/videnoa equal to the script checkout was accepted'
    Assert-Rejected { Assert-DeletionTargetsSpareCheckouts -OutputDir (Join-Path $temp 'elsewhere') -WorkDir (Join-Path $temp 'script-work') -ProtectedDirs @($sourceTree, (Join-Path $temp 'script-work/repo')) } 'refusing to delete' 'WorkDir/repo equal to the script checkout was accepted'
    Assert-DeletionTargetsSpareCheckouts -OutputDir (Join-Path $temp 'elsewhere') -WorkDir (Join-Path $temp 'work') -ProtectedDirs @($sourceTree, $linkedSource)

    $stubDir = Join-Path $temp 'command-stubs'
    New-Item -ItemType Directory -Path $stubDir -Force > $null
    foreach ($command in @('git', 'cargo', 'npm', 'protoc')) {
        if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
            if ($IsWindows) { throw "Missing required command for the packaging guard test: $command" }
            $stub = Join-Path $stubDir $command
            Set-Content -LiteralPath $stub -Value "#!/bin/sh`nexit 0"
            & chmod +x $stub
        }
    }
    $pwshPath = (Get-Process -Id $PID).Path
    foreach ($case in @(
            @{ Checkout = (Join-Path $temp 'run-out/videnoa'); Arguments = @('-OutputDir', (Join-Path $temp 'run-out'), '-Force') },
            @{ Checkout = (Join-Path $temp 'run-work/repo'); Arguments = @('-WorkDir', (Join-Path $temp 'run-work'), '-OutputDir', (Join-Path $temp 'run-work-out')) }
        )) {
        $scriptsDir = Join-Path $case.Checkout 'scripts'
        New-Item -ItemType Directory -Path $scriptsDir -Force > $null
        Copy-Item -LiteralPath $packageScript, (Join-Path $repoRoot 'scripts/misc_assets.sha256') -Destination $scriptsDir
        Set-Content -LiteralPath (Join-Path $case.Checkout 'sentinel.txt') -Value 'keep'
        $previousPath = $env:PATH
        $previousPreference = $ErrorActionPreference
        try {
            $env:PATH = $stubDir + [System.IO.Path]::PathSeparator + $env:PATH
            $ErrorActionPreference = 'Continue'
            $output = (& $pwshPath -NoProfile -File (Join-Path $scriptsDir 'package_dist.ps1') -Platform win64 @($case.Arguments) 2>&1 | Out-String)
            $exitCode = $LASTEXITCODE
        }
        finally {
            $env:PATH = $previousPath
            $ErrorActionPreference = $previousPreference
        }
        if ($exitCode -eq 0 -or $output -notmatch 'refusing to delete') {
            throw "Deleting the script checkout was not rejected ($($case.Arguments -join ' ')): $output"
        }
        if (-not (Test-Path -LiteralPath (Join-Path $case.Checkout 'sentinel.txt') -PathType Leaf)) {
            throw "The script checkout was deleted ($($case.Arguments -join ' '))"
        }
    }

    # A configured target triple puts binaries under <target-dir>/<triple>/release.
    $tripleRelease = Join-Path $temp 'custom-target/x86_64-pc-windows-msvc/release'
    $buildMessages = @(
        '{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"videnoa_core"},"executable":null}',
        '{"reason":"build-script-executed","package_id":"videnoa-app"}',
        (@{ reason = 'compiler-artifact'; target = @{ kind = @('bin'); name = 'videnoa' }; executable = (Join-Path $tripleRelease 'videnoa.exe') } | ConvertTo-Json -Compress),
        (@{ reason = 'compiler-artifact'; target = @{ kind = @('bin'); name = 'videnoa-desktop' }; executable = (Join-Path $tripleRelease 'videnoa-desktop.exe') } | ConvertTo-Json -Compress),
        '{"reason":"build-finished","success":true}'
    )
    if ((Get-CargoBinaryPath -BuildMessages $buildMessages -BinaryName 'videnoa') -ne (Join-Path $tripleRelease 'videnoa.exe')) {
        throw 'Worker binary path was not taken from the Cargo build messages'
    }
    if ((Get-CargoBinaryPath -BuildMessages $buildMessages -BinaryName 'videnoa-desktop') -ne (Join-Path $tripleRelease 'videnoa-desktop.exe')) {
        throw 'Desktop binary path was not taken from the Cargo build messages'
    }
    $missingRejected = $false
    try { Get-CargoBinaryPath -BuildMessages $buildMessages -BinaryName 'videnoa-controller' | Out-Null }
    catch { $missingRejected = $true }
    if (-not $missingRejected) { throw 'A bin target missing from the Cargo build messages was accepted' }

    Write-Output 'PASS: real prebuilt assets preserved, incomplete assets rejected, distribution build scope, source copy, source and script checkout deletion guards (through links) and Cargo binary resolution validated'
}
finally {
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp -Recurse -Force }
}
