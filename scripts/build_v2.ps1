# Core v2 打包（Windows）：前端构建 + Tauri NSIS 安装包
# 产物：src-tauri\target\release\bundle\nsis\*.exe
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未找到 cargo：先装 Rust（https://rustup.rs）"
}
if (-not (Test-Path "frontend\node_modules")) {
    npm --prefix frontend install
}
# 正式图标全套（.ico 等）由占位 icon.png 生成一次即可
if (-not (Test-Path "src-tauri\icons\icon.ico")) {
    npx --yes @tauri-apps/cli@^2 icon src-tauri/icons/icon.png
}
npx --yes @tauri-apps/cli@^2 build --config src-tauri/tauri.conf.json
Write-Host "打包完成，产物在 src-tauri\target\release\bundle\nsis\"
