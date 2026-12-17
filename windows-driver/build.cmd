@echo off
rem This Source Code Form is subject to the terms of the Mozilla Public
rem License, v. 2.0. If a copy of the MPL was not distributed with this
rem file, You can obtain one at https://mozilla.org/MPL/2.0/.
rem
rem Paradiso Windows sound card, STAGE 1, NOT YET BUILT.
rem
rem Builds ParadisoCard.sys (x64) and gathers the driver package (the .sys,
rem the stamped .inf and, if Inf2Cat is found, the unsigned .cat) in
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

set "OUT=x64\%CONFIG%"
set "PKG=build\%CONFIG%\package"
if exist "build\%CONFIG%" rmdir /s /q "build\%CONFIG%"
mkdir "%PKG%"

if not exist "%OUT%\ParadisoCard.sys" (
    echo build.cmd: %OUT%\ParadisoCard.sys was not produced.
    exit /b 1
)
copy /y "%OUT%\ParadisoCard.sys" "%PKG%\" >nul

rem The stamped INF: in the output folder, or in its package subfolder
rem (which of the two depends on the WDK's packaging settings).
if exist "%OUT%\ParadisoCard.inf" (
    copy /y "%OUT%\ParadisoCard.inf" "%PKG%\" >nul
) else if exist "%OUT%\ParadisoCard\ParadisoCard.inf" (
    copy /y "%OUT%\ParadisoCard\ParadisoCard.inf" "%PKG%\" >nul
) else (
    echo build.cmd: no stamped ParadisoCard.inf under %OUT%.
    exit /b 1
)

where inf2cat >nul 2>nul
if errorlevel 1 (
    echo build.cmd: Inf2Cat is not on PATH; the package has no catalog yet. README.md, "Test signing", step 3.
) else (
    inf2cat /driver:"%PKG%" /os:10_X64
    if errorlevel 1 (
        echo build.cmd: Inf2Cat failed.
        exit /b 1
    )
)

echo build.cmd: package in %CD%\%PKG%
dir /b "%PKG%"
exit /b 0
