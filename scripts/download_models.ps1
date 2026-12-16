# 首次运行下载语音模型到 <仓库根>\models\voice\（不随仓库分发，约 400MB，只需一次）。
# 来源均为 sherpa-onnx 官方 GitHub Release（k2-fsa/sherpa-onnx）：
# - SenseVoiceSmall int8（中/英/日/韩/粤识别，FunAudioLLM，FunASR 模型许可证）
# - Silero VAD（断句，MIT）
# - Matcha-TTS 中文 Baker + Vocos 声码器（本机合成回退；Baker 数据非商业）
# 模型各自的许可证见 ATTRIBUTION.md。不需要语音可跳过，聊天不受影响。
#
# 供应链校验（2026-12-16 钉死）：每个下载文件都有固定 SHA256，
# 下载后先校验再解压/落位；已存在的文件也校验，不符则同轮重新下载官方包替换
# （旧版模型哈希不同是正常情况，不留半删状态）；新下载校验失败删除并报错停。哈希来源：
# - sensevoice / matcha 压缩包与 silero_vad.onnx：GitHub API release asset
#   digest（gh api repos/k2-fsa/sherpa-onnx/releases/tags/<tag>，2026-12-16），
#   并已实际下载复算一致。
# - vocos-22khz-univ.onnx：该 asset 无 API digest，2026-12-16 实际下载
#   （大小与 API 记录的 53884024 字节一致）后计算。
# - 压缩包内解压文件：2026-12-16 从上述已校验压缩包解出后计算，
#   用于校验已存在的解压结果。
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Dest = Join-Path $Root "models\voice"
$Base = "https://github.com/k2-fsa/sherpa-onnx/releases/download"
New-Item -ItemType Directory -Force $Dest | Out-Null
$Tmp = Join-Path ([IO.Path]::GetTempPath()) ("core-models-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force $Tmp | Out-Null

function Fetch($Url, $Path) {
    Write-Host "下载 $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Path -Headers @{ "User-Agent" = "core-local-agent" }
}

function Test-Sha256($Path, $Expected) {
    return (Get-FileHash $Path -Algorithm SHA256).Hash.ToLower() -eq $Expected.ToLower()
}

function Assert-Sha256($Path, $Expected, $Label) {
    $actual = (Get-FileHash $Path -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $Expected.ToLower()) {
        Remove-Item $Path -Force -ErrorAction SilentlyContinue
        throw "SHA256 校验失败，已删除: $Label`n  期望 $Expected`n  实际 $actual"
    }
    Write-Host "校验通过 $Label"
}

try {
    $Archives = @(
        @{ Url = "$Base/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2"
           Sha256 = "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e"
           Sub = "sensevoice"
           Files = @{
               "model.int8.onnx" = "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51"
               "tokens.txt"      = "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc"
           } },
        @{ Url = "$Base/tts-models/matcha-icefall-zh-baker.tar.bz2"
           Sha256 = "50ce9aedada3052c8d88dd7d01efe8058c387c5efb167398c0eb89bbd3afb0aa"
           Sub = "matcha"
           Files = @{
               "model-steps-3.onnx" = "7f5461d0b14fe60f81d0b2d8ab54f01c84d3413083a578b397e28c64418ea00a"
               "tokens.txt"         = "56209b2bf609d5ac1d66ede6dae7bf5254bd3f8aa24c4a6823713d5b884d87ba"
               "lexicon.txt"        = "38b886d46aefa50da6322a64d72fd595d5f4fae1051adb160d647541b1e0a4a2"
               "number.fst"         = "743f402181fcfebf76cc2f0546b71fa26476e626fbe4e460fb7b4c3a7a8bd5bd"
               "date.fst"           = "eb8aa079ae3cb81d8f4404992f39d61a0cb990947512b5b8d1e54d1f6980e718"
               "phone.fst"          = "1ac2b6fa56b1442320c4de7db08353bab8963a2b57f365eebcdd3a2d3562f8d7"
           } }
    )
    foreach ($a in $Archives) {
        $outDir = Join-Path $Dest $a.Sub
        $ready = $true
        foreach ($name in $a.Files.Keys) {
            $p = Join-Path $outDir $name
            if (Test-Path $p) {
                if (Test-Sha256 $p $a.Files[$name]) {
                    Write-Host "校验通过 $($a.Sub)\$name（已存在）"
                } else {
                    Write-Host "已存在但哈希不符（旧版模型？），将重新下载替换: $($a.Sub)\$name"
                    $ready = $false
                }
            } else { $ready = $false }
        }
        if ($ready) { Write-Host "已存在且校验通过，跳过 $($a.Sub)"; continue }
        $arc = Join-Path $Tmp ([IO.Path]::GetFileName($a.Url))
        Fetch $a.Url $arc
        Assert-Sha256 $arc $a.Sha256 ([IO.Path]::GetFileName($a.Url))
        $extract = Join-Path $Tmp $a.Sub
        New-Item -ItemType Directory -Force $extract | Out-Null
        tar -xf $arc -C $extract
        if ($LASTEXITCODE -ne 0) { throw "解压失败: $arc" }
        New-Item -ItemType Directory -Force $outDir | Out-Null
        Get-ChildItem $extract -Recurse -File | Where-Object {
            $a.Files.Keys -contains $_.Name
        } | ForEach-Object { Copy-Item $_.FullName (Join-Path $outDir $_.Name) -Force }
        foreach ($name in $a.Files.Keys) {
            $p = Join-Path $outDir $name
            if (-not (Test-Path $p)) { throw "解压后缺少文件: $($a.Sub)\$name" }
            Assert-Sha256 $p $a.Files[$name] "$($a.Sub)\$name"
        }
        Write-Host "完成 $($a.Sub)"
    }
    $Singles = @(
        @{ Url = "$Base/asr-models/silero_vad.onnx"; Rel = "silero_vad.onnx"
           Sha256 = "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6" },
        @{ Url = "$Base/vocoder-models/vocos-22khz-univ.onnx"; Rel = "matcha\vocos-22khz-univ.onnx"
           Sha256 = "0574a135aa1db2de6e181050db2ec528496cacd4a4701fc5d7faf9f9804c0081" }
    )
    foreach ($s in $Singles) {
        $path = Join-Path $Dest $s.Rel
        if (Test-Path $path) {
            if (Test-Sha256 $path $s.Sha256) {
                Write-Host "已存在且校验通过，跳过 $($s.Rel)"; continue
            }
            Write-Host "已存在但哈希不符（旧版模型？），将重新下载替换: $($s.Rel)"
        }
        $tmpFile = Join-Path $Tmp ([IO.Path]::GetFileName($s.Url))
        Fetch $s.Url $tmpFile
        Assert-Sha256 $tmpFile $s.Sha256 $s.Rel
        New-Item -ItemType Directory -Force (Split-Path -Parent $path) | Out-Null
        Move-Item $tmpFile $path -Force
        Write-Host "完成 $($s.Rel)"
    }
} finally {
    Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host "语音模型就绪: $Dest"
