@echo off
setlocal
set "SCRIPT_DIR=%~dp0"
set "PS_EXE=powershell.exe"
where pwsh.exe >nul 2>&1 && set "PS_EXE=pwsh.exe"

"%PS_EXE%" -STA -NoProfile -ExecutionPolicy Bypass -File "%SCRIPT_DIR%start-windows.ps1" %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo VIcious exited with code %EXIT_CODE%.
    echo "%CMDCMDLINE:"=%" | find /i "/c" >nul && pause
)
exit /b %EXIT_CODE%
