# -*- coding: utf-8 -*-
"""语音通话模式：本机聆听（Silero VAD + SenseVoice 转写）+ 神经语音合成。

  * 识别 sherpa-onnx SenseVoice int8（中/英/日/韩/粤，中文优先），本机离线
  * 断句 Silero VAD，最后一个音节后静默满 2 秒打包一句
  * 合成 微软神经语音 edge-tts（zh-CN-XiaoxiaoNeural，用户 2026-12-14 选定，
    联网合成、活人感强）；断网/失败自动回退本机 Matcha，不哑
  * 打断 播放中检测到人声（VAD + 电平门限，防扬声器回声自打断）立即停播

模型目录：<仓库根>/models/voice/（sensevoice/ matcha/ silero_vad.onnx，首次运行用 scripts/download_models.py 下载）
"""
import datetime
import os
import queue
import re
import threading
import time

import numpy as np

MODEL_DIR = os.environ.get("WBAGENT_VOICE_MODELS") or os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    "models", "voice")
SAMPLE_RATE = 16000
FRAME = 512                      # Silero VAD 窗口（32ms @16k）
SILENCE_SECONDS = 2.0            # 用户定：最后音节后静默 2 秒发送
MAX_UTTERANCE = 60.0             # 单句上限，防环境噪音无限录
VOICE_LOG = os.path.join(os.path.expanduser("~"), ".wbagent", "voice.log")
OUT_RATE = 24000                 # 播放采样率（edge-tts 原生 24k，Matcha 重采样对齐）
EDGE_VOICE = "zh-CN-XiaoxiaoNeural"   # 微软神经语音：晓晓，温暖自然女声
EDGE_RATE = "+6%"                # 语速略快于默认，接近正常说话


def _proxy():
    """edge-tts 用的代理：环境变量优先，其次 Windows 系统代理设置。"""
    for k in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy",
              "ALL_PROXY", "all_proxy"):
        v = os.environ.get(k)
        if v:
            return v
    try:
        import winreg
        with winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Internet Settings"
        ) as key:
            enable, _ = winreg.QueryValueEx(key, "ProxyEnable")
            server, _ = winreg.QueryValueEx(key, "ProxyServer")
            if enable and server:
                return "http://" + server.split(";")[0].split("=")[-1]
    except Exception:
        pass
    return None


def _vlog(msg):
    """语音链路诊断日志（2026-12-14 光听不说话后加）：只记电平/段/转写。"""
    try:
        os.makedirs(os.path.dirname(VOICE_LOG), exist_ok=True)
        if os.path.isfile(VOICE_LOG) and os.path.getsize(VOICE_LOG) > 1048576:
            os.replace(VOICE_LOG, VOICE_LOG + ".1")
        with open(VOICE_LOG, "a", encoding="utf-8") as f:
            f.write("%s %s\n" % (datetime.datetime.now().strftime(
                "%Y-%m-%d %H:%M:%S"), msg))
    except Exception:
        pass


def models_ready():
    need = [
        os.path.join(MODEL_DIR, "sensevoice", "model.int8.onnx"),
        os.path.join(MODEL_DIR, "sensevoice", "tokens.txt"),
        os.path.join(MODEL_DIR, "matcha", "model-steps-3.onnx"),
        os.path.join(MODEL_DIR, "matcha", "vocos-22khz-univ.onnx"),
        os.path.join(MODEL_DIR, "silero_vad.onnx"),
    ]
    return all(os.path.isfile(p) for p in need)


