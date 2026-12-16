# Core — Local Agent 首次安装（Windows PowerShell）
# 用法：在仓库根目录 powershell -ExecutionPolicy Bypass -File install.ps1
# 做三件事：下载语音模型、预装 MCP server、生成示例配置。
# 程序本体：用 Release 的 core.exe，或从源码构建（scripts\build_v2.ps1，需 Rust+Node）。
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "== 下载语音模型（约 400MB，只需一次；不需要语音可 Ctrl+C 跳过） =="
& "$PSScriptRoot\scripts\download_models.ps1"

Write-Host "== 预装 MCP server（需 Node + Python 3.11+） =="
& "$PSScriptRoot\scripts\install_mcp.ps1"

$CfgDir = Join-Path $env:USERPROFILE ".wbagent"
$Cfg = Join-Path $CfgDir "config.json"
if (-not (Test-Path $Cfg)) {
    New-Item -ItemType Directory -Force $CfgDir | Out-Null
    Copy-Item "$PSScriptRoot\config.example.json" $Cfg
    Write-Host "已生成示例配置: $Cfg（首次启动在设置里粘贴你自己的 API key）"
} else {
    Write-Host "已有配置 $Cfg，未覆盖。MCP 路径请对照 config.example.json 用 `${CORE_HOME} 占位。"
}
Write-Host ""
Write-Host "安装完成。启动 core.exe（Release 包或 scripts\build_v2.ps1 构建产物），Win+`` 唤面板。"
