@echo off
rem This Source Code Form is subject to the terms of the Mozilla Public
rem License, v. 2.0. If a copy of the MPL was not distributed with this
rem file, You can obtain one at https://mozilla.org/MPL/2.0/.
rem
rem Paradiso Windows sound card, STAGE 1 (builds with the EWDK; not yet loaded).
rem
rem Builds ParadisoCard.sys (x64), checks the INF with InfVerif /w and gathers
rem the driver package (the .sys, the stamped .inf and the unsigned .cat) in
rem build\<Configuration>\package. Run it inside an EWDK build environment
rem (the ISO's LaunchBuildEnv.cmd), from any folder:
rem
rem   build.cmd            Release
rem   build.cmd debug      Debug
rem
rem Signing is not done here: README.md, "Test signing".

setlocal
cd /d "%~dp0"

where msbuild >nul 2>nul
if errorlevel 1 (
    echo build.cmd: msbuild is not on PATH. Open the EWDK build environment first ^(LaunchBuildEnv.cmd on the EWDK ISO^).
    exit /b 1
)

set "CONFIG=Release"
if /i "%~1"=="debug" set "CONFIG=Debug"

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
