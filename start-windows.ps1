#Requires -Version 5.1
<#
.SYNOPSIS
    One-click native Windows launcher and license-prompted runtime DLL setup for VIcious.

.DESCRIPTION
    Checks and installs required/optional Windows runtime DLLs beside larp.exe after
    explicit user license consent (remembered in deps\.licenses), remembers the title
    executable path in game-exe.txt, and launches larp.exe.

    Supports both Windows PowerShell 5.1 and PowerShell 7+.
#>

[CmdletBinding()]
param(
    [Alias("setup")]
    [switch]$SetupOnly,

    [Alias("prompt-licenses")]
    [switch]$PromptLicenses,

    [switch]$Reinstall,

    [Alias("all-vendors")]
    [switch]$AllVendors,

    [Alias("h", "help")]
    [switch]$ShowHelp,

    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ExtraArgs = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Ensure TLS 1.2+ on Windows PowerShell 5.1 for GitHub and NuGet downloads.
try {
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # PowerShell 7+ / .NET Core manages TLS automatically.
}

Add-Type -AssemblyName System.IO.Compression.FileSystem

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$LicenseStatePath = Join-Path (Join-Path $ScriptDir "deps") ".licenses"
$CacheRoot = Join-Path $ScriptDir "cache\win-setup"
$GameExeFile = Join-Path $ScriptDir "game-exe.txt"
$LegacyGameDirFile = Join-Path $ScriptDir "game-dir.txt"
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

# Pinned runtime packages (kept in sync with build.sh and apps/larp/src/agility.rs).
$AgilityVersion = "1.620.2"
$AgilityUrl = "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/$AgilityVersion/microsoft.direct3d.d3d12.$AgilityVersion.nupkg"
$AgilitySha256 = "70489669c2bbeaf318b62d72b0ac3e753d521387bfc848c9763791c4e920bfcc"
$AgilityCoreSha256 = "70a6d47d335b4a15180544c01a35b84474522a369dc582d85fe057313a3aeaa0"
$AgilityLayersSha256 = "3140822f550003d322b0a0681e0c40af7364c561296a1d7eeb96b3258c9cd32d"
$AgilityLicenseUrl = "https://www.nuget.org/packages/Microsoft.Direct3D.D3D12/$AgilityVersion/License"

$FsrVersion = "2.4.0"
$FsrBaseUrl = "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v$FsrVersion/Kits/FidelityFX/signedbin"
$FsrLicenseUrl = "https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/blob/v$FsrVersion/docs/license.md"
$FsrFiles = @(
    @{ Name = "amd_fidelityfx_loader_dx12.dll";          Sha256 = "e2191d3c0828be45eb8affd4e3ec0378f2293adc345b772a7170edcf3b021ecb" },
    @{ Name = "amd_fidelityfx_upscaler_dx12.dll";        Sha256 = "aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace" },
    @{ Name = "amd_fidelityfx_framegeneration_dx12.dll"; Sha256 = "e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6" }
)

$XessVersion = "3.0.2"
$XessUrl = "https://github.com/intel/xess/releases/download/v$XessVersion/XeSS_SDK_$XessVersion.zip"
$XessSha256 = "88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990"
$XessLicenseUrl = "https://github.com/intel/xess/blob/v$XessVersion/LICENSE.txt"
$XessMembers = @(
    @{ Member = "LICENSE.txt";              Dest = "LICENSE.txt";              IsDll = $false },
    @{ Member = "third-party-programs.txt"; Dest = "third-party-programs.txt"; IsDll = $false },
    @{ Member = "bin/libxess.dll";          Dest = "libxess.dll";              IsDll = $true  },
    @{ Member = "bin/libxell.dll";          Dest = "libxell.dll";              IsDll = $true  },
    @{ Member = "bin/libxess_fg.dll";       Dest = "libxess_fg.dll";           IsDll = $true  }
)

$DlssVersion = "310.9.16"
$DlssUrl = "https://github.com/NVIDIA/DLSS/releases/download/v$DlssVersion/ngx_dlss_demo_windows.zip"
$DlssSha256 = "ae025a276ed03d35fab05157acc528c23dac17be7d7ded81bfd26d6e0de0e092"
$DlssMember = "DLSS_Sample_App/bin/ngx_dlss_demo/nvngx_dlss.dll"
$DlssDllSha256 = "d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e"
$DlssLicenseUrl = "https://github.com/NVIDIA/DLSS/blob/v$DlssVersion/LICENSE.txt"

$StreamlineVersion = "2.14.16"
$StreamlineUrl = "https://github.com/NVIDIA-RTX/Streamline/releases/download/v$StreamlineVersion/streamline-sdk-v$StreamlineVersion.zip"
$StreamlineSha256 = "32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b"
$StreamlineLicenseUrl = "https://github.com/NVIDIA-RTX/Streamline/blob/v$StreamlineVersion/license.txt"
$StreamlineDlls = @(
    "sl.interposer.dll", "sl.common.dll", "sl.dlss.dll", "sl.dlss_d.dll", "sl.dlss_g.dll",
    "sl.deepdvc.dll", "sl.directsr.dll", "sl.nis.dll", "sl.nvperf.dll", "sl.pcl.dll",
    "sl.reflex.dll", "nvngx_dlssd.dll", "nvngx_dlssg.dll", "NvLowLatencyVk.dll"
)
$StreamlineRequiredDlls = @(
    "sl.interposer.dll", "sl.common.dll", "sl.dlss_g.dll",
    "sl.reflex.dll", "sl.pcl.dll", "nvngx_dlssg.dll", "nvngx_dlssd.dll"
)

# Handle POSIX-style flags and optional game executable path passed via start-windows.bat.
$GameExe = ""
foreach ($arg in $ExtraArgs) {
    if ([string]::IsNullOrWhiteSpace($arg)) { continue }
    switch ($arg.ToLowerInvariant()) {
        "--setup"           { $SetupOnly = $true }
        "-setup"            { $SetupOnly = $true }
        "--prompt-licenses" { $PromptLicenses = $true }
        "-prompt-licenses"  { $PromptLicenses = $true }
        "--reinstall"       { $Reinstall = $true }
        "-reinstall"        { $Reinstall = $true }
        "--all-vendors"     { $AllVendors = $true }
        "-all-vendors"      { $AllVendors = $true }
        "--help"            { $ShowHelp = $true }
        "-help"             { $ShowHelp = $true }
        "-h"                { $ShowHelp = $true }
        default {
            if ($arg.StartsWith("-")) {
                throw "Unknown option: $arg (run start-windows.bat --help for usage)"
            }
            if ([string]::IsNullOrWhiteSpace($GameExe)) {
                $GameExe = $arg
            } else {
                throw "Unexpected extra argument: $arg"
            }
        }
    }
}

function Show-Usage {
    Write-Host @"
Usage:
  start-windows.bat [path\to\title.exe] [options]

Options:
  -SetupOnly        (--setup)            Download/verify runtime DLLs and exit without launching
  -PromptLicenses   (--prompt-licenses)  Re-prompt for all SDK license agreements
  -Reinstall        (--reinstall)        Re-install pinned runtime DLLs even if already present
  -AllVendors       (--all-vendors)      Offer NVIDIA DLSS/Streamline even without an NVIDIA GPU
  -Help             (--help)             Show this help message

Environment variables (non-interactive license overrides, 1 = accept, 0 = decline):
  AGILITY_ACCEPT_LICENSE     Microsoft Direct3D 12 Agility SDK $AgilityVersion (required on Windows)
  FSR_ACCEPT_LICENSE         AMD FidelityFX SDK $FsrVersion (FSR upscaling & frame gen; all GPUs)
  XESS_ACCEPT_LICENSE        Intel XeSS SDK $XessVersion (XeSS upscaling & frame gen; all GPUs)
  DLSS_ACCEPT_LICENSE        NVIDIA DLSS $DlssVersion (NVIDIA RTX GPUs)
  STREAMLINE_ACCEPT_LICENSE  NVIDIA Streamline $StreamlineVersion (DLSS Frame Gen, RR & Reflex)
  LARP_GAME_EXE              Path to the title executable (overrides saved game-exe.txt)
"@
}

if ($ShowHelp) {
    Show-Usage
    exit 0
}

function Get-Sha256Lower {
    param([Parameter(Mandatory = $true)][string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Test-Pe64 {
    param([Parameter(Mandatory = $true)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return $false
    }
    $fs = $null
    try {
        $fs = [System.IO.File]::OpenRead($Path)
        if ($fs.Length -lt 0x40) { return $false }
        $dos = New-Object byte[] 0x40
        if ($fs.Read($dos, 0, 0x40) -ne 0x40) { return $false }
        if ($dos[0] -ne 0x4D -or $dos[1] -ne 0x5A) { return $false } # MZ
        $peOffset = [System.BitConverter]::ToInt32($dos, 0x3C)
        if ($peOffset -lt 0 -or ($peOffset + 26) -gt $fs.Length) { return $false }
        $fs.Seek($peOffset, [System.IO.SeekOrigin]::Begin) | Out-Null
        $pe = New-Object byte[] 26
        if ($fs.Read($pe, 0, 26) -ne 26) { return $false }
        if ($pe[0] -ne 0x50 -or $pe[1] -ne 0x45 -or $pe[2] -ne 0 -or $pe[3] -ne 0) { return $false } # PE\0\0
        $machine = [System.BitConverter]::ToUInt16($pe, 4)
        $magic = [System.BitConverter]::ToUInt16($pe, 24)
        return ($machine -eq 0x8664 -and $magic -eq 0x020B)
    } catch {
        return $false
    } finally {
        if ($null -ne $fs) { $fs.Dispose() }
    }
}

function Get-LicenseChoice {
    param([Parameter(Mandatory = $true)][string]$Key)
    if (-not (Test-Path -LiteralPath $LicenseStatePath -PathType Leaf)) {
        return ""
    }
    foreach ($line in Get-Content -LiteralPath $LicenseStatePath) {
        if ($line -match "^$([regex]::Escape($Key))=(.+)$") {
            return $Matches[1].Trim()
        }
    }
    return ""
}

function Set-LicenseChoice {
    param(
        [Parameter(Mandatory = $true)][string]$Key,
        [Parameter(Mandatory = $true)][string]$Value
    )
    $parent = Split-Path -Parent $LicenseStatePath
    if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $lines = New-Object System.Collections.Generic.List[string]
    $found = $false
    if (Test-Path -LiteralPath $LicenseStatePath -PathType Leaf) {
        foreach ($line in Get-Content -LiteralPath $LicenseStatePath) {
            if ($line -match "^$([regex]::Escape($Key))=") {
                $lines.Add("$Key=$Value")
                $found = $true
            } elseif (-not [string]::IsNullOrWhiteSpace($line)) {
                $lines.Add($line)
            }
        }
    }
    if (-not $found) {
        $lines.Add("$Key=$Value")
    }
    $tmp = "$LicenseStatePath.tmp.$PID"
    try {
        [System.IO.File]::WriteAllText($tmp, (($lines -join "`n") + "`n"), $Utf8NoBom)
        Move-Item -LiteralPath $tmp -Destination $LicenseStatePath -Force
    } finally {
        if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
    }
}

function Confirm-SdkLicense {
    param(
        [Parameter(Mandatory = $true)][string]$Key,
        [Parameter(Mandatory = $true)][string]$Summary,
        [Parameter(Mandatory = $true)][string]$LicenseUrl,
        [Parameter(Mandatory = $true)][string]$EnvVar,
        [bool]$Required = $false
    )
    $envVal = [Environment]::GetEnvironmentVariable($EnvVar)
    if ($envVal -eq "1") {
        Set-LicenseChoice -Key $Key -Value "1"
        return $true
    }
    if ($envVal -eq "0") {
        return $false
    }
    if (-not $PromptLicenses) {
        $saved = Get-LicenseChoice -Key $Key
        if ($saved -eq "1") { return $true }
        if ($saved -eq "0" -and -not $Required) { return $false }
    }
    if (-not [Environment]::UserInteractive) {
        Write-Warning "$Summary requires accepting $LicenseUrl (set $EnvVar=1 to accept non-interactively)."
        return $false
    }
    Write-Host ""
    Write-Host $Summary -ForegroundColor Cyan
    Write-Host "  License: $LicenseUrl" -ForegroundColor Gray
    $promptText = if ($Required) {
        "Accept license terms and download now? [y/N]"
    } else {
        "Accept license terms and install? [y/N]"
    }
    $answer = (Read-Host $promptText).Trim().ToLowerInvariant()
    $accepted = ($answer -eq "y" -or $answer -eq "yes")
    Set-LicenseChoice -Key $Key -Value $(if ($accepted) { "1" } else { "0" })
    return $accepted
}

function Invoke-PinnedDownload {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$DestPath,
        [Parameter(Mandatory = $true)][string]$ExpectedSha256,
        [Parameter(Mandatory = $true)][string]$Label
    )
    if (Test-Path -LiteralPath $DestPath -PathType Leaf) {
        if ((Get-Sha256Lower -Path $DestPath) -eq $ExpectedSha256) {
            return
        }
        Remove-Item -LiteralPath $DestPath -Force
    }
    $dir = Split-Path -Parent $DestPath
    if (-not (Test-Path -LiteralPath $dir -PathType Container)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $part = "$DestPath.partial.$PID"
    Write-Host "Downloading $Label ..." -ForegroundColor Yellow
    $prevProgress = $ProgressPreference
    try {
        $ProgressPreference = "SilentlyContinue"
        Invoke-WebRequest -Uri $Url -OutFile $part -UseBasicParsing
    } finally {
        $ProgressPreference = $prevProgress
    }
    $actual = Get-Sha256Lower -Path $part
    if ($actual -ne $ExpectedSha256) {
        Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue
        throw "SHA-256 mismatch for $Label (expected $ExpectedSha256, got $actual)."
    }
    Move-Item -LiteralPath $part -Destination $DestPath -Force
}

function Expand-ZipMember {
    param(
        [Parameter(Mandatory = $true)][string]$ArchivePath,
        [Parameter(Mandatory = $true)][string]$MemberPath,
        [Parameter(Mandatory = $true)][string]$DestPath
    )
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        $normalizedTarget = $MemberPath.Replace("\", "/")
        $entry = $zip.Entries | Where-Object { $_.FullName.Replace("\", "/") -eq $normalizedTarget } | Select-Object -First 1
        if ($null -eq $entry) {
            throw "Member '$MemberPath' not found in archive '$ArchivePath'."
        }
        $parent = Split-Path -Parent $DestPath
        if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
            New-Item -ItemType Directory -Path $parent -Force | Out-Null
        }
        $tmp = "$DestPath.partial.$PID"
        $inStream = $null
        $outStream = $null
        try {
            $inStream = $entry.Open()
            $outStream = [System.IO.File]::Create($tmp)
            $inStream.CopyTo($outStream)
        } finally {
            if ($null -ne $outStream) { $outStream.Dispose() }
            if ($null -ne $inStream) { $inStream.Dispose() }
        }
        Move-Item -LiteralPath $tmp -Destination $DestPath -Force
    } finally {
        $zip.Dispose()
    }
}

function Resolve-LarpExe {
    $candidates = @(
        (Join-Path $ScriptDir "larp.exe"),
        (Join-Path $ScriptDir "bin\larp.exe"),
        (Join-Path $ScriptDir "target\release\larp.exe"),
        (Join-Path $ScriptDir "target\x86_64-pc-windows-msvc\release\larp.exe")
    )
    foreach ($cand in $candidates) {
        if (Test-Path -LiteralPath $cand -PathType Leaf) {
            return (Resolve-Path -LiteralPath $cand).Path
        }
    }
    throw "larp.exe was not found beside start-windows.ps1 (checked larp.exe, bin\larp.exe, target\release\larp.exe). Download the Windows release zip or build with cargo build --release -p larp."
}

function Test-NvidiaGpuPresent {
    try {
        $gpus = Get-CimInstance -ClassName Win32_VideoController -ErrorAction Stop
        foreach ($gpu in $gpus) {
            $name = [string]$gpu.Name
            $pnp = [string]$gpu.PNPDeviceID
            if ($name -match "NVIDIA" -or $pnp -match "VEN_10DE") {
                return $true
            }
        }
        return $false
    } catch {
        # If WMI/CIM is unavailable, do not hide NVIDIA options.
        return $true
    }
}

function Install-AgilitySdk {
    param([Parameter(Mandatory = $true)][string]$ExeDir)
    $d3dDir = Join-Path $ExeDir "D3D12"
    $corePath = Join-Path $d3dDir "D3D12Core.dll"
    $layersPath = Join-Path $d3dDir "d3d12SDKLayers.dll"
    if (-not $Reinstall -and (Test-Pe64 $corePath)) {
        Write-Host "[OK] Direct3D 12 Agility SDK present ($corePath)" -ForegroundColor Green
        return $true
    }
    if (-not (Confirm-SdkLicense -Key "agility" `
            -Summary "Microsoft Direct3D 12 Agility SDK $AgilityVersion is required to run VIcious on Windows." `
            -LicenseUrl $AgilityLicenseUrl `
            -EnvVar "AGILITY_ACCEPT_LICENSE" `
            -Required $true)) {
        Write-Host ""
        Write-Host "ERROR: D3D12\D3D12Core.dll is required." -ForegroundColor Red
        Write-Host "Either re-run with -PromptLicenses (or set AGILITY_ACCEPT_LICENSE=1), or manually place" -ForegroundColor Yellow
        Write-Host "Microsoft.Direct3D.D3D12 $AgilityVersion build\native\bin\x64\D3D12Core.dll into: $d3dDir" -ForegroundColor Yellow
        return $false
    }
    $archive = Join-Path $CacheRoot "microsoft.direct3d.d3d12.$AgilityVersion.nupkg"
    Invoke-PinnedDownload -Url $AgilityUrl -DestPath $archive -ExpectedSha256 $AgilitySha256 -Label "D3D12 Agility SDK $AgilityVersion"
    $tmpDir = Join-Path $CacheRoot "agility-$PID"
    try {
        Expand-ZipMember -ArchivePath $archive -MemberPath "build/native/bin/x64/D3D12Core.dll" -DestPath (Join-Path $tmpDir "D3D12Core.dll")
        Expand-ZipMember -ArchivePath $archive -MemberPath "build/native/bin/x64/d3d12SDKLayers.dll" -DestPath (Join-Path $tmpDir "d3d12SDKLayers.dll")
        Expand-ZipMember -ArchivePath $archive -MemberPath "LICENSE.txt" -DestPath (Join-Path $tmpDir "LICENSE.txt")
        if ((Get-Sha256Lower (Join-Path $tmpDir "D3D12Core.dll")) -ne $AgilityCoreSha256 -or -not (Test-Pe64 (Join-Path $tmpDir "D3D12Core.dll"))) {
            throw "Extracted D3D12Core.dll failed SHA-256 or PE64 verification."
        }
        if ((Get-Sha256Lower (Join-Path $tmpDir "d3d12SDKLayers.dll")) -ne $AgilityLayersSha256 -or -not (Test-Pe64 (Join-Path $tmpDir "d3d12SDKLayers.dll"))) {
            throw "Extracted d3d12SDKLayers.dll failed SHA-256 or PE64 verification."
        }
        if (-not (Test-Path -LiteralPath $d3dDir -PathType Container)) {
            New-Item -ItemType Directory -Path $d3dDir -Force | Out-Null
        }
        Copy-Item -LiteralPath (Join-Path $tmpDir "D3D12Core.dll") -Destination $corePath -Force
        Copy-Item -LiteralPath (Join-Path $tmpDir "d3d12SDKLayers.dll") -Destination $layersPath -Force
        Copy-Item -LiteralPath (Join-Path $tmpDir "LICENSE.txt") -Destination (Join-Path $d3dDir "LICENSE.txt") -Force
        Write-Host "[OK] Installed Direct3D 12 Agility SDK $AgilityVersion into $d3dDir" -ForegroundColor Green
        return $true
    } finally {
        if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

function Install-Fsr {
    param([Parameter(Mandatory = $true)][string]$ExeDir)
    $fsrDir = Join-Path $ExeDir "fsr"
    $present = $true
    foreach ($item in $FsrFiles) {
        if (-not (Test-Pe64 (Join-Path $fsrDir $item.Name))) { $present = $false; break }
    }
    if (-not $Reinstall -and $present) {
        Write-Host "[OK] AMD FidelityFX FSR $FsrVersion present ($fsrDir)" -ForegroundColor Green
        return
    }
    if (-not (Confirm-SdkLicense -Key "fsr" `
            -Summary "Optional: AMD FidelityFX SDK $FsrVersion (FSR upscaling & frame generation — works on AMD, NVIDIA, and Intel GPUs)." `
            -LicenseUrl $FsrLicenseUrl `
            -EnvVar "FSR_ACCEPT_LICENSE")) {
        Write-Host "[SKIP] AMD FSR (you can run start-windows.bat --prompt-licenses later)" -ForegroundColor DarkGray
        return
    }
    $tmpDir = Join-Path $CacheRoot "fsr-$PID"
    try {
        if (-not (Test-Path -LiteralPath $tmpDir -PathType Container)) {
            New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
        }
        foreach ($item in $FsrFiles) {
            $cached = Join-Path (Join-Path $CacheRoot "fsr") $item.Name
            Invoke-PinnedDownload -Url "$FsrBaseUrl/$($item.Name)" -DestPath $cached -ExpectedSha256 $item.Sha256 -Label "FSR $($item.Name)"
            if (-not (Test-Pe64 $cached)) { throw "$($item.Name) is not a valid 64-bit Windows DLL." }
            Copy-Item -LiteralPath $cached -Destination (Join-Path $tmpDir $item.Name) -Force
        }
        if (-not (Test-Path -LiteralPath $fsrDir -PathType Container)) {
            New-Item -ItemType Directory -Path $fsrDir -Force | Out-Null
        }
        foreach ($item in $FsrFiles) {
            Copy-Item -LiteralPath (Join-Path $tmpDir $item.Name) -Destination (Join-Path $fsrDir $item.Name) -Force
        }
        Write-Host "[OK] Installed AMD FidelityFX FSR $FsrVersion into $fsrDir" -ForegroundColor Green
    } finally {
        if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

function Install-Xess {
    param([Parameter(Mandatory = $true)][string]$ExeDir)
    $xessDir = Join-Path $ExeDir "xess"
    $present = $true
    foreach ($m in $XessMembers) {
        $p = Join-Path $xessDir $m.Dest
        if ($m.IsDll) {
            if (-not (Test-Pe64 $p)) { $present = $false; break }
        } else {
            if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { $present = $false; break }
        }
    }
    if (-not $Reinstall -and $present) {
        Write-Host "[OK] Intel XeSS $XessVersion present ($xessDir)" -ForegroundColor Green
        return
    }
    if (-not (Confirm-SdkLicense -Key "xess" `
            -Summary "Optional: Intel XeSS SDK $XessVersion (XeSS upscaling, frame generation & XeLL — works on Intel, AMD, and NVIDIA GPUs)." `
            -LicenseUrl $XessLicenseUrl `
            -EnvVar "XESS_ACCEPT_LICENSE")) {
        Write-Host "[SKIP] Intel XeSS (you can run start-windows.bat --prompt-licenses later)" -ForegroundColor DarkGray
        return
    }
    $archive = Join-Path $CacheRoot "XeSS_SDK_$XessVersion.zip"
    Invoke-PinnedDownload -Url $XessUrl -DestPath $archive -ExpectedSha256 $XessSha256 -Label "Intel XeSS SDK $XessVersion"
    $tmpDir = Join-Path $CacheRoot "xess-$PID"
    try {
        foreach ($m in $XessMembers) {
            $outFile = Join-Path $tmpDir $m.Dest
            Expand-ZipMember -ArchivePath $archive -MemberPath $m.Member -DestPath $outFile
            if ($m.IsDll -and -not (Test-Pe64 $outFile)) {
                throw "Extracted $($m.Dest) is not a valid 64-bit Windows DLL."
            }
        }
        if (-not (Test-Path -LiteralPath $xessDir -PathType Container)) {
            New-Item -ItemType Directory -Path $xessDir -Force | Out-Null
        }
        foreach ($m in $XessMembers) {
            Copy-Item -LiteralPath (Join-Path $tmpDir $m.Dest) -Destination (Join-Path $xessDir $m.Dest) -Force
        }
        Write-Host "[OK] Installed Intel XeSS $XessVersion into $xessDir" -ForegroundColor Green
    } finally {
        if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

function Install-Dlss {
    param([Parameter(Mandatory = $true)][string]$ExeDir)
    $dlssDir = Join-Path $ExeDir "dlss"
    $dllPath = Join-Path $dlssDir "nvngx_dlss.dll"
    if (-not $Reinstall -and (Test-Pe64 $dllPath)) {
        Write-Host "[OK] NVIDIA DLSS present ($dlssDir)" -ForegroundColor Green
        return
    }
    if (-not (Confirm-SdkLicense -Key "dlss" `
            -Summary "Optional: NVIDIA DLSS $DlssVersion (DLSS Super Resolution for NVIDIA RTX GPUs)." `
            -LicenseUrl $DlssLicenseUrl `
            -EnvVar "DLSS_ACCEPT_LICENSE")) {
        Write-Host "[SKIP] NVIDIA DLSS (you can run start-windows.bat --prompt-licenses later)" -ForegroundColor DarkGray
        return
    }
    $archive = Join-Path $CacheRoot "ngx_dlss_demo_windows.zip"
    Invoke-PinnedDownload -Url $DlssUrl -DestPath $archive -ExpectedSha256 $DlssSha256 -Label "NVIDIA DLSS $DlssVersion"
    $tmpDir = Join-Path $CacheRoot "dlss-$PID"
    try {
        $extracted = Join-Path $tmpDir "nvngx_dlss.dll"
        Expand-ZipMember -ArchivePath $archive -MemberPath $DlssMember -DestPath $extracted
        if ((Get-Sha256Lower $extracted) -ne $DlssDllSha256 -or -not (Test-Pe64 $extracted)) {
            throw "Extracted nvngx_dlss.dll failed SHA-256 or PE64 verification."
        }
        if (-not (Test-Path -LiteralPath $dlssDir -PathType Container)) {
            New-Item -ItemType Directory -Path $dlssDir -Force | Out-Null
        }
        Copy-Item -LiteralPath $extracted -Destination $dllPath -Force
        Write-Host "[OK] Installed NVIDIA DLSS $DlssVersion into $dlssDir" -ForegroundColor Green
    } finally {
        if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

function Install-Streamline {
    param([Parameter(Mandatory = $true)][string]$ExeDir)
    $slDir = Join-Path $ExeDir "streamline"
    $present = $true
    foreach ($dll in $StreamlineRequiredDlls) {
        if (-not (Test-Pe64 (Join-Path $slDir $dll))) { $present = $false; break }
    }
    if (-not $Reinstall -and $present) {
        Write-Host "[OK] NVIDIA Streamline present ($slDir)" -ForegroundColor Green
        return
    }
    if (-not (Confirm-SdkLicense -Key "streamline" `
            -Summary "Optional: NVIDIA Streamline $StreamlineVersion (DLSS Frame Generation, Ray Reconstruction & Reflex for NVIDIA RTX GPUs)." `
            -LicenseUrl $StreamlineLicenseUrl `
            -EnvVar "STREAMLINE_ACCEPT_LICENSE")) {
        Write-Host "[SKIP] NVIDIA Streamline (you can run start-windows.bat --prompt-licenses later)" -ForegroundColor DarkGray
        return
    }
    $archive = Join-Path $CacheRoot "streamline-sdk-v$StreamlineVersion.zip"
    Invoke-PinnedDownload -Url $StreamlineUrl -DestPath $archive -ExpectedSha256 $StreamlineSha256 -Label "NVIDIA Streamline $StreamlineVersion"
    $tmpDir = Join-Path $CacheRoot "streamline-$PID"
    try {
        foreach ($dll in $StreamlineDlls) {
            $outFile = Join-Path $tmpDir $dll
            Expand-ZipMember -ArchivePath $archive -MemberPath "bin/x64/$dll" -DestPath $outFile
            if (-not (Test-Pe64 $outFile)) {
                throw "Extracted $dll is not a valid 64-bit Windows DLL."
            }
        }
        if (-not (Test-Path -LiteralPath $slDir -PathType Container)) {
            New-Item -ItemType Directory -Path $slDir -Force | Out-Null
        }
        foreach ($dll in $StreamlineDlls) {
            Copy-Item -LiteralPath (Join-Path $tmpDir $dll) -Destination (Join-Path $slDir $dll) -Force
        }
        Write-Host "[OK] Installed NVIDIA Streamline $StreamlineVersion into $slDir" -ForegroundColor Green
    } finally {
        if (Test-Path -LiteralPath $tmpDir) { Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

function Resolve-GameExecutable {
    param([string]$Requested)
    if (-not [string]::IsNullOrWhiteSpace($Requested)) {
        if (Test-Path -LiteralPath $Requested -PathType Leaf) {
            $resolved = (Resolve-Path -LiteralPath $Requested).Path
            [System.IO.File]::WriteAllText($GameExeFile, "$resolved`r`n", $Utf8NoBom)
            return $resolved
        }
        throw "Game executable not found: $Requested"
    }
    $envExe = [Environment]::GetEnvironmentVariable("LARP_GAME_EXE")
    if (-not [string]::IsNullOrWhiteSpace($envExe) -and (Test-Path -LiteralPath $envExe -PathType Leaf)) {
        return (Resolve-Path -LiteralPath $envExe).Path
    }
    $initialDir = ""
    if (Test-Path -LiteralPath $GameExeFile -PathType Leaf) {
        $rawSaved = [System.IO.File]::ReadAllText($GameExeFile, $Utf8NoBom)
        if (-not [string]::IsNullOrWhiteSpace($rawSaved)) {
            $saved = $rawSaved.Trim()
            if (Test-Path -LiteralPath $saved -PathType Leaf) {
                return (Resolve-Path -LiteralPath $saved).Path
            }
            if (Test-Path -LiteralPath $saved -PathType Container) {
                $initialDir = (Resolve-Path -LiteralPath $saved).Path
            }
        }
    }
    if ([string]::IsNullOrWhiteSpace($initialDir) -and (Test-Path -LiteralPath $LegacyGameDirFile -PathType Leaf)) {
        $rawDir = [System.IO.File]::ReadAllText($LegacyGameDirFile, $Utf8NoBom)
        if (-not [string]::IsNullOrWhiteSpace($rawDir)) {
            $savedDir = $rawDir.Trim()
            if (Test-Path -LiteralPath $savedDir -PathType Container) {
                $initialDir = (Resolve-Path -LiteralPath $savedDir).Path
            }
        }
    }
    if (-not [Environment]::UserInteractive) {
        throw "No game executable configured. Pass the path as an argument, set LARP_GAME_EXE, or write it to $GameExeFile."
    }

    Write-Host ""
    Write-Host "Select your title executable (.exe) — this will be saved in game-exe.txt for future launches." -ForegroundColor Cyan
    $chosen = ""
    try {
        Add-Type -AssemblyName System.Windows.Forms
        $dialog = New-Object System.Windows.Forms.OpenFileDialog
        $dialog.Title = "Select title executable for VIcious"
        $dialog.Filter = "Executables (*.exe)|*.exe|All files (*.*)|*.*"
        $dialog.Multiselect = $false
        if (-not [string]::IsNullOrWhiteSpace($initialDir)) {
            $dialog.InitialDirectory = $initialDir
        }
        if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
            $chosen = $dialog.FileName
        }
    } catch {
        # Fall back to console prompt if Windows Forms is unavailable.
    }
    if ([string]::IsNullOrWhiteSpace($chosen)) {
        $chosen = (Read-Host "Enter full path to your title .exe").Trim().Trim('"')
    }
    if ([string]::IsNullOrWhiteSpace($chosen) -or -not (Test-Path -LiteralPath $chosen -PathType Leaf)) {
        throw "No valid game executable selected."
    }
    $resolved = (Resolve-Path -LiteralPath $chosen).Path
    [System.IO.File]::WriteAllText($GameExeFile, "$resolved`r`n", $Utf8NoBom)
    return $resolved
}

Write-Host "=== VIcious — Windows Setup & Launcher ===" -ForegroundColor Magenta

$LarpExe = Resolve-LarpExe
$ExeDir = Split-Path -Parent $LarpExe
Write-Host "Binary: $LarpExe" -ForegroundColor Gray

# Verify replacement shaders matching shader_replace.rs: any defined
# LARP_SHADER_REPLACE variable (even empty/whitespace) is authoritative.
$envShaderReplace = [Environment]::GetEnvironmentVariable("LARP_SHADER_REPLACE")
if ($null -ne $envShaderReplace) {
    if ([string]::IsNullOrWhiteSpace($envShaderReplace) -or -not (Test-Path -LiteralPath $envShaderReplace -PathType Container)) {
        throw "LARP_SHADER_REPLACE directory not found: '$envShaderReplace'"
    }
    $shaderDir = $envShaderReplace
} else {
    $shaderCandidates = New-Object System.Collections.Generic.List[string]
    $shaderCandidates.Add((Join-Path $ExeDir "shader-replace"))
    $parent1 = Split-Path -Parent $ExeDir
    if (-not [string]::IsNullOrWhiteSpace($parent1)) {
        $shaderCandidates.Add((Join-Path $parent1 "shader-replace"))
        $parent2 = Split-Path -Parent $parent1
        if (-not [string]::IsNullOrWhiteSpace($parent2)) {
            $shaderCandidates.Add((Join-Path $parent2 "shader-replace"))
        }
    }
    $shaderDir = $shaderCandidates | Where-Object { Test-Path -LiteralPath $_ -PathType Container } | Select-Object -First 1
    if ($null -eq $shaderDir) {
        throw "shader-replace folder not found beside larp.exe. Extract the full Windows release zip or set LARP_SHADER_REPLACE."
    }
}

if (-not (Install-AgilitySdk -ExeDir $ExeDir)) {
    exit 1
}

try { Install-Fsr -ExeDir $ExeDir } catch { Write-Warning "AMD FSR setup skipped due to error: $_" }
try { Install-Xess -ExeDir $ExeDir } catch { Write-Warning "Intel XeSS setup skipped due to error: $_" }

if ($AllVendors -or (Test-NvidiaGpuPresent)) {
    try { Install-Dlss -ExeDir $ExeDir } catch { Write-Warning "NVIDIA DLSS setup skipped due to error: $_" }
    try { Install-Streamline -ExeDir $ExeDir } catch { Write-Warning "NVIDIA Streamline setup skipped due to error: $_" }
}

if ($SetupOnly) {
    Write-Host ""
    Write-Host "Setup complete. Double-click start-windows.bat to play." -ForegroundColor Green
    exit 0
}

$ResolvedGameExe = Resolve-GameExecutable -Requested $GameExe
Write-Host ""
Write-Host "Launching: $LarpExe run `"$ResolvedGameExe`" --execute" -ForegroundColor Cyan
Write-Host "In-game keys: F9 = cycle HUD | F10 = settings menu | Alt+Enter = borderless toggle" -ForegroundColor Gray
Write-Host ""

& $LarpExe run $ResolvedGameExe --execute
exit $LASTEXITCODE
