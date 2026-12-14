# Core — Local Agent 安装脚本（Windows PowerShell）
# 用法：在仓库根目录右键「使用 PowerShell 运行」，或 powershell -ExecutionPolicy Bypass -File install.ps1
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

Write-Host "== 检查 Python =="
python --version
if ($LASTEXITCODE -ne 0) { throw "未找到 Python，请先安装 Python 3.11+ 并勾选 Add to PATH" }

Write-Host "== 安装依赖 =="
python -m pip install -r requirements.txt

Write-Host "== 编译动效宿主 host.exe =="
& "$PSScriptRoot\code\agent\assets\live2d\host\build.ps1"

Write-Host "== 下载语音模型（约 400MB，只需一次；不需要语音可 Ctrl+C 跳过） =="
python scripts\download_models.py

Write-Host ""
Write-Host "安装完成。启动：python code\agent\agent.py"
Write-Host "首次启动后打开设置，粘贴你自己的 API key（自动识别服务商）。"
