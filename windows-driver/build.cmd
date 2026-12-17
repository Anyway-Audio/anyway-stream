@echo off
rem This Source Code Form is subject to the terms of the Mozilla Public
rem License, v. 2.0. If a copy of the MPL was not distributed with this
rem file, You can obtain one at https://mozilla.org/MPL/2.0/.
rem
rem Paradiso Windows sound card, STAGE 2.
rem
rem Builds the Rust core (core\, a no_std staticlib) with cargo, then
rem ParadisoCard.sys (x64) linked with it, checks the INF with InfVerif /w and gathers
rem the driver package (the .sys, the stamped .inf and the unsigned .cat) in
rem build\<Configuration>\package. Run it inside an EWDK build environment
rem (the ISO's LaunchBuildEnv.cmd), from any folder:
rem
rem   build.cmd            Release
rem   build.cmd debug      Debug
rem
rem cargo (stable Rust with the x86_64-pc-windows-msvc target) must be on
rem PATH. Signing is not done here: README.md, "Test signing".

setlocal
cd /d "%~dp0"

where msbuild >nul 2>nul
if errorlevel 1 (
    echo build.cmd: msbuild is not on PATH. Open the EWDK build environment first ^(LaunchBuildEnv.cmd on the EWDK ISO^).
    exit /b 1
)

set "CONFIG=Release"
if /i "%~1"=="debug" set "CONFIG=Debug"

where cargo >nul 2>nul
if errorlevel 1 (
    echo build.cmd: cargo is not on PATH.
    exit /b 1
)
rem Always the release profile: panic=abort, LTO, and no panic path left
rem (core\check-panic-free.sh). No control-flow-guard flag: the core needs
rem no CFG metadata, since it makes no indirect call or jump and is never
rem called indirectly (the C side calls it directly); check-panic-free.sh
rem checks that in CI. With the flag the staticlib pulled in
rem __CxxFrameHandler3, which a driver cannot link.
rem Build scripts of dependencies (libm's) are user-mode programs: they
rem need the SDK's user-mode libraries, which the EWDK environment does not
rem put on LIB. Only for this step.
set "CARGO_TARGET_DIR=%CD%\core\target"
set "DRIVER_LIB=%LIB%"
set "LIB=%LIB%;%WindowsSdkDir%Lib\%Version_Number%\um\x64;%WindowsSdkDir%Lib\%Version_Number%\ucrt\x64"
cargo build --manifest-path core\Cargo.toml --locked --release --target x86_64-pc-windows-msvc
if errorlevel 1 (
    echo build.cmd: the Rust core failed to build.
    exit /b 1
)
set "LIB=%DRIVER_LIB%"

msbuild ParadisoCard.vcxproj /nologo /m /p:Configuration=%CONFIG% /p:Platform=x64
if errorlevel 1 (
    echo build.cmd: the build failed.
    exit /b 1
)

rem The WDK's own packaging step (ParadisoCard.vcxproj) leaves the package in
rem %OUT%\ParadisoCard: the .sys, the stamped .inf and the unsigned .cat it
rem made with Inf2Cat (/os:10_x64). build.cmd checks the INF and copies them.
set "OUT=x64\%CONFIG%"
set "WDKPKG=%OUT%\ParadisoCard"
set "PKG=build\%CONFIG%\package"
if exist "build\%CONFIG%" rmdir /s /q "build\%CONFIG%"
mkdir "%PKG%"

for %%F in (ParadisoCard.sys ParadisoCard.inf ParadisoCard.cat) do (
    if not exist "%WDKPKG%\%%F" (
        echo build.cmd: %WDKPKG%\%%F was not produced.
        exit /b 1
    )
    copy /y "%WDKPKG%\%%F" "%PKG%\%%F" >nul
)

rem InfVerif in Windows Driver mode (/w), from the EWDK's tools folder.
set "INFVERIF=%WDKToolRoot%x64\infverif.exe"
if not exist "%INFVERIF%" (
    echo build.cmd: InfVerif not found at "%INFVERIF%".
    exit /b 1
)
"%INFVERIF%" /v /w "%PKG%\ParadisoCard.inf"
if errorlevel 1 (
    echo build.cmd: InfVerif failed.
    exit /b 1
)

echo build.cmd: package in %CD%\%PKG%
dir /b "%PKG%"
exit /b 0
