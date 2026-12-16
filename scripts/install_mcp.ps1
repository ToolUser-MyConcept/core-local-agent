# 预装 4 个固定版本 MCP server 到 tools\mcp\（本体不入库）。
#
# 供应链规则（2026-12-16 定）：
# - 锁文件随仓库分发并入库：filesystem 的 package.json / package-lock.json，
#   python 的 pyproject.toml / uv.lock / requirements.txt（全量钉版 + 哈希）。
# - 安装只按锁文件走：npm ci（不用 npm install）、
#   pip install --require-hashes -r requirements.txt，不解析新版本。
# - manifest.json 的哈希是仓库钉死的信任锚：装前校验锁文件、装后校验
#   清单全部文件，不符即报错停。禁止装完重算哈希回写 manifest 自动认证
#   ——那等于让被装的东西自己证明自己。更新版本时由维护者在参考机上
#   重新生成锁文件与 manifest 哈希后提交仓库。
# - Python 须为 3.14：uv.lock / requirements.txt 是按 Python 3.14 / Windows
#   解析的，manifest 里 venv 入口 exe 的哈希也来自该环境；版本不同装出的
#   文件哈希对不上，脚本会直接报错而不是放行。
#
# 配置侧把 config.example.json 的 mcp_servers 段抄进
# %USERPROFILE%\.wbagent\config.json 即可，路径用 ${CORE_HOME} 占位，
# Core 启动时展开为程序根目录，不要写本机绝对路径。
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Mcp = Join-Path $Root "tools\mcp"
$ManifestPath = Join-Path $Mcp "manifest.json"

if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw "未找到 node：先装 Node.js LTS" }
if (-not (Get-Command python -ErrorAction SilentlyContinue)) { throw "未找到 python：先装 Python 3.14 并勾选 Add to PATH" }
$PyVer = (& python -c "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')").Trim()
if ($PyVer -ne "3.14") { throw "Python 版本须为 3.14（当前 $PyVer）：MCP 锁文件与 manifest 哈希按 3.14 钉死" }

$Manifest = Get-Content $ManifestPath -Raw | ConvertFrom-Json

function Assert-ManifestFile($File) {
    $path = $File.path.Replace('${CORE_HOME}', $Root)
    if (-not (Test-Path $path)) { throw "清单文件缺失: $path" }
    $actual = (Get-FileHash $path -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $File.sha256.ToLower()) {
        throw "manifest 哈希不符，停止: $path`n  期望 $($File.sha256)`n  实际 $actual"
    }
}

# 装前先校验仓库自带的锁文件（package.json / package-lock.json /
# pyproject.toml / uv.lock）：锁文件本身被篡改时不要按它装任何东西。
Write-Host "== 校验仓库锁文件（manifest 哈希）=="
foreach ($server in $Manifest.servers.PSObject.Properties) {
    foreach ($file in $server.Value.files) {
        # 只认 tools\mcp\<server>\ 下的锁文件，不含 node_modules/.venv 里的同名文件
        if ($file.path -match '\\tools\\mcp\\(filesystem|python)\\[^\\]+$') {
            Assert-ManifestFile $file
        }
    }
}
foreach ($rel in @("filesystem\package.json", "filesystem\package-lock.json",
                   "python\pyproject.toml", "python\uv.lock", "python\requirements.txt")) {
    if (-not (Test-Path (Join-Path $Mcp $rel))) {
        throw "缺少锁文件 tools\mcp\$rel：请确认仓库克隆完整，不要手工生成替代"
    }
}

Write-Host "== filesystem (npm ci，按 package-lock.json) =="
$Fs = Join-Path $Mcp "filesystem"
Push-Location $Fs
try {
    npm ci
    if ($LASTEXITCODE -ne 0) { throw "npm ci 失败" }
} finally { Pop-Location }

Write-Host "== fetch/time/search (python venv，pip --require-hashes) =="
$Py = Join-Path $Mcp "python"
if (-not (Test-Path (Join-Path $Py ".venv\Scripts\python.exe"))) {
    python -m venv (Join-Path $Py ".venv")
    if ($LASTEXITCODE -ne 0) { throw "venv 创建失败" }
}
# uv 建的 venv 没有 pip：ensurepip 用解释器自带轮子补，不联网下载未钉版 pip
if (-not (Test-Path (Join-Path $Py ".venv\Scripts\pip.exe"))) {
    & (Join-Path $Py ".venv\Scripts\python.exe") -m ensurepip --upgrade
    if ($LASTEXITCODE -ne 0) { throw "ensurepip 失败" }
}
# requirements.txt 已是全量闭包（62 包，版本+哈希全钉），--no-deps 防解析器
# 再去解析出锁外版本；不升级 pip 本身（venv 自带即可，避免未钉版下载）。
& (Join-Path $Py ".venv\Scripts\python.exe") -m pip install `
    --require-hashes --no-deps -r (Join-Path $Py "requirements.txt")
if ($LASTEXITCODE -ne 0) { throw "pip install 失败" }

Write-Host "== 校验 manifest 全部文件哈希 =="
foreach ($server in $Manifest.servers.PSObject.Properties) {
    foreach ($file in $server.Value.files) {
        Assert-ManifestFile $file
    }
}
Write-Host "MCP 预装完成且哈希校验通过。把 config.example.json 的 mcp_servers 段抄进你的 config.json。"
