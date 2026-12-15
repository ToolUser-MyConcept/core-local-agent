"""语音输入：录音 + 转写。

录音用 Windows 自带的 MCI（winmm.dll），不需要装任何第三方包。
转写：Gemini 走多模态对话接口（音频直接喂模型），其余走旧 ASR 端点；和对话共用同一个 API key。

DeepSeek ASR 规格（2026-12 核实）：
  * 端点 POST https://api.deepseek.com/v1/tools/asr，multipart，字段名 file
  * 只接受 16-bit PCM WAV（单声道）和 Ogg Opus
  * 单段最长 120 秒 / 8 MiB，自动识别语种（含粤语，共 21 种），不支持流式
  * 注意：这是官方文档未列出的实验性端点，上游可能调整路径或字段。
    真要改，改配置里的 asr_endpoint 即可。
"""
import ctypes
from ctypes import wintypes
import os
import struct
import tempfile
import time
import urllib.error
import urllib.request

import proxyutil
import uuid
import wave

mci = ctypes.WinDLL("winmm", use_last_error=True)
mci.mciSendStringW.restype = ctypes.c_int
mci.mciSendStringW.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR,
                              wintypes.UINT, wintypes.HANDLE]
mci.mciGetErrorStringW.argtypes = [wintypes.DWORD, wintypes.LPWSTR, wintypes.UINT]

ALIAS = "wbagent_rec"
MAX_SECONDS = 120
MAX_BYTES = 8 * 1024 * 1024


def _send(cmd):
    buf = ctypes.create_unicode_buffer(256)
    err = mci.mciSendStringW(cmd, buf, 256, None)
    if err:
        ebuf = ctypes.create_unicode_buffer(256)
        mci.mciGetErrorStringW(err, ebuf, 256)
        return err, ebuf.value or ("MCI 错误 %d" % err)
    return 0, buf.value


class Recorder:
    """按一下开始录，再按一下停。录音期间不阻塞调用线程。"""

    def __init__(self, rate=16000):
        self.rate = rate
        self.recording = False
        self.path = None
        self.started = 0.0

    def start(self, path=None):
        if self.recording:
            return False, "已在录音中"
        self.path = path or os.path.join(tempfile.gettempdir(),
                                        "wbagent_voice_%s.wav" % uuid.uuid4().hex[:8])
        cmds = [
            'open new type waveaudio alias %s' % ALIAS,
            'set %s format tag pcm' % ALIAS,
            'set %s bitspersample 16' % ALIAS,
            'set %s channels 1' % ALIAS,
            'set %s samplespersec %d' % (ALIAS, self.rate),
            'set %s alignment 2' % ALIAS,
            'set %s time format ms' % ALIAS,
            'record %s' % ALIAS,
        ]
        for c in cmds:
            err, msg = _send(c)
            if err:
                _send('close %s' % ALIAS)
                return False, "录音启动失败（%s）: %s" % (c, msg)
        self.recording = True
        self.started = time.time()
        return True, self.path

    def stop(self):
        if not self.recording:
            return False, "当前没有在录音"
        err, msg = _send('stop %s' % ALIAS)
        err2, msg2 = _send('save %s "%s"' % (ALIAS, self.path))
        _send('close %s' % ALIAS)
        self.recording = False
        if err or err2:
            return False, "停止录音失败: %s %s" % (msg, msg2)
        return True, self.path

    def cancel(self):
        if self.recording:
            _send('stop %s' % ALIAS)
            _send('close %s' % ALIAS)
            self.recording = False
        try:
            if self.path and os.path.exists(self.path):
                os.remove(self.path)
        except Exception:
            pass


def wav_info(path):
    """返回 (声道数, 采样率, 采样位深, 时长秒)。"""
    with wave.open(path, "rb") as w:
        ch, sw, rate, n = w.getnchannels(), w.getsampwidth(), w.getframerate(), w.getnframes()
    return ch, rate, sw * 8, (n / rate if rate else 0)


def _multipart(field, filename, data, content_type="audio/wav"):
    boundary = uuid.uuid4().hex
    parts = [
        ("--%s\r\n" % boundary).encode(),
        ('Content-Disposition: form-data; name="%s"; filename="%s"\r\n'
         % (field, filename)).encode(),
        ("Content-Type: %s\r\n\r\n" % content_type).encode(),
        data,
        ("\r\n--%s--\r\n" % boundary).encode(),
    ]
    return boundary, b"".join(parts)



