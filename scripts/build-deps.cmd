@echo off
rem Builds the trimmed FFmpeg, libbluray and kbdec as static libraries into native\windows (see build-deps.sh).
rem Usage: build-deps.cmd [all^|sources^|libbluray^|kbdec^|bdj]   (sources: only download and unpack into deps\src; the others rebuild only that one)
rem Needs: Visual Studio C++ build tools, MSYS2 in C:\msys64 with make, nasm and
rem diffutils, and meson + ninja from pip (py -m pip install --user meson ninja).
setlocal
rem call: in for /f, a command that starts with a quoted path loses its quotes
for /f "usebackq delims=" %%i in (`call "%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "VSDIR=%%i"
call "%VSDIR%\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
set MSYS2_PATH_TYPE=inherit
C:\msys64\usr\bin\bash.exe -lc "cd \"$(cygpath -u '%~dp0')\" && ./build-deps.sh %*"
