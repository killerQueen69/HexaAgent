[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [Parameter(Mandatory = $true)][string]$Notices,
    [string]$SigningThumbprint,
    [string]$PawnIoSetup,
    [switch]$IncludePawnIo
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version must be Cargo semver X.Y.Z; got '$Version'."
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$binaryPath = (Resolve-Path $Binary).Path
$noticesPath = (Resolve-Path $Notices).Path
$licensePath = Join-Path $repoRoot 'LICENSE'
$pawnCopyingPath = Join-Path $repoRoot 'assets/pawnio/COPYING'
$icoPath = Join-Path $repoRoot 'assets/hexa-icon.ico'
$pngPath = Join-Path $repoRoot 'assets/hexa-icon.png'
foreach ($path in @($licensePath, $pawnCopyingPath, $icoPath, $pngPath)) {
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Required input missing: $path" }
}

$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
if (!$iscc) {
    $standardIscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6/ISCC.exe'
    if (Test-Path -LiteralPath $standardIscc -PathType Leaf) { $iscc = $standardIscc }
}
if (!$iscc) { throw 'Inno Setup 6 ISCC.exe not found on PATH or in the standard GitHub Windows runner location.' }

$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
New-Item -ItemType Directory -Force -Path $outputPath | Out-Null
$stage = Join-Path ([System.IO.Path]::GetTempPath()) ("hexa-agent-setup-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage | Out-Null
$buildOutputPath = Join-Path $outputPath ('.hexa-agent-build-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $buildOutputPath | Out-Null
$baseName = "hexa-agent-$Version-windows-x64"

try {
    $stagedBinaryPath = Join-Path $stage 'hexa-agent.exe'
    Copy-Item -LiteralPath $binaryPath -Destination $stagedBinaryPath
    $isccArgs = @(
        "/DAppVersion=$Version",
        "/DStageDir=$stage",
        "/DOutputDir=$buildOutputPath",
        "/DOutputBase=$baseName"
    )
    if ($SigningThumbprint) {
        $sdkRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits/10/bin'
        $signtool = if (Test-Path -LiteralPath $sdkRoot -PathType Container) {
            Get-ChildItem -LiteralPath $sdkRoot -Directory |
                Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
                Sort-Object { [version]$_.Name } -Descending |
                ForEach-Object { Join-Path $_.FullName 'x64/signtool.exe' } |
                Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
                Select-Object -First 1
        }
        if (!$signtool) { throw 'x64 Windows SDK SignTool not found under Windows Kits/10/bin.' }

        & $signtool sign /fd SHA256 /s My /sha1 $SigningThumbprint $stagedBinaryPath
        if ($LASTEXITCODE -ne 0) { throw "Application signing failed with exit code $LASTEXITCODE." }

        $signCommand = '$q{0}$q sign /fd SHA256 /s My /sha1 {1} $f' -f $signtool, $SigningThumbprint
        $isccArgs += @('/DSignFiles', "/SHexaAgent=$signCommand")
    }

    Copy-Item -LiteralPath $noticesPath -Destination (Join-Path $stage 'THIRD-PARTY-NOTICES.txt')
    Copy-Item -LiteralPath $licensePath -Destination (Join-Path $stage 'LICENSE.txt')
    Copy-Item -LiteralPath $pawnCopyingPath -Destination (Join-Path $stage 'PAWNIO-COPYING.txt')

    if ($PawnIoSetup -or $IncludePawnIo) {
        $pawnStage = Join-Path $stage 'PawnIO_setup.exe'
        if ($PawnIoSetup) {
            Copy-Item -LiteralPath (Resolve-Path $PawnIoSetup).Path -Destination $pawnStage
        } else {
            $pawnUrl = 'https://github.com/namazso/PawnIO.Setup/releases/download/2.2.0/PawnIO_setup.exe'
            $expectedHash = '1F519A22E47187F70A1379A48CA604981C4FCF694F4E65B734AAA74A9FBA3032'
            Invoke-WebRequest -Uri $pawnUrl -OutFile $pawnStage
            $actualHash = (Get-FileHash -LiteralPath $pawnStage -Algorithm SHA256).Hash
            if ($actualHash -ne $expectedHash) {
                throw "PawnIO_setup.exe SHA-256 mismatch: expected $expectedHash, got $actualHash."
            }
        }
        $isccArgs += '/DPawnIoSetup'
    }

    Copy-Item -LiteralPath $icoPath -Destination (Join-Path $stage 'hexa-agent.ico')

    # Pack Windows 11 Sparse MSIX widget package when Windows SDK makeappx.exe is available.
    $sdkRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits/10/bin'
    $makeappx = if (Test-Path -LiteralPath $sdkRoot -PathType Container) {
        Get-ChildItem -LiteralPath $sdkRoot -Directory |
            Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
            Sort-Object { [version]$_.Name } -Descending |
            ForEach-Object { Join-Path $_.FullName 'x64/makeappx.exe' } |
            Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
            Select-Object -First 1
    }
    $manifestTemplate = Join-Path $PSScriptRoot 'widgets/AppxManifest.xml'
    if ($makeappx -and (Test-Path -LiteralPath $manifestTemplate -PathType Leaf)) {
        $msixDir = Join-Path $stage 'msix'
        New-Item -ItemType Directory -Force -Path (Join-Path $msixDir 'Public') | Out-Null
        $msixVersion = "$Version.0"
        $manifestContent = (Get-Content -LiteralPath $manifestTemplate -Raw).Replace('@MSIX_VERSION@', $msixVersion)
        Set-Content -LiteralPath (Join-Path $msixDir 'AppxManifest.xml') -Value $manifestContent -Encoding UTF8
        Copy-Item -LiteralPath $pngPath -Destination (Join-Path $msixDir 'hexa-agent.png')
        Copy-Item -LiteralPath $pngPath -Destination (Join-Path $msixDir 'Public/hexa-agent.png')
        $msixOut = Join-Path $stage 'HexaAgentWidgets.msix'
        $makeappxOutput = & $makeappx pack /d $msixDir /p $msixOut /nv /o 2>&1
        if ($LASTEXITCODE -ne 0) {
            $makeappxOutput | ForEach-Object { Write-Host $_ }
            throw "makeappx failed with exit code $LASTEXITCODE."
        }
        if ($SigningThumbprint) {
            & $signtool sign /fd SHA256 /s My /sha1 $SigningThumbprint $msixOut
            if ($LASTEXITCODE -ne 0) { throw "Widget MSIX signing failed with exit code $LASTEXITCODE." }
        }
        $isccArgs += '/DWidgetMsix'
    }

    & $iscc @isccArgs (Join-Path $PSScriptRoot 'setup.iss')
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed with exit code $LASTEXITCODE." }

    $stagedInstaller = Join-Path $buildOutputPath "$baseName.exe"
    if (!(Test-Path -LiteralPath $stagedInstaller -PathType Leaf)) { throw "ISCC succeeded but installer is missing: $stagedInstaller" }
    $installer = Join-Path $outputPath "$baseName.exe"
    Move-Item -LiteralPath $stagedInstaller -Destination $installer -Force
    Write-Output $installer
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $buildOutputPath -Recurse -Force -ErrorAction SilentlyContinue
}