def _pick_input_device(sd):
    """优先本机麦克风阵列（MME 16k 直采），避开虚拟麦克风/蓝牙断开设备。"""
    cands = []
    for i, d in enumerate(sd.query_devices()):
        if d["max_input_channels"] <= 0:
            continue
        name = d["name"]
        api = sd.query_hostapis(d["hostapi"])["name"]
        if any(k in name for k in ("虚拟", "Virtual", "立体声混音", "Stereo Mix",
                                   "声音映射器", "主声音捕获", "Hands-Free")):
            continue
        score = 0
        if "麦克风阵列" in name:
            score += 10
        if "麦克风" in name or "Mic" in name:
            score += 5
        if api == "MME":
            score += 3
        elif api == "Windows WASAPI":
            score += 2
        cands.append((score, i, name, api, int(d["default_samplerate"]),
                      min(2, int(d["max_input_channels"]))))
    if not cands:
        return None, SAMPLE_RATE, "系统默认", 1
    cands.sort(reverse=True)
    _, idx, name, api, rate, chans = cands[0]
    # WASAPI 只接受设备原生采样率，采完再降到 16k；MME 可直接 16k
    return idx, (rate if api == "Windows WASAPI" else SAMPLE_RATE), \
        "%s (%s)" % (name, api), chans


