@echo off
rem Builds a release from scratch (fresh sources, tests, exe) into dist\: the player's
rem zip and the source zip the LGPL asks for. Needs what build-deps.cmd does.
setlocal
cd /d "%~dp0.." || exit /b 1

rem The source zip is the commit: what's built must be committed.
git diff --quiet HEAD || (echo Commit your changes first: the source zip is made from the commit. & exit /b 1)

rem Unpacked sources go, so the release is the archives plus our patches only.
for /d %%d in (deps\src\ffmpeg-* deps\src\libbluray-*) do rd /s /q "%%d" || exit /b 1
call scripts\build-deps.cmd all || exit /b 1

cargo test --release || exit /b 1
cargo build --release || exit /b 1

for /f "tokens=3" %%v in ('findstr /b /c:"version = " Cargo.toml') do set "VERSION=%%~v"
set "OUT=dist\KBluRay-%VERSION%"
if exist "%OUT%" rd /s /q "%OUT%"
if exist "%OUT%-windows-x64.zip" del "%OUT%-windows-x64.zip"
mkdir "%OUT%\licenses" || exit /b 1
copy /y target\release\kbluray.exe "%OUT%\" >nul || exit /b 1
copy /y README.md "%OUT%\" >nul || exit /b 1
copy /y CHANGELOG.md "%OUT%\" >nul || exit /b 1
copy /y docs\kbluray.html "%OUT%\" >nul || exit /b 1
copy /y LICENSE "%OUT%\" >nul || exit /b 1
copy /y licenses\* "%OUT%\licenses\" >nul || exit /b 1
rem Windows' bsdtar: Compress-Archive (PowerShell 5.1) writes \ in the zip's paths.
"%SystemRoot%\System32\tar.exe" -a -cf "%OUT%-windows-x64.zip" -C dist "KBluRay-%VERSION%" || exit /b 1
echo Built %CD%\%OUT%-windows-x64.zip

rem The source: the libraries' archives, and this repository without the built libraries.
set "SRC=%OUT%-source"
if exist "%SRC%" rd /s /q "%SRC%"
if exist "%SRC%.zip" del "%SRC%.zip"
mkdir "%SRC%\deps" || exit /b 1
for %%f in (deps\src\ffmpeg-*.tar.xz deps\src\libbluray-*.tar.gz deps\src\libudfread-*.tar.gz deps\src\freetype-*.tar.xz deps\src\freetype2.wrap) do copy /y "%%f" "%SRC%\deps\" >nul || exit /b 1
git archive --format=tar --prefix=kbluray/ HEAD -- . ":(exclude)native" | "%SystemRoot%\System32\tar.exe" -x -C "%SRC%" || exit /b 1
"%SystemRoot%\System32\tar.exe" -a -cf "%SRC%.zip" -C dist "KBluRay-%VERSION%-source" || exit /b 1
echo Built %CD%\%SRC%.zip
