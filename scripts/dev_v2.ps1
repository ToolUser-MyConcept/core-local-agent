# Core v2 开发启动（Windows）：Tauri 壳 + React 界面 + Rust 核心（全 Rust，无 Python）
# 前置：Rust 工具链、Node.js；首次运行自动装前端依赖。
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未找到 cargo：先装 Rust（https://rustup.rs）"
}
if (-not (Test-Path "frontend\node_modules")) {
    npm --prefix frontend install
}
# Tauri CLI 用 npx 免全局安装
npx --yes @tauri-apps/cli@^2 dev --config src-tauri/tauri.conf.json
