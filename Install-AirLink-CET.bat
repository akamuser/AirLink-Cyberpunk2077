@echo off
rem One click: build AirLink and install the CET edition into the game folder.
rem   Install-AirLink-CET.bat              build + install
rem   Install-AirLink-CET.bat -WhatIf      show what would happen, change nothing
rem   Install-AirLink-CET.bat -Uninstall   remove it again (settings are kept)
title Install AirLink (CET edition)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0airlink\tools\install-cet-edition.ps1" %*
echo.
pause
