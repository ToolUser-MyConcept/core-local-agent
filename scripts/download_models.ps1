# 首次运行下载语音模型到 <仓库根>\models\voice\（不随仓库分发，约 400MB，只需一次）。
# 来源均为 sherpa-onnx 官方 GitHub Release（k2-fsa/sherpa-onnx）：
# - SenseVoiceSmall int8（中/英/日/韩/粤识别，FunAudioLLM，FunASR 模型许可证）
# - Silero VAD（断句，MIT）
# - Matcha-TTS 中文 Baker + Vocos 声码器（本机合成回退；Baker 数据非商业）
# 模型各自的许可证见 ATTRIBUTION.md。不需要语音可跳过，聊天不受影响。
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

try {
    $Archives = @(
        @{ Url = "$Base/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2"
           Sub = "sensevoice"; Wanted = @("model.int8.onnx", "tokens.txt") },
        @{ Url = "$Base/tts-models/matcha-icefall-zh-baker.tar.bz2"
           Sub = "matcha"; Wanted = @("model-steps-3.onnx") }
    )
    foreach ($a in $Archives) {
        $outDir = Join-Path $Dest $a.Sub
        $ready = $true
        foreach ($w in $a.Wanted) {
            if (-not (Test-Path (Join-Path $outDir $w))) { $ready = $false }
        }
        if ($ready) { Write-Host "已存在，跳过 $($a.Sub)"; continue }
        $arc = Join-Path $Tmp ([IO.Path]::GetFileName($a.Url))
        Fetch $a.Url $arc
        $extract = Join-Path $Tmp $a.Sub
        New-Item -ItemType Directory -Force $extract | Out-Null
        tar -xf $arc -C $extract
        if ($LASTEXITCODE -ne 0) { throw "解压失败: $arc" }
        New-Item -ItemType Directory -Force $outDir | Out-Null
        Get-ChildItem $extract -Recurse -File | Where-Object {
            $a.Wanted -contains $_.Name -or $_.Extension -in ".txt", ".fst"
        } | ForEach-Object { Copy-Item $_.FullName (Join-Path $outDir $_.Name) -Force }
        Write-Host "完成 $($a.Sub)"
    }
    $Singles = @(
        @{ Url = "$Base/asr-models/silero_vad.onnx"; Rel = "silero_vad.onnx" },
        @{ Url = "$Base/vocoder-models/vocos-22khz-univ.onnx"; Rel = "matcha\vocos-22khz-univ.onnx" }
    )
    foreach ($s in $Singles) {
        $path = Join-Path $Dest $s.Rel
        if (Test-Path $path) { Write-Host "已存在，跳过 $($s.Rel)"; continue }
        New-Item -ItemType Directory -Force (Split-Path -Parent $path) | Out-Null
        Fetch $s.Url $path
        Write-Host "完成 $($s.Rel)"
    }
} finally {
    Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host "语音模型就绪: $Dest"
