$ErrorActionPreference = "Stop"

$Repo = "byd3n1z/diffslice"
$Target = "x86_64-pc-windows-msvc"
$InstallDir = if ($env:DIFFSLICE_INSTALL_DIR) {
    $env:DIFFSLICE_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA "Programs\diffslice\bin"
}
$Version = if ($env:DIFFSLICE_VERSION) { $env:DIFFSLICE_VERSION } else { "latest" }

$LocalArchive = $env:DIFFSLICE_ARCHIVE_DIR
if ($LocalArchive -and $Version -eq "latest") { throw "Local archives require DIFFSLICE_VERSION" }
if ($Version -eq "latest") {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "diffslice-installer" }
    $Version = $Release.tag_name
    if (-not $Version) {
        throw "Could not determine latest diffslice release tag from GitHub."
    }
}

if ($Version -cnotmatch '^v\d+\.\d+\.\d+(-[A-Za-z0-9.-]+)?$') { throw "Invalid release tag" }
$Archive = "diffslice-$Version-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Version"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("diffslice-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

    if ($LocalArchive) {
        Copy-Item -LiteralPath (Join-Path $LocalArchive $Archive) -Destination $ArchivePath
        Copy-Item -LiteralPath (Join-Path $LocalArchive "SHA256SUMS.txt") -Destination $SumsPath
    } else {
        Write-Host "Downloading $Archive..."
        Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath
    }
    $ExpectedLine = @(Get-Content $SumsPath | Where-Object { $_ -match (" " + [Regex]::Escape($Archive) + "$") })
    if ($ExpectedLine.Count -ne 1) {
        throw "$Archive not found in SHA256SUMS.txt"
    }
    $ExpectedHash = ($ExpectedLine[0] -split "\s+")[0].ToLowerInvariant()
    $ActualHash = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()

    if ($ExpectedHash -ne $ActualHash) {
        throw "SHA256 checksum mismatch for $Archive (expected $ExpectedHash, got $ActualHash)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TmpDir -Force
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $ExeSrc = Join-Path $TmpDir ("diffslice-$Version-$Target\diffslice.exe")
    $ExeDst = Join-Path $InstallDir "diffslice.exe"
    $InstalledVersion = & $ExeSrc --version
    if ($LASTEXITCODE -ne 0 -or $InstalledVersion -ne "diffslice $($Version.Substring(1))") {
        throw "Unexpected executable version"
    }
    Copy-Item -LiteralPath $ExeSrc -Destination $ExeDst -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($env:DIFFSLICE_ADD_TO_PATH -eq "1" -and $UserPath -notlike "*$InstallDir*") {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        Write-Host "Added $InstallDir to your User PATH (restart your terminal to pick it up)."
    }

    Write-Host "Installed diffslice $Version to $ExeDst"
    & $ExeDst --version
} finally {
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($TmpDir))) -eq ([IO.Path]::GetTempPath()).TrimEnd([IO.Path]::DirectorySeparatorChar)) {
        Remove-Item -LiteralPath $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
