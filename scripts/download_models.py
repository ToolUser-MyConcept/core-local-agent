#!/usr/bin/env python3
"""首次运行下载语音模型到 <仓库根>/models/voice/（不随仓库分发）。

来源均为 sherpa-onnx 官方 GitHub Release（k2-fsa/sherpa-onnx）：
- SenseVoiceSmall int8（中/英/日/韩/粤识别，FunAudioLLM，FunASR 模型许可证）
- Silero VAD（断句，MIT）
- Matcha-TTS 中文 Baker + Vocos 声码器（本机合成回退；Baker 数据非商业）
模型各自的许可证见 ATTRIBUTION.md。下载约 400MB，只需一次。
"""
import os
import shutil
import sys
import tarfile
import tempfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEST = os.path.join(ROOT, "models", "voice")
BASE = "https://github.com/k2-fsa/sherpa-onnx/releases/download"
ARCHIVES = [
    (f"{BASE}/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
     "sensevoice", ("model.int8.onnx", "tokens.txt")),
    (f"{BASE}/tts-models/matcha-icefall-zh-baker.tar.bz2",
     "matcha", ("model-steps-3.onnx",)),
]
SINGLES = [
    (f"{BASE}/asr-models/silero_vad.onnx", "silero_vad.onnx"),
    (f"{BASE}/vocoder-models/vocos-22khz-univ.onnx",
     os.path.join("matcha", "vocos-22khz-univ.onnx")),
]


def fetch(url, path):
    print("下载", url)
    req = urllib.request.Request(url, headers={"User-Agent": "core-local-agent"})
    with urllib.request.urlopen(req) as r, open(path, "wb") as f:
        shutil.copyfileobj(r, f, 1024 * 256)


def main():
    os.makedirs(DEST, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        for url, sub, wanted in ARCHIVES:
            out_dir = os.path.join(DEST, sub)
            if all(os.path.isfile(os.path.join(out_dir, w)) for w in wanted):
                print("已存在，跳过", sub)
                continue
            arc = os.path.join(tmp, os.path.basename(url))
            fetch(url, arc)
            os.makedirs(out_dir, exist_ok=True)
            with tarfile.open(arc) as tf:
                for m in tf.getmembers():
                    name = os.path.basename(m.name)
                    if name in wanted or name.endswith((".txt", ".fst")):
                        src = tf.extractfile(m)
                        if src:
                            with open(os.path.join(out_dir, name), "wb") as f:
                                shutil.copyfileobj(src, f)
            print("完成", sub)
        for url, rel in SINGLES:
            path = os.path.join(DEST, rel)
            if os.path.isfile(path):
                print("已存在，跳过", rel)
                continue
            os.makedirs(os.path.dirname(path), exist_ok=True)
            fetch(url, path)
            print("完成", rel)
    print("语音模型就绪:", DEST)


if __name__ == "__main__":
    sys.exit(main())
