@echo off
rem Start the Freefall brain installed next to this script.
rem brain\ is the import root and stays ahead of any PYTHONPATH copy.
setlocal
set "HERE=%~dp0"
set "PYTHONNOUSERSITE=1"
set "PYTHONPATH=%HERE%brain;%PYTHONPATH%"
if exist "%HERE%python\python.exe" goto embedded
py -3.12 "%HERE%freefall-brain.py" %*
exit /b %ERRORLEVEL%

:embedded
"%HERE%python\python.exe" "%HERE%freefall-brain.py" %*
exit /b %ERRORLEVEL%