class VoiceEngine:
    """回调（均在工作线程调用，界面层需自行切回主线程）：
       on_utterance(text)      一句话转写完成
       on_state(state)         listening / thinking / speaking / off
       on_level(level)         0~1 电平（聆听=麦克风，播放=合成音量）
       on_error(msg)
    """

    def __init__(self, on_utterance, on_state=None, on_level=None,
                 on_error=None, volume_approver=None):
        # volume_approver(title, detail)->bool：调系统音量前必须经用户
        # 弹窗同意（2026-12-15 用户规则）；None 时走 Rust 门控
        # confirm_always，门控不可用即拒绝，绝不擅自碰音量。
        self._volume_approver = volume_approver
        self.on_utterance = on_utterance
        self.on_state = on_state or (lambda s: None)
        self.on_level = on_level or (lambda v: None)
        self.on_error = on_error or (lambda m: None)
        self.active = False
        self.speaking = False
        self.thinking = False
        self.device_name = ""
        self._stop = threading.Event()
        self._frames = queue.Queue(maxsize=400)
        self._recognizer = None
        self._vad = None
        self._tts = None
        self._load_lock = threading.Lock()
        self._play_buf = np.zeros(0, dtype=np.float32)
        self._play_lock = threading.Lock()
        self._play_stop = threading.Event()
        self._last_spoken = ""
        self._barge_armed = False
        self._echo_rms = 0.0
        self._gain = 1.0
        self._generation = 0
        self._volume_thread = None

    # ------------------------------------------------------------ 模型
    def _load(self):
        with self._load_lock:
            if self._recognizer is not None:
                return
            import sherpa_onnx
            self._recognizer = sherpa_onnx.OfflineRecognizer.from_sense_voice(
                model=os.path.join(MODEL_DIR, "sensevoice", "model.int8.onnx"),
                tokens=os.path.join(MODEL_DIR, "sensevoice", "tokens.txt"),
                num_threads=4, use_itn=True, language="zh")
            vad_cfg = sherpa_onnx.VadModelConfig()
            vad_cfg.silero_vad.model = os.path.join(MODEL_DIR, "silero_vad.onnx")
            vad_cfg.silero_vad.threshold = 0.35
            vad_cfg.silero_vad.min_silence_duration = SILENCE_SECONDS
            vad_cfg.silero_vad.min_speech_duration = 0.15
            vad_cfg.silero_vad.window_size = FRAME
            vad_cfg.sample_rate = SAMPLE_RATE
            self._vad = sherpa_onnx.VoiceActivityDetector(
                vad_cfg, buffer_size_in_seconds=120)
            mdir = os.path.join(MODEL_DIR, "matcha")
            tts_cfg = sherpa_onnx.OfflineTtsConfig(
                model=sherpa_onnx.OfflineTtsModelConfig(
                    matcha=sherpa_onnx.OfflineTtsMatchaModelConfig(
                        acoustic_model=os.path.join(mdir, "model-steps-3.onnx"),
                        vocoder=os.path.join(mdir, "vocos-22khz-univ.onnx"),
                        lexicon=os.path.join(mdir, "lexicon.txt"),
                        tokens=os.path.join(mdir, "tokens.txt"),
                        data_dir=os.path.join(mdir, "dict")),
                    num_threads=4, provider="cpu"),
                rule_fsts=",".join(os.path.join(mdir, f) for f in
                                   ("phone.fst", "date.fst", "number.fst")),
                max_num_sentences=1)
            self._tts = sherpa_onnx.OfflineTts(tts_cfg)

    def preload(self):
        threading.Thread(target=self._safe_load, daemon=True,
                         name="voice-preload").start()

    def _safe_load(self):
        try:
            self._load()
        except Exception as e:
            self.on_error("语音模型加载失败：%s" % e)

    # ------------------------------------------------------------ 开关
    def start(self):
        if self.active:
            return True, ""
        if not models_ready():
            return False, "本机语音模型还没下载完"
        state = {}
        try:
            state = audio_state()
            _vlog("start audio_state=%s (read-only until user approves)"
                  % state)
        except Exception as e:
            _vlog("start audio_state error %r" % e)
        self._stop.clear()
        self.active = True
        self._generation += 1
        generation = self._generation
        threading.Thread(target=self._run, daemon=True,
                         name="voice-mode").start()
        plan = volume_adjustment_plan(state)
        if plan:
            self._volume_thread = threading.Thread(
                target=self._request_volume_adjustment,
                args=(state, plan, generation), daemon=True,
                name="voice-volume-approval")
            self._volume_thread.start()
        return True, ""

    def _request_volume_adjustment(self, state, plan, generation):
        """静音/音量过低时弹请求窗；同意才调，拒绝/超时/已退出不动。"""
        detail = volume_request_detail(state, plan)
        _vlog("volume adjustment approval requested plan=%s" % plan)
        try:
            if self._volume_approver is not None:
                approved = bool(self._volume_approver(
                    "请求调整系统音量", detail))
            else:
                import rust_gate
                approved = rust_gate.confirm_always(
                    "请求调整系统音量", detail, timeout_secs=30)
        except Exception as e:
            _vlog("volume adjustment approval error %r; untouched" % e)
            return
        if not approved:
            _vlog("volume adjustment rejected/timeout; system volume untouched")
            return
        if not self.active or generation != self._generation:
            _vlog("volume adjustment approved after voice exit; skipped")
            return
        try:
            after = adjust_audio(plan)
            _vlog("volume adjustment approved and applied after=%s" % after)
        except Exception as e:
            _vlog("volume adjustment apply error %r" % e)

    def stop(self):
        _vlog("stop")
        self.active = False
        self._stop.set()
        self.stop_speaking()
        self.on_state("off")

    # ------------------------------------------------------------ 主循环
    def _run(self):
        try:
            self._load()
        except Exception as e:
            self.active = False
            self.on_error("语音模型加载失败：%s" % e)
            return
        import sounddevice as sd
        device, rate, name, chans = _pick_input_device(sd)
        _vlog("mic device=%s rate=%s chans=%s" % (name, rate, chans))
        self.device_name = name
        block = int(rate * FRAME / SAMPLE_RATE)

        def cb(indata, frames, t, status):
            # 麦克风阵列双声道取电平较强的一路，防单声道恰是抵消/参考路
            if indata.shape[1] > 1:
                rms_ch = np.sqrt(np.mean(indata.astype(np.float32) ** 2, axis=0))
                mono = indata[:, int(np.argmax(rms_ch))].astype(np.float32)
            else:
                mono = indata[:, 0].astype(np.float32)
            if rate != SAMPLE_RATE:
                # 简单抽取降采样（48k->16k 等整数倍优先）
                step = rate // SAMPLE_RATE
                mono = mono[::step] if rate % SAMPLE_RATE == 0 else \
                    np.interp(np.linspace(0, len(mono) - 1, FRAME),
                              np.arange(len(mono)), mono).astype(np.float32)
            try:
                self._frames.put_nowait(mono[:FRAME])
            except queue.Full:
                pass

        try:
            stream = sd.InputStream(device=device, channels=chans, samplerate=rate,
                                    blocksize=block, dtype="float32", callback=cb)
            stream.start()
        except Exception as e:
            self.active = False
            _vlog("mic open error %s %r" % (name, e))
            self.on_error("麦克风打不开（%s）：%s" % (name, e))
            return
        self.on_state("listening")
        speech_run = 0
        last_level_t = 0.0
        stat_t = time.time()
        stat_max_rms = stat_max_peak = 0.0
        stat_speech = 0
        try:
            while not self._stop.is_set():
                try:
                    frame = self._frames.get(timeout=0.2)
                except queue.Empty:
                    continue
                rms = float(np.sqrt(np.mean(frame ** 2))) if len(frame) else 0.0
                now = time.time()
                if now - last_level_t > 0.08:
                    last_level_t = now
                    self.on_level(min(1.0, rms * 14.0))
                peak = float(np.abs(frame).max()) if len(frame) else 0.0
                stat_max_rms = max(stat_max_rms, rms)
                stat_max_peak = max(stat_max_peak, peak)
                # 自适应增益：实测麦克风电平可低至万分之几（Nahimic/Realtek
                # 降噪压制），旧逻辑下限 5e-5、上限 x64 抬不够，VAD 不出段。
                # 现下限 2e-5、上限 x256、快速攻击，静默时缓慢回落。
                if not self.speaking:
                    if rms > 0.00002:
                        desired = min(256.0, max(1.0, 0.025 / rms))
                        if desired > self._gain:
                            self._gain = min(desired, self._gain * 3.0 + 1.0)
                        else:
                            self._gain = max(desired, self._gain * 0.995)
                    else:
                        self._gain = max(1.0, self._gain * 0.999)
                feed = np.clip(frame * self._gain, -1.0, 1.0)
                self._vad.accept_waveform(feed)
                if self._vad.is_speech_detected():
                    stat_speech += 1
                if now - stat_t >= 5.0:
                    _vlog("listen max_rms=%.6f max_peak=%.6f gain=%.1f "
                          "speech_frames=%d speaking=%s" % (
                              stat_max_rms, stat_max_peak, self._gain,
                              stat_speech, self.speaking))
                    stat_t = now
                    stat_max_rms = stat_max_peak = 0.0
                    stat_speech = 0
                # ---- 打断检测：播放中人声持续 ~0.3 秒且电平明显高于回声
                if self.speaking and self._barge_armed:
                    if self._vad.is_speech_detected() and \
                            rms > max(0.0006, self._echo_rms * 3.0):
                        speech_run += 1
                        if speech_run >= 9:
                            speech_run = 0
                            self.stop_speaking()
                            self.on_state("listening")
                    else:
                        speech_run = 0
                        # 回声基线：播放期非人声电平的滑动估计
                        self._echo_rms = 0.92 * self._echo_rms + 0.08 * rms
                # ---- 一句话说完（静默满 2 秒由 VAD 断句）
                while not self._vad.empty():
                    seg = self._vad.front
                    # 必须先拷贝 samples 再 pop：pop 后 seg.samples 变空
                    # （2026-12-14 光听不说话根因，每段 dur=0 被丢弃）
                    samples = np.asarray(seg.samples, dtype=np.float32).copy()
                    self._vad.pop()
                    dur = len(samples) / SAMPLE_RATE
                    seg_peak = float(np.abs(samples).max()) if len(samples) else 0.0
                    _vlog("segment dur=%.2f peak=%.4f speaking=%s" % (
                        dur, seg_peak, self.speaking))
                    if dur < 0.3 or dur > MAX_UTTERANCE:
                        continue
                    if self.speaking:
                        continue        # 播放期的段多半是自己的回声
                    text = self._transcribe(samples)
                    _vlog("transcript %r" % text)
                    if text:
                        self.on_utterance(text)
        finally:
            try:
                stream.stop()
                stream.close()
            except Exception:
                pass
            self._vad.reset()

    def _transcribe(self, samples):
        peak = float(np.abs(samples).max()) if len(samples) else 0.0
        if peak > 0 and peak < 0.5:
            samples = np.clip(samples * (0.7 / peak), -1.0, 1.0)
        s = self._recognizer.create_stream()
        s.accept_waveform(SAMPLE_RATE, samples)
        self._recognizer.decode_stream(s)
        text = (s.result.text or "").strip()
        text = re.sub(r"<\|[^|]*\|>", "", text).strip()
        # 防自听：转写若是刚播报内容的一段，丢弃
        if text and self._last_spoken and len(text) >= 4 and \
                text.strip("。！？!?，, ") in self._last_spoken:
            return ""
        return text

    # ------------------------------------------------------------ 合成播放
    def _synth_edge(self, sent):
        """微软神经语音合成一句 -> float32 PCM @24k。失败抛异常由上层回退。"""
        import asyncio
        import edge_tts
        import miniaudio

        async def run():
            comm = edge_tts.Communicate(sent, EDGE_VOICE, rate=EDGE_RATE,
                                        proxy=_proxy())
            data = b""
            async for chunk in comm.stream():
                if chunk["type"] == "audio":
                    data += chunk["data"]
            return data

        mp3 = asyncio.run(asyncio.wait_for(run(), timeout=12))
        if not mp3:
            raise RuntimeError("edge-tts 返回空音频")
        dec = miniaudio.decode(mp3,
                               output_format=miniaudio.SampleFormat.FLOAT32,
                               nchannels=1, sample_rate=OUT_RATE)
        return np.asarray(dec.samples, dtype=np.float32)

    def _synth_matcha(self, sent):
        """本机 Matcha 回退合成 -> float32 PCM @24k（重采样对齐播放率）。"""
        audio = self._tts.generate(sent, sid=0, speed=1.05)
        samples = np.asarray(audio.samples, dtype=np.float32)
        src = self._tts.sample_rate
        if src != OUT_RATE and len(samples):
            n = int(len(samples) * OUT_RATE / src)
            samples = np.interp(np.linspace(0, len(samples) - 1, n),
                                np.arange(len(samples)), samples).astype(
                                    np.float32)
        return samples

    def _synth_sentence(self, sent):
        try:
            samples = self._synth_edge(sent)
            _vlog("tts edge ok chars=%d dur=%.1fs" % (
                len(sent), len(samples) / OUT_RATE))
            return samples
        except Exception as e:
            _vlog("tts edge fail %r -> matcha fallback" % (e,))
            return self._synth_matcha(sent)

    def speak(self, text):
        """分句合成播放（预取流水线：播当前句时合成下一句）；
        阻塞到播完或被打断。返回 True=完整播完。"""
        self._load()
        sentences = split_sentences(clean_for_tts(text))
        _vlog("speak sentences=%d text=%r" % (len(sentences), text[:120]))
        if not sentences:
            return True
        self._last_spoken = "".join(sentences)
        self._play_stop.clear()
        self.speaking = True
        self._barge_armed = False
        self.on_state("speaking")
        import sounddevice as sd
        out_rate = OUT_RATE

        def out_cb(outdata, frames, t, status):
            with self._play_lock:
                buf = self._play_buf
                take = min(frames, len(buf))
                outdata[:take, 0] = buf[:take]
                if take < frames:
                    outdata[take:, 0] = 0
                self._play_buf = buf[take:]
                level = float(np.sqrt(np.mean(buf[:take] ** 2))) if take else 0.0
            if take:
                self.on_level(min(1.0, level * 3.0))

        stream = sd.OutputStream(channels=1, samplerate=out_rate,
                                 dtype="float32", blocksize=1024,
                                 callback=out_cb)
        stream.start()
        # 开播 0.8 秒后才武装打断，避免开头回声误触发
        threading.Timer(0.8, lambda: setattr(self, "_barge_armed", True)).start()
        # 生产者线程逐句合成入队，主线程喂播放缓冲；打断时两边都停
        synth_q = queue.Queue(maxsize=2)

        def producer():
            for sent in sentences:
                if self._play_stop.is_set():
                    break
                try:
                    samples = self._synth_sentence(sent)
                except Exception as e:
                    _vlog("tts synth error %r" % (e,))
                    samples = np.zeros(0, dtype=np.float32)
                while not self._play_stop.is_set():
                    try:
                        synth_q.put(samples, timeout=0.2)
                        break
                    except queue.Full:
                        continue
            synth_q.put(None)

        threading.Thread(target=producer, daemon=True,
                         name="voice-tts").start()
        try:
            while not self._play_stop.is_set():
                try:
                    samples = synth_q.get(timeout=0.2)
                except queue.Empty:
                    continue
                if samples is None:
                    break
                with self._play_lock:
                    self._play_buf = np.concatenate([self._play_buf, samples])
                # 等缓冲降到 0.4 秒以下再取下一句，防一次堆太多打断不干净
                while not self._play_stop.is_set():
                    with self._play_lock:
                        remain = len(self._play_buf) / out_rate
                    if remain < 0.4:
                        break
                    time.sleep(0.05)
            while not self._play_stop.is_set():
                with self._play_lock:
                    if len(self._play_buf) == 0:
                        break
                time.sleep(0.05)
            return not self._play_stop.is_set()
        finally:
            self.speaking = False
            self._barge_armed = False
            with self._play_lock:
                self._play_buf = np.zeros(0, dtype=np.float32)
            try:
                stream.stop()
                stream.close()
            except Exception:
                pass
            if self.active:
                # 清掉播放期回声在 VAD 里攒的段
                try:
                    self._vad.reset()
                except Exception:
                    pass
                self.on_state("listening")

    def stop_speaking(self):
        self._play_stop.set()
        with self._play_lock:
            self._play_buf = np.zeros(0, dtype=np.float32)


