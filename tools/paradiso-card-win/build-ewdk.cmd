@echo off
rem This Source Code Form is subject to the terms of the Mozilla Public
rem License, v. 2.0. If a copy of the MPL was not distributed with this
rem file, You can obtain one at https://mozilla.org/MPL/2.0/.
rem
rem Builds paradiso-card-win (release) with the EWDK's MSVC. Run it inside
rem an EWDK build environment (LaunchBuildEnv.cmd, or
rem BuildEnv\SetupBuildEnv.cmd amd64), with cargo on PATH. The EWDK prompt
rem sets LIB to the MSVC libraries only (it is set up with no Windows SDK),
rem so the SDK's um and ucrt import libraries, which are on the EWDK, are
rem added here. The C runtime is linked statically (+crt-static), so the
rem binary runs on a Windows install with no Visual C++ runtime (the gate
rem VM has no VCRUNTIME140.dll; the dynamic build exits with 0xC0000135).
rem The binary is target\release\paradiso-card-win.exe.

setlocal
cd /d "%~dp0..\.."

if "%WindowsSdkDir%"=="" (
    echo build-ewdk.cmd: WindowsSdkDir is not set. Open the EWDK build environment first.
    exit /b 1
)
set "SDKLIB=%WindowsSdkDir%Lib\%Version_Number%"
if not exist "%SDKLIB%\um\x64\kernel32.lib" (
    echo build-ewdk.cmd: no SDK import libraries in "%SDKLIB%".
    exit /b 1
)
set "LIB=%LIB%;%SDKLIB%\um\x64;%SDKLIB%\ucrt\x64"

where cargo >nul 2>nul
if errorlevel 1 (
    echo build-ewdk.cmd: cargo is not on PATH.
    exit /b 1
)

set "RUSTFLAGS=%RUSTFLAGS% -C target-feature=+crt-static"
cargo build --release -p paradiso-card-win
if errorlevel 1 (
    echo build-ewdk.cmd: the build failed.
    exit /b 1
)
echo build-ewdk.cmd: %CD%\target\release\paradiso-card-win.exe
exit /b 0
