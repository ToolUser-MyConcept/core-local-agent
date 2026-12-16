# 预装 4 个固定版本 MCP server 到 tools\mcp\（本体不入库，清单见 tools\mcp\manifest.json）。
# 需要 Node.js（filesystem）与 Python 3.11+（fetch/time/search 的 venv）。
# 装完按本机实际文件重算 manifest 哈希（venv 入口 exe 哈希因机器而异，
# 清单哈希是本机信任锚：只在你亲自跑本脚本时更新，之后 Core 启动前逐文件校验）。
# 配置侧把 config.example.json 的 mcp_servers 段抄进
# %USERPROFILE%\.wbagent\config.json 即可，路径用 ${CORE_HOME} 占位，
# Core 启动时展开为程序根目录，不要写本机绝对路径。
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Mcp = Join-Path $Root "tools\mcp"

if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw "未找到 node：先装 Node.js LTS" }
if (-not (Get-Command python -ErrorAction SilentlyContinue)) { throw "未找到 python：先装 Python 3.11+ 并勾选 Add to PATH" }

Write-Host "== filesystem (npm, 固定版本) =="
$Fs = Join-Path $Mcp "filesystem"
New-Item -ItemType Directory -Force $Fs | Out-Null
Push-Location $Fs
try {
    if (-not (Test-Path package.json)) { npm init -y | Out-Null }
    npm install --save-exact "@modelcontextprotocol/server-filesystem@2.4.3"
    if ($LASTEXITCODE -ne 0) { throw "npm install 失败" }
} finally { Pop-Location }

Write-Host "== fetch/time/search (python venv, 固定版本) =="
$Py = Join-Path $Mcp "python"
New-Item -ItemType Directory -Force $Py | Out-Null
if (-not (Test-Path (Join-Path $Py ".venv\Scripts\python.exe"))) {
    python -m venv (Join-Path $Py ".venv")
    if ($LASTEXITCODE -ne 0) { throw "venv 创建失败" }
}
& (Join-Path $Py ".venv\Scripts\python.exe") -m pip install --upgrade pip
& (Join-Path $Py ".venv\Scripts\python.exe") -m pip install `
    "mcp-server-fetch==2026.12.11" "mcp-server-time==2026.12.5" "duckduckgo-mcp-server[browser]==0.7.0"
if ($LASTEXITCODE -ne 0) { throw "pip install 失败" }
# 清单哈希引用的项目文件（记录固定版本来源）
@"
[project]
name = "core-mcp-python"
version = "1.0.0"
requires-python = ">=3.11"
dependencies = [
    "mcp-server-fetch==2026.12.11",
    "mcp-server-time==2026.12.5",
    "duckduckgo-mcp-server[browser]==0.7.0",
]
"@ | Set-Content (Join-Path $Py "pyproject.toml") -Encoding utf8
& (Join-Path $Py ".venv\Scripts\python.exe") -m pip freeze |
    Set-Content (Join-Path $Py "uv.lock") -Encoding utf8

Write-Host "== 重算 manifest 哈希 =="
$ManifestPath = Join-Path $Mcp "manifest.json"
$Manifest = Get-Content $ManifestPath -Raw | ConvertFrom-Json
foreach ($server in $Manifest.servers.PSObject.Properties) {
    foreach ($file in $server.Value.files) {
        $path = $file.path.Replace('${CORE_HOME}', $Root)
        if (-not (Test-Path $path)) { throw "清单文件缺失: $path" }
        $file.sha256 = (Get-FileHash $path -Algorithm SHA256).Hash.ToLower()
    }
}
$Manifest | ConvertTo-Json -Depth 10 | Set-Content $ManifestPath -Encoding utf8
Write-Host "MCP 预装完成。把 config.example.json 的 mcp_servers 段抄进你的 config.json。"
