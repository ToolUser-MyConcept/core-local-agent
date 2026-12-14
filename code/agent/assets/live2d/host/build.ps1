# 编译动效宿主 host.exe（WebView2 透明宿主，源码 host.cs）
# 需要：Windows 自带 .NET Framework csc（C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe）
# WebView2 SDK 从 NuGet 官方源下载（Microsoft.Web.WebView2），只取托管 DLL 与原生 loader。
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$sdkVer = "1.0.2903.40"
$pkg = "microsoft.web.webview2.$sdkVer.nupkg"
if (-not (Test-Path "Microsoft.Web.WebView2.Core.dll")) {
    Write-Host "下载 WebView2 SDK $sdkVer ..."
    Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/microsoft.web.webview2/$sdkVer/$pkg" -OutFile $pkg
    Expand-Archive $pkg -DestinationPath sdk -Force
    Copy-Item "sdk\lib\net462\Microsoft.Web.WebView2.Core.dll" .
    Copy-Item "sdk\lib\net462\Microsoft.Web.WebView2.WinForms.dll" .
    New-Item -ItemType Directory -Force "runtimes\win-x64\native" | Out-Null
    Copy-Item "sdk\runtimes\win-x64\native\WebView2Loader.dll" "runtimes\win-x64\native\"
    Remove-Item $pkg; Remove-Item sdk -Recurse -Force
}

$csc = "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
& $csc /nologo /target:winexe /out:host.exe `
    /win32manifest:host.manifest `
    /reference:Microsoft.Web.WebView2.Core.dll `
    /reference:System.Drawing.dll `
    host.cs
if ($LASTEXITCODE -ne 0) { throw "host.exe 编译失败" }
Write-Host "host.exe 编译完成"
