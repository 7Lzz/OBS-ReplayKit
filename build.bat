@echo off
setlocal
rem --dev is the fast build (build\OBSReplayKit-dev.exe), --release the optimized one that ships (build\OBSReplayKit.exe); with neither, a double click asks and --no-pause builds dev
set "NO_PAUSE="
for %%a in (%*) do if /i "%%~a"=="--no-pause" set "NO_PAUSE=1"
pushd "%~dp0ReplayKit"
cargo run --quiet -p xtask -- build %*
set "BUILD_RESULT=%ERRORLEVEL%"
popd
if not defined NO_PAUSE pause
exit /b %BUILD_RESULT%
