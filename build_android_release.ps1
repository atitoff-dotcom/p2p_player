Set-Location $PSScriptRoot
$ErrorActionPreference = "Stop"
$SdkRoot = "C:\android-sdk"
$JavaHome = "C:\Program Files\Eclipse Adoptium\jdk-17.0.21.10002-hotspot"
$NdkPath = "$SdkRoot\ndk\27.2.12479018"
$BuildTools = "$SdkRoot\build-tools\34.0.0"
$AndroidJar = "$SdkRoot\platforms\android-34\android.jar"
$env:JAVA_HOME = $JavaHome
$env:ANDROID_HOME = $SdkRoot
$env:ANDROID_NDK_HOME = $NdkPath
$env:ANDROID_NDK_ROOT = $NdkPath
$env:PATH = "$JavaHome\bin;$BuildTools;$SdkRoot\platform-tools;$env:PATH"

$ExtraLibDir = "target\cargo-apk-temp-extra-link-libraries"
if (-not (Test-Path $ExtraLibDir)) { New-Item -ItemType Directory -Force -Path $ExtraLibDir | Out-Null }
Copy-Item "$NdkPath\toolchains\llvm\prebuilt\windows-x86_64\sysroot\usr\lib\aarch64-linux-android\26\libaaudio.so" -Destination "$ExtraLibDir\libaaudio.so" -Force

& cargo apk build --release --lib
if ($LASTEXITCODE -ne 0) { throw "cargo apk build failed" }

$ResFlatZip = "target\release\apk\compiled_res.zip"
if (Test-Path $ResFlatZip) { Remove-Item -Force $ResFlatZip }
& "$BuildTools\aapt2.exe" compile --dir "android\res" -o $ResFlatZip
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile failed" }

$ManifestApk = "target\release\apk\manifest_only.apk"
if (Test-Path $ManifestApk) { Remove-Item -Force $ManifestApk }
& "$BuildTools\aapt2.exe" link --auto-add-overlay --manifest AndroidManifest.xml -I $AndroidJar -R $ResFlatZip -o $ManifestApk
if ($LASTEXITCODE -ne 0) { throw "aapt2 link failed" }

$StageDir = "target\release\apk\stage"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
& tar.exe -xf "target\release\apk\AudioBookP2P.apk" -C $StageDir
if (Test-Path "$StageDir\META-INF") { Remove-Item -Recurse -Force "$StageDir\META-INF" }
& tar.exe -xf $ManifestApk -C $StageDir
$DexFile = Get-ChildItem "target\aarch64-linux-android\release\build\i-slint-backend-android-activity-*\out\classes.dex" | Sort-Object LastWriteTime, Length -Descending | Select-Object -First 1
if (-not $DexFile) { throw "Slint classes.dex not found" }
$JavaOut = "target\release\apk\java_classes"
if (Test-Path $JavaOut) { Remove-Item -Recurse -Force $JavaOut }
New-Item -ItemType Directory -Force -Path $JavaOut | Out-Null
$JavaSources = Get-ChildItem -Recurse -Filter "*.java" "android\src" | ForEach-Object { $_.FullName }
& "$JavaHome\bin\javac.exe" --release 8 -encoding UTF-8 -classpath $AndroidJar -d $JavaOut $JavaSources
if ($LASTEXITCODE -ne 0) { throw "javac failed" }
$ClassFiles = Get-ChildItem -Recurse -Filter "*.class" $JavaOut | ForEach-Object { $_.FullName }
& "$BuildTools\d8.bat" --min-api 26 --lib $AndroidJar --output $StageDir $DexFile.FullName $ClassFiles
if ($LASTEXITCODE -ne 0) { throw "d8 merge failed" }
Copy-Item "$NdkPath\toolchains\llvm\prebuilt\windows-x86_64\sysroot\usr\lib\aarch64-linux-android\libc++_shared.so" -Destination "$StageDir\lib\arm64-v8a\libc++_shared.so" -Force

$UnsignedApk = "target\release\apk\AudioBookP2P-patched.apk"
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
            comp = zipfile.ZIP_STORED if rel == 'resources.arsc' else zipfile.ZIP_DEFLATED
            zf.write(full, rel, compress_type=comp)
"@
$PyPackFile = "target\release\apk\pack_apk.py"
Set-Content -Path $PyPackFile -Value $PyPack -Encoding UTF8
& python $PyPackFile
if ($LASTEXITCODE -ne 0) { throw "pack_apk.py failed" }

$AlignedApk = "target\release\apk\AudioBookP2P-aligned.apk"
& "$BuildTools\zipalign.exe" -p -f 4 $UnsignedApk $AlignedApk
if ($LASTEXITCODE -ne 0) { throw "zipalign failed" }

& "$BuildTools\apksigner.bat" sign --ks audiobook-release.keystore --ks-pass pass:audiobook_release_key --key-pass pass:audiobook_release_key --v1-signing-enabled true --v2-signing-enabled true --v3-signing-enabled true --out "AudioBookP2P-release.apk" $AlignedApk
if ($LASTEXITCODE -ne 0) { throw "apksigner failed" }

$Mb = [math]::Round((Get-Item "AudioBookP2P-release.apk").Length / 1MB, 2)
Write-Host "APK_READY: AudioBookP2P-release.apk ($Mb MB)"
