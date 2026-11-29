@echo off
setlocal
rem Windows PowerShell must use its own modules when launched from PowerShell 7.
set "PSModulePath="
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
echo   1  Development build  - fast, build\OBSReplayKit-dev.exe
echo   2  Release build      - slow and optimized, build\OBSReplayKit.exe
choice /c 12 /n /m "Build which one? [1/2] "
if errorlevel 2 (set "BUILD_KIND=release") else (set "BUILD_KIND=dev")
:run
title ReplayKit %BUILD_KIND% build
powershell -NoProfile -File "%~dp0ReplayKit\scripts\build.ps1" -Build %BUILD_KIND%
set "BUILD_RESULT=%ERRORLEVEL%"
if not defined NO_PAUSE pause
exit /b %BUILD_RESULT%