def clean_for_tts(text):
    text = re.sub(r"```.*?```", "。", text or "", flags=re.S)
    text = re.sub(r"`([^`]*)`", r"\1", text)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = re.sub(r"[*_#>|~]", "", text)
    text = re.sub(r"^\s*[-+]\s+", "", text, flags=re.M)
    text = re.sub(r"^\s*\d+[.、)]\s+", "", text, flags=re.M)
    text = re.sub(r"\s+", " ", text)
    return text.strip()


def split_sentences(text, max_len=60):
    parts = re.split(r"(?<=[。！？!?；;…])\s*", text)
    out = []
    for p in parts:
        p = p.strip()
        while len(p) > max_len:
            cut = max(p.rfind("，", 0, max_len), p.rfind(",", 0, max_len),
                      p.rfind("、", 0, max_len))
            if cut < 10:
                cut = max_len
            out.append(p[:cut + 1])
            p = p[cut + 1:]
        if p:
            out.append(p)
    return out



VOLUME_FLOORS = {"render": 0.35, "capture": 0.8}
VOLUME_LABELS = {"render": "扬声器", "capture": "麦克风"}


def volume_adjustment_plan(state):
    """根据只读状态算调整计划；无需调整返回 {}。纯函数可测。"""
    plan = {}
    for name, floor in VOLUME_FLOORS.items():
        cur = (state or {}).get(name) or {}
        action = {}
        if cur.get("mute"):
            action["unmute"] = True
        try:
            vol = float(cur.get("vol"))
        except (TypeError, ValueError):
            vol = None
        if vol is not None and vol < floor:
            action["vol"] = floor
        if action:
            plan[name] = action
    return plan


