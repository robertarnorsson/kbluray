@echo off
rem Builds the release player, with native\windows inside it, as kbluray.exe in the
rem project root: the one file to run or hand around.
cd /d "%~dp0.." || exit /b 1
cargo build --release || exit /b 1
copy /y target\release\kbluray.exe kbluray.exe >nul || exit /b 1
echo Built %CD%\kbluray.exe
