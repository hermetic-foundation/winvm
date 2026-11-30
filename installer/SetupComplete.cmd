@echo off
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "try{&((Get-Volume -FileSystemLabel WINVM -ea Stop).DriveLetter+':\bootstrap.ps1')}catch{md C:\ProgramData\winvm -Force;$_|Out-File C:\ProgramData\winvm\provision-error;exit 1}"
exit /b %errorlevel%
