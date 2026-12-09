param(
    [string]$Version = "0.1.0",
    [switch]$SkipBuild,
    # Checkout of the themes repository; defaults to the folder next to this one.
    [string]$ThemesRoot = "",
    # Folder of released app packages (wristrig-<app>.zip). When given, a second zip is made
    # with those apps unpacked and switched on, for people who want everything ready at once.
    [string]$AppZipsDir = ""
)

$ErrorActionPreference = "Stop"
$CoreRoot = Split-Path -Parent $PSScriptRoot
$WidgetsRoot = Join-Path (Split-Path -Parent $CoreRoot) "wristrig-widgets"
$DistDir = Join-Path $CoreRoot "dist"
$StageDir = Join-Path $DistDir "WristRig-v$Version-windows-x64"
$ZipPath = Join-Path $DistDir "WristRig-v$Version-windows-x64.zip"

$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

if (-not $SkipBuild) {
    Write-Host "[1/3] Building WristRig Core (release)..." -ForegroundColor Cyan
    cargo build --release --manifest-path (Join-Path $CoreRoot "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    if (Test-Path (Join-Path $WidgetsRoot "Cargo.toml")) {
        Write-Host "[2/3] Building Official WristRig Apps (release)..." -ForegroundColor Cyan
        cargo build --release --manifest-path (Join-Path $WidgetsRoot "Cargo.toml")
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
}

Write-Host "[3/3] Staging portable release package -> $ZipPath" -ForegroundColor Cyan
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

# Core executable & OpenVR runtime DLL
Copy-Item -Force (Join-Path $CoreRoot "target\release\wristrig.exe") $StageDir
$openvrCandidates = @(
    (Join-Path $CoreRoot "openvr_api.dll"),
    (Join-Path $CoreRoot "target\release\openvr_api.dll")
)
foreach ($dll in $openvrCandidates) {
    if (Test-Path $dll) {
        Copy-Item -Force $dll $StageDir
        break
    }
}

# Assets & Docs
foreach ($item in @("input", "locales", "docs", "README.md", "README.ja.md", "LICENSE", "wristrig.example.json", "registry.json")) {
    $src = Join-Path $CoreRoot $item
    if (Test-Path $src) {
        Copy-Item -Recurse -Force $src $StageDir
    }
}

# Bundled themes: every folder of the themes repository that holds a theme.json, with its
# fonts and their licence files.
if ($ThemesRoot -eq "") { $ThemesRoot = Join-Path (Split-Path -Parent $CoreRoot) "wristrig-themes" }
$ThemesRoot = (Resolve-Path $ThemesRoot).Path
$ThemesOut = Join-Path $StageDir "themes"
New-Item -ItemType Directory -Force -Path $ThemesOut | Out-Null
$bundled = 0
foreach ($dir in Get-ChildItem -Directory $ThemesRoot) {
    if (Test-Path (Join-Path $dir.FullName "theme.json")) {
        Copy-Item -Recurse -Force $dir.FullName (Join-Path $ThemesOut $dir.Name)
        $bundled++
    }
}
if (-not (Test-Path (Join-Path $ThemesOut "riot\theme.json"))) { throw "The default theme (riot) is missing from $ThemesRoot" }
Write-Host "Bundled $bundled themes from $ThemesRoot"

# Official Apps (excluding user-generated pwa-* folders)
$AppsOut = Join-Path $StageDir "apps"
New-Item -ItemType Directory -Force -Path $AppsOut | Out-Null
foreach ($app in @("keyboard", "desktop", "media", "obs")) {
    $appOut = Join-Path $AppsOut $app
    New-Item -ItemType Directory -Force -Path $appOut | Out-Null
    $srcAppDir = Join-Path $WidgetsRoot $app
    if (Test-Path (Join-Path $srcAppDir "app.json")) {
        Copy-Item -Force (Join-Path $srcAppDir "app.json") $appOut
    } elseif (Test-Path (Join-Path $CoreRoot "apps\$app\app.json")) {
        Copy-Item -Force (Join-Path $CoreRoot "apps\$app\app.json") $appOut
    }
    if (Test-Path (Join-Path $srcAppDir "layouts")) {
        Copy-Item -Recurse -Force (Join-Path $srcAppDir "layouts") $appOut
    }
    $exeFromWidgets = Join-Path $WidgetsRoot "target\release\wristrig-$app.exe"
    $exeFromCore = Join-Path $CoreRoot "apps\$app\wristrig-$app.exe"
    if (Test-Path $exeFromWidgets) {
        Copy-Item -Force $exeFromWidgets $appOut
    } elseif (Test-Path $exeFromCore) {
        Copy-Item -Force $exeFromCore $appOut
    }
}

Compress-Archive -Path $StageDir -DestinationPath $ZipPath -Force
Write-Host "Done! Portable ZIP created: $ZipPath" -ForegroundColor Green

# Full set: the same package with the released apps already in place and switched on.
if ($AppZipsDir -ne "") {
    $FullName = "WristRig-v$Version-full-windows-x64"
    $FullStage = Join-Path $DistDir $FullName
    $FullZip = Join-Path $DistDir "$FullName.zip"
    if (Test-Path $FullStage) { Remove-Item -Recurse -Force $FullStage }
    if (Test-Path $FullZip) { Remove-Item -Force $FullZip }
    Copy-Item -Recurse -Force $StageDir $FullStage
    $FullApps = Join-Path $FullStage "apps"
    Remove-Item -Recurse -Force $FullApps
    New-Item -ItemType Directory -Force -Path $FullApps | Out-Null

    $ids = @()
    foreach ($zip in Get-ChildItem -File (Join-Path (Resolve-Path $AppZipsDir).Path "wristrig-*.zip") | Sort-Object Name) {
        $id = $zip.BaseName.Substring("wristrig-".Length)
        Expand-Archive -Path $zip.FullName -DestinationPath $FullApps -Force
        if (-not (Test-Path (Join-Path (Join-Path $FullApps $id) "app.json"))) { throw "$($zip.Name) does not unpack to an $id folder with app.json" }
        if (-not (Get-ChildItem -File (Join-Path $FullApps $id) -Filter "*.exe")) { throw "$($zip.Name) holds no program" }
        $ids += $id
    }
    if ($ids.Count -eq 0) { throw "No app packages found in $AppZipsDir" }

    # A first start reads wristrig.example.json, so the apps are switched on there.
    $examplePath = Join-Path $FullStage "wristrig.example.json"
    $example = [System.IO.File]::ReadAllText($examplePath)
    $empty = '"enabled": []'
    if (-not $example.Contains($empty)) { throw "wristrig.example.json has no empty apps.enabled list to fill" }
    $list = ($ids | ForEach-Object { '"' + $_ + '"' }) -join ", "
    [System.IO.File]::WriteAllText($examplePath, $example.Replace($empty, '"enabled": [' + $list + ']'))

    Compress-Archive -Path $FullStage -DestinationPath $FullZip -Force
    Write-Host "Done! Full-set ZIP created: $FullZip ($($ids -join ', '))" -ForegroundColor Green
}

# Also create individual app ZIPs for GitHub Releases / Catalog if wristrig-widgets exists
if (Test-Path $WidgetsRoot) {
    $WidgetsDist = Join-Path $WidgetsRoot "dist"
    New-Item -ItemType Directory -Force -Path $WidgetsDist | Out-Null
    foreach ($app in @("keyboard", "desktop", "media", "obs")) {
        $appZip = Join-Path $WidgetsDist "wristrig-$app.zip"
        if (Test-Path $appZip) { Remove-Item -Force $appZip }
        Compress-Archive -Path (Join-Path $AppsOut $app) -DestinationPath $appZip -Force
        Write-Host "  App ZIP: $appZip" -ForegroundColor DarkCyan
    }
}
