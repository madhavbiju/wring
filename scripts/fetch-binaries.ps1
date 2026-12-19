# Downloads adb + ffmpeg/ffprobe into resources\ for bundling (Windows).
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")
$out = "resources"; New-Item -ItemType Directory -Force $out | Out-Null
$tmp = Join-Path $env:TEMP "wring-fetch"; Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue; New-Item -ItemType Directory $tmp | Out-Null
Invoke-WebRequest https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip -OutFile "$tmp\ff.zip"
Expand-Archive "$tmp\ff.zip" $tmp
Copy-Item "$tmp\ffmpeg-*\bin\ffmpeg.exe","$tmp\ffmpeg-*\bin\ffprobe.exe" $out
Invoke-WebRequest https://dl.google.com/android/repository/platform-tools-latest-windows.zip -OutFile "$tmp\pt.zip"
Expand-Archive "$tmp\pt.zip" $tmp
Copy-Item "$tmp\platform-tools\adb.exe","$tmp\platform-tools\AdbWinApi.dll","$tmp\platform-tools\AdbWinUsbApi.dll" $out
Remove-Item -Recurse -Force $tmp
Get-ChildItem $out
