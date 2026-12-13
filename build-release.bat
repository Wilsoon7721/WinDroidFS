@echo off
setlocal EnableExtensions
cd /d "%~dp0"
set "PC_ONLY="
if /i "%~1"=="pc" set "PC_ONLY=1"

for /f "tokens=2 delims==" %%v in ('findstr /b /c:"version = " apps\windows-daemon\Cargo.toml') do if not defined VERSION set "VERSION=%%~v"
set "VERSION=%VERSION: =%"
set "VERSION=%VERSION:"=%"
if not defined VERSION (
    echo Could not read the version from apps\windows-daemon\Cargo.toml.
    exit /b 1
)

for /f "tokens=2 delims==" %%v in ('findstr /c:"versionName = " apps\android-host\app\build.gradle.kts') do set "APK_VERSION=%%~v"
set "APK_VERSION=%APK_VERSION: =%"
set "APK_VERSION=%APK_VERSION:"=%"
for /f "tokens=3" %%v in ('findstr /b /c:"#define AppVersion " apps\windows-daemon\installer\windroidfs.iss') do set "SETUP_VERSION=%%~v"

if not defined PC_ONLY if not "%APK_VERSION%"=="%VERSION%" (
    echo Version mismatch: Cargo.toml says %VERSION%, build.gradle.kts says %APK_VERSION%.
    exit /b 1
)
if not "%SETUP_VERSION%"=="%VERSION%" (
    echo Version mismatch: Cargo.toml says %VERSION%, windroidfs.iss says %SETUP_VERSION%.
    exit /b 1
)

set "ISCC="
for %%p in ("%LOCALAPPDATA%\Programs\Inno Setup 6\ISCC.exe" "%ProgramFiles(x86)%\Inno Setup 6\ISCC.exe" "%ProgramFiles%\Inno Setup 6\ISCC.exe") do if not defined ISCC if exist "%%~p" set "ISCC=%%~p"
if not defined ISCC for /f "delims=" %%p in ('where ISCC.exe 2^>nul') do if not defined ISCC set "ISCC=%%p"
if not defined ISCC (
    echo Inno Setup 6 ^(ISCC.exe^) was not found.
    exit /b 1
)

set "SETUP=WinDroidFS-Setup-%VERSION%.exe"
set "APK=WinDroidFS-%VERSION%.apk"
set "APK_OUT=apps\android-host\app\build\outputs\apk\release"
if exist "%SETUP%" del "%SETUP%"
if exist "%APK%" del "%APK%"

echo === Building WinDroidFS %VERSION% for Windows
pushd apps\windows-daemon
cargo build --release || goto :failed
"%ISCC%" /Q /O"%~dp0." /F"WinDroidFS-Setup-%VERSION%" installer\windroidfs.iss || goto :failed
popd
if defined PC_ONLY goto :done

echo === Building WinDroidFS %VERSION% for Android
if exist "%APK_OUT%" rmdir /s /q "%APK_OUT%"
pushd apps\android-host
call "%~dp0apps\android-host\gradlew.bat" --quiet assembleRelease || goto :failed
popd
if not exist "%APK_OUT%\app-release.apk" (
    echo The APK was built without a signature. Add storeFile, storePassword, keyAlias and keyPassword to apps\android-host\local.properties.
    exit /b 1
)
copy /y "%APK_OUT%\app-release.apk" "%APK%" >nul || exit /b 1

:done
echo.
echo === Done
for %%f in ("%SETUP%" "%APK%") do if exist "%%~f" (
    echo %%~f  %%~zf bytes
    certutil -hashfile "%%~f" SHA256 | findstr /v ":"
)
exit /b 0

:failed
popd
echo Build failed.
exit /b 1
