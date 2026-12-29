Set-Location $PSScriptRoot
$ErrorActionPreference = "Stop"
$SdkRoot = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { "C:\android-sdk" }
$JdkDir = "$SdkRoot\jdk-17"
$CmdlineDir = "$SdkRoot\cmdline-tools"
$LatestDir = "$CmdlineDir\latest"

New-Item -ItemType Directory -Force -Path $SdkRoot | Out-Null

if (-not (Test-Path "$JdkDir\bin\java.exe")) {
    Write-Host "Downloading Amazon Corretto OpenJDK 17..."
    $JdkZip = "$SdkRoot\openjdk17.zip"
    if (Test-Path $JdkZip) { Remove-Item $JdkZip -Force }
    $JdkUrl = "https://corretto.aws/downloads/latest/amazon-corretto-17-x64-windows-jdk.zip"
    & curl.exe -fL --retry 3 -o $JdkZip $JdkUrl
    if ($LASTEXITCODE -eq 0 -and (Get-Item $JdkZip).Length -gt 50000000) {
        $JdkTmp = "$SdkRoot\jdk17_extract"
        if (Test-Path $JdkTmp) { Remove-Item -Recurse -Force $JdkTmp }
        New-Item -ItemType Directory -Force -Path $JdkTmp | Out-Null
        & tar.exe -xf $JdkZip -C $JdkTmp
        $Extracted = Get-ChildItem $JdkTmp | Select-Object -First 1
        if (Test-Path $JdkDir) { Remove-Item -Recurse -Force $JdkDir }
        Move-Item -Path $Extracted.FullName -Destination $JdkDir
        Remove-Item $JdkZip -Force
        Remove-Item $JdkTmp -Recurse -Force
    } else {
        Write-Host "Fallback: installing Microsoft OpenJDK 17 via winget..."
        & winget install --id Microsoft.OpenJDK.17 -e --silent --accept-package-agreements --accept-source-agreements
        $MsJdk = Get-ChildItem "C:\Program Files\Microsoft\jdk-17*" -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($MsJdk) { $JdkDir = $MsJdk.FullName } else { throw "Failed to install OpenJDK 17" }
    }
}

$env:JAVA_HOME = $JdkDir
[Environment]::SetEnvironmentVariable("JAVA_HOME", $JdkDir, "User")

New-Item -ItemType Directory -Force -Path $CmdlineDir | Out-Null
if (-not (Test-Path "$LatestDir\bin\sdkmanager.bat")) {
    Write-Host "Downloading Android Command Line Tools..."
    $ZipPath = "$SdkRoot\cmdline-tools.zip"
    if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
    $Url = "https://dl.google.com/android/repository/commandlinetools-win-11076708_latest.zip"
    & curl.exe -fL --retry 3 -o $ZipPath $Url
    if ($LASTEXITCODE -ne 0) { throw "Failed to download Android cmdline-tools" }
    if (Test-Path "$CmdlineDir\cmdline-tools") { Remove-Item -Recurse -Force "$CmdlineDir\cmdline-tools" }
    & tar.exe -xf $ZipPath -C $CmdlineDir
    if ($LASTEXITCODE -ne 0) { throw "Failed to extract Android cmdline-tools" }
    if (Test-Path $LatestDir) { Remove-Item -Recurse -Force $LatestDir }
    Move-Item -Path "$CmdlineDir\cmdline-tools" -Destination $LatestDir
    Remove-Item $ZipPath -Force
}

$NdkPath = "$SdkRoot\ndk\27.2.12479018"
$env:ANDROID_HOME = $SdkRoot
$env:ANDROID_NDK_HOME = $NdkPath
$env:ANDROID_NDK_ROOT = $NdkPath
$env:PATH = "$JdkDir\bin;$LatestDir\bin;$SdkRoot\platform-tools;$env:PATH"

[Environment]::SetEnvironmentVariable("ANDROID_HOME", $SdkRoot, "User")
[Environment]::SetEnvironmentVariable("ANDROID_NDK_HOME", $NdkPath, "User")
[Environment]::SetEnvironmentVariable("ANDROID_NDK_ROOT", $NdkPath, "User")

$SdkManager = "$LatestDir\bin\sdkmanager.bat"
Write-Host "Accepting Android SDK licenses..."
1..25 | ForEach-Object { "y" } | & $SdkManager --sdk_root=$SdkRoot --licenses | Out-Null

Write-Host "Installing platform-tools, Android 34, build-tools 34.0.0, and NDK 27..."
& $SdkManager --sdk_root=$SdkRoot "platform-tools" "platforms;android-34" "build-tools;34.0.0" "ndk;27.2.12479018"
if ($LASTEXITCODE -ne 0) { throw "sdkmanager failed" }

Write-Host "ALL_DONE: JDK 17, Android SDK, and NDK installed at $SdkRoot"
