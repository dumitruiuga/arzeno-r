@echo off
rem Publishes a new version: double-click, or "release minor", "release 0.18.0", "release --dry-run". See scripts/release.js.
cd /d "%~dp0"
node scripts\release.js %*
set RESULT=%ERRORLEVEL%
if "%~1"=="" pause
exit /b %RESULT%
