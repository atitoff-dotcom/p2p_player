@echo off
chcp 65001 >nul
setlocal EnableDelayedExpansion

cd /d "%~dp0"

set "ADB=adb"
where adb >nul 2>&1
if errorlevel 1 (
    if defined ANDROID_HOME if exist "%ANDROID_HOME%\platform-tools\adb.exe" (
        set "ADB=%ANDROID_HOME%\platform-tools\adb.exe"
    ) else if exist "C:\android-sdk\platform-tools\adb.exe" (
        set "ADB=C:\android-sdk\platform-tools\adb.exe"
    ) else (
        echo [ERROR] adb.exe не найден. Установите Android platform-tools или задайте ANDROID_HOME.
        pause
        exit /b 1
    )
)

set "APK=%~1"
if "%APK%"=="" (
    if exist "AudioBookP2P-android-arm64.apk" (
        set "APK=AudioBookP2P-android-arm64.apk"
    ) else if exist "AudioBookP2P-release.apk" (
        set "APK=AudioBookP2P-release.apk"
    ) else if exist "AudioBookP2P-debug.apk" (
        set "APK=AudioBookP2P-debug.apk"
    ) else (
        for /f "delims=" %%F in ('dir /b /o-d *.apk 2^>nul') do (
            if "!APK!"=="" set "APK=%%F"
        )
    )
)

if "%APK%"=="" (
    echo [ERROR] APK-файл не найден в папке %cd%.
    echo Положите сюда AudioBookP2P-android-arm64.apk ^(или AudioBookP2P-release.apk^)
    echo или перетащите APK-файл на этот .bat.
    pause
    exit /b 1
)

echo Подключённые устройства:
"%ADB%" devices
echo.
echo Установка %APK% на телефон...
"%ADB%" install -r "%APK%"
if errorlevel 1 (
    echo.
    echo [ERROR] Не удалось установить APK.
    echo Проверьте, что включена отладка по USB и телефон разблокирован.
    echo Если ранее стояла версия с другой подписью, удалите её сначала:
    echo   "%ADB%" uninstall com.audiobook.p2pplayer
    pause
    exit /b 1
)

echo.
echo [OK] Успешно установлено! Запускаю приложение...
"%ADB%" shell monkey -p com.audiobook.p2pplayer -c android.intent.category.LAUNCHER 1 >nul 2>&1
pause
