param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release"
)

Set-Location $PSScriptRoot
$ErrorActionPreference = "Stop"

$SdkRoot = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { "C:\android-sdk" }
if (-not (Test-Path $SdkRoot)) {
    throw "Android SDK not found at '$SdkRoot'. Set ANDROID_HOME or run setup_android.ps1."
}

$JavaHome = $env:JAVA_HOME
if (-not $JavaHome -or -not (Test-Path "$JavaHome\bin\javac.exe")) {
    $Candidates = @(
        (Get-ChildItem "C:\Program Files\Eclipse Adoptium\jdk-17*" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName),
        (Get-ChildItem "C:\Program Files\Microsoft\jdk-17*" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName),
        "$SdkRoot\jdk-17"
    ) | Where-Object { $_ -and (Test-Path "$_\bin\javac.exe") }
    $JavaHome = $Candidates | Select-Object -First 1
}
if (-not $JavaHome) {
    throw "JDK 17 not found. Set JAVA_HOME or run setup_android.ps1."
}

$NdkPath = if ($env:ANDROID_NDK_HOME) { $env:ANDROID_NDK_HOME } elseif ($env:ANDROID_NDK_ROOT) { $env:ANDROID_NDK_ROOT } else {
    Get-ChildItem "$SdkRoot\ndk" -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $NdkPath -or -not (Test-Path $NdkPath)) {
    throw "Android NDK not found under '$SdkRoot\ndk'. Set ANDROID_NDK_HOME or run setup_android.ps1."
}

$BuildTools = Get-ChildItem "$SdkRoot\build-tools" -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
if (-not $BuildTools) {
    throw "Android build-tools not found under '$SdkRoot\build-tools'."
}
$AndroidJar = "$SdkRoot\platforms\android-34\android.jar"
if (-not (Test-Path $AndroidJar)) {
    throw "Android platform 34 not found at '$AndroidJar'."
}

$KeystorePath = if ($env:KEYSTORE_PATH) { $env:KEYSTORE_PATH } else { "audiobook-release.keystore" }
if (-not (Test-Path $KeystorePath)) {
    throw "Keystore not found at '$KeystorePath'. Generate one with keytool or set KEYSTORE_PATH."
}
$KeystorePass = $env:KEYSTORE_PASSWORD
if (-not $KeystorePass) {
    throw "KEYSTORE_PASSWORD environment variable is required to sign the APK."
}
$KeyPass = if ($env:KEY_PASSWORD) { $env:KEY_PASSWORD } else { $KeystorePass }
$env:JAVA_HOME = $JavaHome
$env:ANDROID_HOME = $SdkRoot
$env:ANDROID_NDK_HOME = $NdkPath
$env:ANDROID_NDK_ROOT = $NdkPath
$env:CARGO_APK_RELEASE_KEYSTORE = (Resolve-Path $KeystorePath).Path
$env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD = $KeystorePass
$env:PATH = "$JavaHome\bin;$BuildTools;$SdkRoot\platform-tools;$env:PATH"
$env:PATH = "$JavaHome\bin;$BuildTools;$SdkRoot\platform-tools;$env:PATH"

$ExtraLibDir = "target\cargo-apk-temp-extra-link-libraries"
if (-not (Test-Path $ExtraLibDir)) { New-Item -ItemType Directory -Force -Path $ExtraLibDir | Out-Null }
Copy-Item "$NdkPath\toolchains\llvm\prebuilt\windows-x86_64\sysroot\usr\lib\aarch64-linux-android\26\libaaudio.so" -Destination "$ExtraLibDir\libaaudio.so" -Force

if ($Profile -eq "release") {
    & cargo apk build --release --lib
} else {
    & cargo apk build --lib
}
if ($LASTEXITCODE -ne 0) { throw "cargo apk build failed" }

$ApkOutDir = "target\$Profile\apk"
$ResFlatZip = "$ApkOutDir\compiled_res.zip"
if (Test-Path $ResFlatZip) { Remove-Item -Force $ResFlatZip }
& "$BuildTools\aapt2.exe" compile --dir "android\res" -o $ResFlatZip
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile failed" }

$ManifestApk = "$ApkOutDir\manifest_only.apk"
if (Test-Path $ManifestApk) { Remove-Item -Force $ManifestApk }
& "$BuildTools\aapt2.exe" link --auto-add-overlay --manifest AndroidManifest.xml -I $AndroidJar -R $ResFlatZip -o $ManifestApk
if ($LASTEXITCODE -ne 0) { throw "aapt2 link failed" }

