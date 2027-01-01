@echo off
rem Windows runs this at the first login. It installs the agents for the
rem clipboard, the clock and the disk space from the virtio-win CD, and the
rem service that lets the desktop follow the size of the console. Then it sets
rem the time zone.
setlocal
set log=%SystemRoot%\Temp\bluevm.log
for %%d in (D E F G H I J K L M) do if exist %%d:\virtio-win-guest-tools.exe set cd=%%d:
if not defined cd echo no virtio-win CD >> %log% & goto zone
set system=w11
rem The third number of the version, such as 7601, 9600, 19045 or 26300.
for /f "tokens=6 delims=[.] " %%b in ('ver') do (
  if %%b lss 9200 (
    set system=w7
  ) else if %%b lss 9600 (
    set system=w8
  ) else if %%b lss 10240 (
    set system=w8.1
  ) else if %%b lss 22000 (
    set system=w10
  )
)
set to=%ProgramFiles%\BlueVM
mkdir "%to%"
rem The service starts the other program from its own folder. Windows 7 has no viogpudo driver.
if exist %cd%\viogpudo\%system%\amd64\vgpusrv.exe (
  copy /y %cd%\viogpudo\%system%\amd64\vgpusrv.exe "%to%" >> %log% 2>&1
  copy /y %cd%\viogpudo\%system%\amd64\viogpuap.exe "%to%" >> %log% 2>&1
  "%to%\vgpusrv.exe" -i >> %log% 2>&1
)
%cd%\virtio-win-guest-tools.exe /install /quiet /norestart >> %log% 2>&1
echo guest tools: %errorlevel% >> %log%
rem The shared folders. This service cannot start until WinFsp is installed.
sc.exe config VirtioFsSvc start= auto >> %log% 2>&1
:zone
rem Setup does not ask for the time zone. BlueVM writes the one of the host here.
rem Windows sets its own guess a second after the login, so this waits for it.
ping.exe -n 11 127.0.0.1 > nul
tzutil.exe /s "@TIME_ZONE@" >> %log% 2>&1
echo time zone: %errorlevel% >> %log%
exit /b 0