def volume_request_detail(state, plan):
    lines = ["语音模式检测到系统音量需要调整。未经你同意，Core 不会碰系统音量。", ""]
    for name, action in plan.items():
        cur = (state or {}).get(name) or {}
        parts = []
        if action.get("unmute"):
            parts.append("解除静音")
        if "vol" in action:
            parts.append("音量 %d%% → %d%%" % (
                round(float(cur.get("vol") or 0) * 100),
                round(action["vol"] * 100)))
        lines.append("%s：%s" % (VOLUME_LABELS.get(name, name),
                                 "，".join(parts)))
    lines += ["", "点「同意执行」才调整；拒绝或 30 秒不操作则保持原样。"]
    return "\n".join(lines)


def _endpoint_volumes():
    """枚举默认扬声器/麦克风的 IAudioEndpointVolume（COM 原始调用）。"""
    import ctypes
    from ctypes import POINTER, byref, c_bool, c_float, c_int, c_void_p, wintypes
    ole32 = ctypes.windll.ole32
    ole32.CoInitialize(None)

    class GUID(ctypes.Structure):
        _fields_ = [("a", wintypes.DWORD), ("b", wintypes.WORD),
                    ("c", wintypes.WORD), ("d", ctypes.c_ubyte * 8)]

    def guid(s):
        p = s.strip("{}").split("-")
        return GUID(int(p[0], 16), int(p[1], 16), int(p[2], 16),
                    (ctypes.c_ubyte * 8)(
                        *[int(p[3][i:i + 2], 16) for i in (0, 2)] +
                        [int(p[4][i:i + 2], 16) for i in range(0, 12, 2)]))

    def vt(obj, idx, restype, argtypes):
        vtbl = ctypes.cast(obj, POINTER(c_void_p))[0]
        return ctypes.cast(ctypes.cast(vtbl, POINTER(c_void_p))[idx],
                           ctypes.WINFUNCTYPE(restype, c_void_p, *argtypes))

    enum = c_void_p()
    if ole32.CoCreateInstance(
            byref(guid("{BCDE0395-E52F-467C-8E3D-C4579291692E}")), None, 1,
            byref(guid("{A95664D2-9614-4F35-A746-DE8DB63617E6}")),
            byref(enum)) != 0:
        return
    get_default = vt(enum, 4, c_int, [c_int, c_int, POINTER(c_void_p)])
    for flow, name in ((0, "render"), (1, "capture")):
        dev = c_void_p()
        if get_default(enum, flow, 1, byref(dev)) != 0:
            continue
        activate = vt(dev, 3, c_int,
                      [POINTER(GUID), wintypes.DWORD, c_void_p,
                       POINTER(c_void_p)])
        vol = c_void_p()
        if activate(dev, byref(guid("{5CDF2C82-841E-4546-9722-0CF74078229A}")),
                    1, None, byref(vol)) != 0:
            continue
        yield name, vol, vt


