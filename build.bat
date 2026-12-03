@echo off
setlocal
rem --dev is the fast build (build\OBSReplayKit-dev.exe), --release the optimized one that ships (build\OBSReplayKit.exe); with neither, a double click asks and --no-pause builds dev
set "BUILD_KIND="
set "NO_PAUSE="
:args
if "%~1"=="" goto argsdone
if /i "%~1"=="--no-pause" (
    set "NO_PAUSE=1"
    shift
    goto args
)
if /i "%~1"=="--dev" goto kind
if /i "%~1"=="--release" goto kind
echo Unknown argument: %~1
echo Use --dev or --release, and --no-pause to skip the prompt and the pause.
exit /b 2
:kind
if defined BUILD_KIND (
    echo Pass only one of --dev and --release.
    exit /b 2
)
set "BUILD_KIND=%~1"
set "BUILD_KIND=%BUILD_KIND:~2%"
shift
goto args
:argsdone
if defined BUILD_KIND goto run
if defined NO_PAUSE (
    set "BUILD_KIND=dev"
    goto run
)
rem esc is the ansi escape char for the colored menu below; if the capture fails the menu prints uncolored
for /f %%a in ('echo prompt $E ^| cmd') do set "ESC=%%a"
rem the replaykit wordmark for this prompt screen, figlet standard font (width 52)
set "ART1= ____  _____ ____  _        _ __   ___  _____ _____"
set "ART2=|  _ \| ____|  _ \| |      / \\ \ / / |/ /_ _|_   _|"
set "ART3=| |_) |  _| | |_) | |     / _ \\ V /| ' / | |  | |"
set "ART4=|  _ <| |___|  __/| |___ / ___ \| | | . \ | |  | |"
set "ART5=|_| \_\_____|_|   |_____/_/   \_\_| |_|\_\___| |_|"
rem delayed expansion only here so the | < and ) in the art lines echo as text instead of reparsing
setlocal EnableDelayedExpansion
set "ARTW=52"
rem mode gives the console width, and the Columns label it prints is english only, so a translated or console-less run leaves the wordmark at the left edge
set "COLS=0"
for /f "tokens=2 delims=:" %%a in ('mode con 2^>nul ^| findstr /c:"Columns:"') do set /a COLS=%%a
set /a PAD="(COLS-ARTW)/2"
if !PAD! LSS 1 set "PAD=0"
set "INDENT="
for /l %%i in (1,1,!PAD!) do set "INDENT=!INDENT! "
set "YELLOW="
set "GREEN="
set "RESET="
if defined ESC set "YELLOW=%ESC%[33m"
if defined ESC set "GREEN=%ESC%[32m"
if defined ESC set "RESET=%ESC%[0m"
echo.
echo !INDENT!!ART1!
echo !INDENT!!ART2!
echo !INDENT!!ART3!
echo !INDENT!!ART4!
echo !INDENT!!ART5!
echo.
echo !YELLOW!  1  Development build  - fast, build\OBSReplayKit-dev.exe!RESET!
echo !GREEN!  2  Release build      - slow and optimized, build\OBSReplayKit.exe!RESET!
endlocal
choice /c 12 /n /m "Build which one? [1/2] "
if errorlevel 2 (
    set "BUILD_KIND=release"
) else if errorlevel 1 (
    set "BUILD_KIND=dev"
) else (
    exit /b 1
)
:run
title ReplayKit %BUILD_KIND% build
echo Starting %BUILD_KIND% build...
pushd "%~dp0ReplayKit"
if defined NO_PAUSE (
    cargo run --quiet -p xtask -- build --%BUILD_KIND% --no-pause
) else (
    cargo run --quiet -p xtask -- build --%BUILD_KIND%
)
set "BUILD_RESULT=%ERRORLEVEL%"
popd
if not defined NO_PAUSE pause
exit /b %BUILD_RESULT%