$StageDir = "$ApkOutDir\stage"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
& tar.exe -xf "$ApkOutDir\AudioBookP2P.apk" -C $StageDir
if (Test-Path "$StageDir\META-INF") { Remove-Item -Recurse -Force "$StageDir\META-INF" }
& tar.exe -xf $ManifestApk -C $StageDir

$DexFile = Get-ChildItem "target\aarch64-linux-android\$Profile\build\i-slint-backend-android-activity-*\out\classes.dex" | Sort-Object LastWriteTime, Length -Descending | Select-Object -First 1
if (-not $DexFile) { throw "Slint classes.dex not found" }

$JavaOut = "$ApkOutDir\java_classes"
if (Test-Path $JavaOut) { Remove-Item -Recurse -Force $JavaOut }
New-Item -ItemType Directory -Force -Path $JavaOut | Out-Null
$JavaSources = Get-ChildItem -Recurse -Filter "*.java" "android\src" | ForEach-Object { $_.FullName }
& "$JavaHome\bin\javac.exe" --release 8 -encoding UTF-8 -classpath $AndroidJar -d $JavaOut $JavaSources
if ($LASTEXITCODE -ne 0) { throw "javac failed" }
$ClassFiles = Get-ChildItem -Recurse -Filter "*.class" $JavaOut | ForEach-Object { $_.FullName }
& "$BuildTools\d8.bat" --min-api 26 --lib $AndroidJar --output $StageDir $DexFile.FullName $ClassFiles
if ($LASTEXITCODE -ne 0) { throw "d8 merge failed" }
Copy-Item "$NdkPath\toolchains\llvm\prebuilt\windows-x86_64\sysroot\usr\lib\aarch64-linux-android\libc++_shared.so" -Destination "$StageDir\lib\arm64-v8a\libc++_shared.so" -Force

$CatalogCandidates = @(
    $env:CATALOG_PATH,
    "assets\catalog.abidx.zst",
    "catalog.abidx.zst",
    "tools\db\catalog.abidx.zst"
) | Where-Object { $_ -and (Test-Path $_ -PathType Leaf) }
$BundledCatalog = $CatalogCandidates | Select-Object -First 1
if ($BundledCatalog) {
    New-Item -ItemType Directory -Force -Path "$StageDir\assets" | Out-Null
    Copy-Item $BundledCatalog -Destination "$StageDir\assets\catalog.abidx.zst" -Force
    Write-Host "Bundled catalog: $BundledCatalog"
} else {
    Write-Warning "catalog.abidx.zst not found in assets/, root, or tools/db/ - APK will be built without bundled catalog"
}

$UnsignedApk = "$ApkOutDir\AudioBookP2P-patched.apk"
if (Test-Path $UnsignedApk) { Remove-Item -Force $UnsignedApk }
$PyPack = @"
import os, zipfile
stage = r'$StageDir'
out_apk = r'$UnsignedApk'
with zipfile.ZipFile(out_apk, 'w') as zf:
    for root, dirs, files in os.walk(stage):
        for fn in sorted(files):
            full = os.path.join(root, fn)
            rel = os.path.relpath(full, stage).replace('\\', '/')
            comp = zipfile.ZIP_STORED if (rel == 'resources.arsc' or rel.endswith('.zst')) else zipfile.ZIP_DEFLATED
            zf.write(full, rel, compress_type=comp)
"@
$PyPackFile = "$ApkOutDir\pack_apk.py"
Set-Content -Path $PyPackFile -Value $PyPack -Encoding UTF8
& python $PyPackFile
if ($LASTEXITCODE -ne 0) { throw "pack_apk.py failed" }

$AlignedApk = "$ApkOutDir\AudioBookP2P-aligned.apk"
& "$BuildTools\zipalign.exe" -p -f 4 $UnsignedApk $AlignedApk
if ($LASTEXITCODE -ne 0) { throw "zipalign failed" }

$FinalApk = "AudioBookP2P-$Profile.apk"
& "$BuildTools\apksigner.bat" sign --ks $KeystorePath --ks-pass "pass:$KeystorePass" --key-pass "pass:$KeyPass" --v1-signing-enabled true --v2-signing-enabled true --v3-signing-enabled true --out $FinalApk $AlignedApk
if ($LASTEXITCODE -ne 0) { throw "apksigner failed" }

$Mb = [math]::Round((Get-Item $FinalApk).Length / 1MB, 2)
Write-Host "APK_READY: $FinalApk ($Mb MB)"