def audio_state():
    """只读记录扬声器/麦克风静音与音量，绝不修改系统音量。

    2026-12-15 用户规则：进了语音也不许 Core 碰系统音量，除非先弹
    请求窗口经他同意。旧逻辑每次语音启动自动解除静音并抬音量，
    已移除；调整只能走 _request_volume_adjustment 审批后 adjust_audio。
    """
    from ctypes import POINTER, byref, c_bool, c_float, c_int
    result = {}
    for name, vol, vt in _endpoint_volumes():
        mute, level = c_bool(), c_float()
        vt(vol, 15, c_int, [POINTER(c_bool)])(vol, byref(mute))
        vt(vol, 9, c_int, [POINTER(c_float)])(vol, byref(level))
        result[name] = {"mute": bool(mute.value),
                        "vol": round(level.value, 3)}
    return result


def adjust_audio(plan):
    """按已获用户同意的计划调整音量；唯一允许写系统音量的入口。"""
    from ctypes import c_bool, c_float, c_int, c_void_p
    for name, vol, vt in _endpoint_volumes():
        action = (plan or {}).get(name)
        if not action:
            continue
        if action.get("unmute"):
            vt(vol, 14, c_int, [c_bool, c_void_p])(vol, False, None)
        if "vol" in action:
            vt(vol, 7, c_int, [c_float, c_void_p])(
                vol, float(action["vol"]), None)
    return audio_state()
