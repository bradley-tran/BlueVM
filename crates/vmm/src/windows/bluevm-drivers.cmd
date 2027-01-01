@echo off
rem Windows Setup runs this before the first login. It installs the drivers for
rem the devices of BlueVM from the virtio-win CD.
setlocal
set log=%SystemRoot%\Temp\bluevm.log
for %%d in (D E F G H I J K L M) do if exist %%d:\virtio-win_license.txt set cd=%%d:
if not defined cd echo no virtio-win CD >> %log% & exit /b 0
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
for %%n in (NetKVM viogpudo vioinput vioserial viorng viofs Balloon) do (
  if exist %cd%\%%n\%system%\amd64 (
    if "%system%"=="w7" (
      pnputil.exe -i -a %cd%\%%n\%system%\amd64\*.inf >> %log% 2>&1
    ) else if "%system%"=="w8" (
      pnputil.exe -i -a %cd%\%%n\%system%\amd64\*.inf >> %log% 2>&1
    ) else if "%system%"=="w8.1" (
      pnputil.exe -i -a %cd%\%%n\%system%\amd64\*.inf >> %log% 2>&1
    ) else (
      pnputil.exe /add-driver %cd%\%%n\%system%\amd64\*.inf /install >> %log% 2>&1
    )
  )
)
exit /b 0