def _transcribe_gemini(path, cfg, timeout=60):
    """Gemini 没有专用 ASR 端点：把 WAV 以 base64 喂给多模态模型转写。"""
    import base64
    import json
    key = cfg.get("api_key") or ""
    if not key:
        raise RuntimeError("没有 API key，无法转写")
    if not os.path.isfile(path):
        raise RuntimeError("录音文件不存在: %s" % path)
    size = os.path.getsize(path)
    if size > MAX_BYTES:
        raise RuntimeError("录音过大（%.1f MiB），超过 8 MiB 上限" % (size / 1048576))
    ch, rate, bits, dur = wav_info(path)
    if dur > MAX_SECONDS:
        raise RuntimeError("录音过长（%.0f 秒），超过 120 秒上限" % dur)
    with open(path, "rb") as f:
        data = f.read()
    base = (cfg.get("base_url") or "").rstrip("/")
    payload = {
        "model": cfg.get("model") or "gemini-3.5-flash-lite",
        "messages": [{"role": "user", "content": [
            {"type": "input_audio",
             "input_audio": {"data": base64.b64encode(data).decode("ascii"),
                             "format": "wav"}},
            {"type": "text",
             "text": "逐字转写这段录音，只输出转写出的文字，不要解释。"},
        ]}],
        "max_tokens": 2048,
    }
    req = urllib.request.Request(
        base + "/chat/completions",
        data=json.dumps(payload).encode("utf-8"), method="POST")
    req.add_header("Authorization", "Bearer " + key)
    req.add_header("Content-Type", "application/json")
    try:
        with proxyutil.opener().open(req, timeout=timeout) as r:
            obj = json.loads(r.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as e:
        detail = ""
        try:
            detail = e.read().decode("utf-8", "replace")[:400]
        except Exception:
            pass
        raise RuntimeError("Gemini 转写 HTTP %s: %s" % (e.code, detail)) from e
    except urllib.error.URLError as e:
        raise RuntimeError("Gemini 转写网络错误: %s" % e) from e
    choices = obj.get("choices") or [{}]
    text = (choices[0].get("message") or {}).get("content") or ""
    return text.strip()


def transcribe(path, cfg, timeout=60):
    """把 WAV 转成文字：base_url 是 Gemini 就走 Gemini，否则走旧 ASR 端点。"""
    base = cfg.get("base_url") or ""
    if "generativelanguage.googleapis.com" in base:
        return _transcribe_gemini(path, cfg, timeout)
    return _transcribe_legacy(path, cfg, timeout)


def _transcribe_legacy(path, cfg, timeout=60):
    """把 WAV 送去 DeepSeek ASR，返回识别出的文字。"""
    key = cfg.get("api_key") or ""
    if not key:
        raise RuntimeError("没有 API key，无法转写")
    if not os.path.isfile(path):
        raise RuntimeError("录音文件不存在: %s" % path)

    size = os.path.getsize(path)
    if size > MAX_BYTES:
        raise RuntimeError("录音过大（%.1f MiB），超过 8 MiB 上限" % (size / 1048576))
    ch, rate, bits, dur = wav_info(path)
    if dur > MAX_SECONDS:
        raise RuntimeError("录音过长（%.0f 秒），超过 120 秒上限" % dur)
    if ch != 1 or bits != 16:
        raise RuntimeError("音频格式不对：需要单声道 16-bit，当前 %d 声道 %d 位" % (ch, bits))

    with open(path, "rb") as f:
        data = f.read()

    boundary, body = _multipart("file", os.path.basename(path), data)
    url = cfg.get("asr_endpoint") or "https://api.deepseek.com/v1/tools/asr"
    req = urllib.request.Request(url, data=body, method="POST")
    req.add_header("Authorization", "Bearer " + key)
    req.add_header("Content-Type", "multipart/form-data; boundary=%s" % boundary)
    try:
        with proxyutil.opener().open(req, timeout=timeout) as r:
            raw = r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        detail = ""
        try:
            detail = e.read().decode("utf-8", "replace")[:400]
        except Exception:
            pass
        raise RuntimeError("ASR HTTP %s: %s" % (e.code, detail)) from e
    except urllib.error.URLError as e:
        raise RuntimeError("ASR 网络错误: %s" % e) from e

    import json
    try:
        obj = json.loads(raw)
    except Exception:
        return raw.strip()
    if isinstance(obj, dict):
        for k in ("text", "result", "transcript"):
            if isinstance(obj.get(k), str):
                return obj[k].strip()
    return raw.strip()


if __name__ == "__main__":
    import sys
    sec = float(sys.argv[1]) if len(sys.argv) > 1 else 3
    r = Recorder()
    ok, msg = r.start()
    print("开始录音:", ok, msg)
    if ok:
        time.sleep(sec)
        ok2, msg2 = r.stop()
        print("停止录音:", ok2, msg2)
        if ok2:
            print("格式: 声道=%d 采样率=%d 位深=%d 时长=%.2fs" % wav_info(msg2))
            print("大小: %.1f KB" % (os.path.getsize(msg2) / 1024))
