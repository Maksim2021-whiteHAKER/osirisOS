@echo off
setlocal

rem Thin wrapper: all logic is in makehdd.py - it finds paths itself,
rem walking up from this folder. Keep the .bat and makehdd.py together.
echo =================================================
echo   OSIRIS Disk Builder - Rust kernel, boot 16a
echo =================================================
echo.

where python >nul 2>&1 || (echo [ERROR] Python not found & goto error)
python "%~dp0makehdd.py"
if errorlevel 1 goto error
echo.
goto end

:error
echo.
echo   BUILD FAILED - see the last [ERROR] line above
:end
pause
