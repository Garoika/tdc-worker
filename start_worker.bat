@echo off
title TDC Cluster - Worker Node
cd /d "%~dp0"

echo Twitch Drops Cluster - Worker Node

:worker_loop
rem 1. Auto-update repository via git fetch & reset
set "BRANCH=main"
if exist ".git" (
    for /f "delims=" %%b in ('git rev-parse --abbrev-ref HEAD 2^>nul') do set "BRANCH=%%b"
)
if "%BRANCH%"=="HEAD" set "BRANCH=main"
if exist ".git" (
    git fetch origin %BRANCH% --quiet 2>nul
    git reset --hard origin/%BRANCH% --quiet 2>nul
)

if not exist "tdc-worker.exe" (
    echo [ERROR] tdc-worker.exe not found!
    timeout /t 5 /nobreak >nul
    goto worker_loop
)

rem 2. Launch GUI dashboard companion if present
if exist "tdc-dashboard.exe" (
    if not defined NO_GUI (
        start "" "tdc-dashboard.exe"
    )
)

tdc-worker.exe
timeout /t 3 /nobreak >nul
echo Restarting Worker Node...
goto worker_loop
