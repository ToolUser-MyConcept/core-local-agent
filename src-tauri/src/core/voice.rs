//! 语音通话模式（voicemode.py 的 Rust 等价迁移）：
//! 本机聆听（Silero VAD + SenseVoice 转写）+ 神经语音合成。
//!
//! - 识别 sherpa-onnx SenseVoice int8（中/英/日/韩/粤，中文优先），本机离线
//! - 断句 Silero VAD，最后一个音节后静默满 2 秒打包一句
//! - 合成三路手动选（设置 tts_engine，默认 edge）：微软神经语音
//!   edge-tts 直连（中文音色见 EDGE_VOICES，语速 +6%，Sec-MS-GEC v2
//!   令牌，代理走 brain::llm::resolved_proxy 与模型/搜索同口径）/
//!   本机离线 Matcha（单说话人模型，标准/低沉/明亮三档变调音色）/
//!   Windows 系统语音 SAPI（System.Speech 合成到 wav 再播）。
//!   所选路失败自动回退下一路并记 voice.log，不哑
//! - 打断 播放中检测到人声（VAD + 电平门限，防扬声器回声自打断）立即停播
//! - 录音/播放 cpal（WASAPI）；edge 返回的 mp3 用 symphonia 解码
//!
//! 模型目录：<root>/models/voice/（sensevoice/ matcha/ silero_vad.onnx，
//! 与 Python 版同路径；环境变量 WBAGENT_VOICE_MODELS 可覆盖）。
//! 诊断日志 ~/.wbagent/voice.log（与 Python 版同文件，>1MiB 轮转 .1）。
//!
//! 铁律（2026-12-15 用户规则）：绝不碰系统音量。进/出语音不弹申请、
//! 不调音量；本模块连只读的音量查询都不做（Python 版的 audio_state /
//! adjust_audio / volume_adjustment_plan 不迁移）。
//!
//! 非 Windows 降级：纯逻辑（清洗/分句/增益/重采样/令牌）照常编译并有
//! 单测；start/speak 返回错误并经 on_error 报告，sherpa/cpal/tungstenite/
//! symphonia 只在 windows target 依赖里，云端 Linux 可编译。
//!
//! 线程约定（与 Python 版一致）：回调都在工作线程调用，界面层自行切回
//! 主线程；speak 阻塞到播完或被打断，调用方应在工作线程调用（转写回调
//! 里不要直接 speak，先起线程问脑子再 speak，与 service.py 旧行为一致）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 16_000;
/// Silero VAD 窗口（32ms @16k）
pub const FRAME: usize = 512;
/// 用户定（2026-12-16 改）：最后音节后静默 1 秒发送（原 2 秒）
pub const SILENCE_SECONDS: f32 = 1.0;
/// 单句上限，防环境噪音无限录
pub const MAX_UTTERANCE: f32 = 60.0;
/// 播放采样率（edge-tts 原生 24k，Matcha 重采样对齐）
pub const OUT_RATE: u32 = 24_000;
/// 微软神经语音：晓晓，温暖自然女声（2026-12-14 用户选定）
pub const EDGE_VOICE: &str = "zh-CN-XiaoxiaoNeural";
/// edge-tts 实际可用的中文神经语音（2026-12-16 核实：readaloud 服务
/// 只有这 8 个中文音色；晓辰/晓涵/晓墨等是 Azure 付费目录，edge
/// 免费通道调不到，不进下拉免得选了必回退）。
pub const EDGE_VOICES: &[&str] = &[
    "zh-CN-XiaoxiaoNeural",
    "zh-CN-XiaoyiNeural",
    "zh-CN-YunxiNeural",
    "zh-CN-YunjianNeural",
    "zh-CN-YunyangNeural",
    "zh-CN-YunxiaNeural",
    "zh-CN-liaoning-XiaobeiNeural",
    "zh-CN-shaanxi-XiaoniNeural",
];

/// 复杂问题垫话（brain 与预热共用同一份常量，保证缓存键一致）。
/// 2026-12-16 用户定：扩充多句轮换不重复，去掉「嗯」开头
/// （一直嗯太烦）；brain 侧计数器步进轮换，相邻两轮必不同句。
pub const FILLERS: &[&str] = &[
    "让我想想。",
    "让我捋一下思路。",
    "等我思考一下。",
    "这个问题有点意思。",
    "我组织一下语言。",
    "我琢磨一下怎么说。",
    "稍等，我想想怎么说。",
    "让我想一想啊。",
    "这个得想想。",
    "我理一下头绪。",
    "等一下，我想想。",
    "容我想想。",
];
/// 简单问题模型迟迟不出首句时的延迟应答（走缓存，近乎即时）。
/// 2026-12-16 用户定：去掉只回复「嗯。」（太烦），换自然短应答轮换。
pub const ACKS: &[&str] = &["好。", "稍等。", "马上。", "我看看。"];
/// TTS 磁盘缓存只收短句（垫话/应答/短答），长句不占盘。
pub const TTS_CACHE_MAX_CHARS: usize = 30;

/// 语音合成选择（config: tts_engine / tts_voice / tts_offline_voice）。
#[derive(Clone, Debug, PartialEq)]
pub struct TtsSelection {
    /// edge（联网神经）/ matcha（离线）/ sapi（系统）
    pub engine: String,
    /// edge 音色 id（EDGE_VOICES 之一）
    pub voice: String,
    /// 离线音色 standard / deep / bright（Matcha 单说话人变调）
    pub offline: String,
}

impl Default for TtsSelection {
    fn default() -> Self {
        TtsSelection {
            engine: "edge".into(),
            voice: EDGE_VOICE.into(),
            offline: "standard".into(),
        }
    }
}

impl TtsSelection {
    /// 非法值逐项落默认，永不产出调不通的组合。
    pub fn from_strs(engine: &str, voice: &str, offline: &str) -> Self {
        let d = TtsSelection::default();
        TtsSelection {
            engine: if matches!(engine, "edge" | "matcha" | "sapi") {
                engine.into()
            } else {
                d.engine
            },
            voice: if EDGE_VOICES.contains(&voice) {
                voice.into()
            } else {
                d.voice
            },
            offline: if matches!(offline, "standard" | "deep" | "bright") {
                offline.into()
            } else {
                d.offline
            },
        }
    }

    /// 所选优先、其余依次回退的合成顺序。
    pub fn fallback_order(&self) -> [&'static str; 3] {
        match self.engine.as_str() {
            "matcha" => ["matcha", "sapi", "edge"],
            "sapi" => ["sapi", "matcha", "edge"],
            _ => ["edge", "matcha", "sapi"],
        }
    }

    /// 离线变调倍率（<1 低沉拉长，>1 明亮缩短）。
    pub fn offline_pitch(&self) -> f32 {
        match self.offline.as_str() {
            "deep" => 0.85,
            "bright" => 1.15,
            _ => 1.0,
        }
    }
}

/// 解析 SAPI 合成的 wav（PCM16，单/双声道）-> 单声道 f32 @24k。
pub fn parse_wav_pcm16(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("系统语音 wav 头异常".into());
    }
    let mut channels = 1u16;
    let mut rate = 22_050u32;
    let mut bits = 16u16;
    let mut data: Option<&[u8]> = None;
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = &bytes[pos + 8..(pos + 8 + size).min(bytes.len())];
        match id {
            b"fmt " if body.len() >= 16 => {
                channels = u16::from_le_bytes(body[2..4].try_into().unwrap()).max(1);
                rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
                bits = u16::from_le_bytes(body[14..16].try_into().unwrap());
            }
            b"data" => data = Some(body),
            _ => {}
        }
        pos += 8 + size + (size % 2);
    }
    if bits != 16 {
        return Err(format!("系统语音 wav 位深 {bits} 不支持"));
    }
    let data = data.ok_or("系统语音 wav 无数据")?;
    let frames = data.len() / 2 / channels as usize;
    let mut mono = Vec::with_capacity(frames);
    for f in 0..frames {
        let mut sum = 0f32;
        for ch in 0..channels as usize {
            let i = (f * channels as usize + ch) * 2;
            sum += i16::from_le_bytes(data[i..i + 2].try_into().unwrap()) as f32 / 32768.0;
        }
        mono.push(sum / channels as f32);
    }
    if mono.is_empty() {
        return Err("系统语音 wav 为空".into());
    }
    Ok(resample_linear(&mono, rate, OUT_RATE))
}
/// 语速略快于默认，接近正常说话
pub const EDGE_RATE: &str = "+6%";

const EDGE_HOST: &str = "speech.platform.bing.com";
const EDGE_TRUSTED_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const EDGE_CHROMIUM_FULL: &str = "143.0.3650.75";
const EDGE_CHROMIUM_MAJOR: &str = "143";
/// edge 单句合成总超时（Python 版 asyncio.wait_for 12 秒）
const EDGE_TIMEOUT: Duration = Duration::from_secs(12);
/// 403 时按服务器 Date 校正的时钟偏移（秒），与 edge-tts 的 clock skew 同理
static EDGE_CLOCK_SKEW_SECS: AtomicI64 = AtomicI64::new(0);

// ---------------------------------------------------------------- 回调

/// 语音引擎回调（均在工作线程调用）。
/// on_state 取值与 Python 版一致：listening / thinking / speaking / off。
#[derive(Clone)]
pub struct VoiceCallbacks {
    /// 一句话转写完成
    pub on_utterance: Arc<dyn Fn(String, Option<Instant>) + Send + Sync>,
    pub on_state: Arc<dyn Fn(&str) + Send + Sync>,
    /// 0~1 电平（聆听=麦克风，播放=合成音量）
    pub on_level: Arc<dyn Fn(f32) + Send + Sync>,
    pub on_error: Arc<dyn Fn(String) + Send + Sync>,
}

impl Default for VoiceCallbacks {
    fn default() -> Self {
        VoiceCallbacks {
            on_utterance: Arc::new(|_,_| {}),
            on_state: Arc::new(|_| {}),
            on_level: Arc::new(|_| {}),
            on_error: Arc::new(|_| {}),
        }
    }
}

// ---------------------------------------------------------------- 路径/日志

/// 模型目录解析：环境变量 WBAGENT_VOICE_MODELS 优先，其次
/// <root>/models/voice（root 为仓库/安装根，与 Python 版同布局）。
pub fn resolve_model_dir(root: Option<&Path>) -> PathBuf {
    if let Ok(v) = std::env::var("WBAGENT_VOICE_MODELS") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim());
        }
    }
    if let Some(r) = root {
        return r.join("models").join("voice");
    }
    // 无 root 时退到 exe 同级 / 上一级的 models/voice（安装布局兜底）
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("models").join("voice");
            if cand.is_dir() {
                return cand;
            }
            if let Some(up) = dir.parent() {
                return up.join("models").join("voice");
            }
            return cand;
        }
    }
    PathBuf::from("models").join("voice")
}

fn home_dir() -> PathBuf {
    for k in ["USERPROFILE", "HOME"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return PathBuf::from(v.trim());
            }
        }
    }
    PathBuf::from(".")
}

pub fn voice_log_path() -> PathBuf {
    home_dir().join(".wbagent").join("voice.log")
}

/// 语音链路诊断日志：只记电平/段/转写/合成成败，>1MiB 轮转。
pub fn vlog(msg: &str) {
    use std::io::Write;
    // 并行预热多线程同写日志，加锁防行内交错
    static VLOG_LOCK: Mutex<()> = Mutex::new(());
    let _guard = VLOG_LOCK.lock().unwrap();
    let path = voice_log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 1_048_576 {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(
            f,
            "{} {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            msg
        );
    }
}

/// TTS 短句 PCM 磁盘缓存目录 ~/.wbagent/tts_cache。
pub fn tts_cache_dir() -> PathBuf {
    home_dir().join(".wbagent").join("tts_cache")
}

pub fn tts_cacheable(text: &str) -> bool {
    let n = text.trim().chars().count();
    n > 0 && n <= TTS_CACHE_MAX_CHARS
}

/// 缓存键 = engine|voice|offline|text 的 sha256（截 32 hex 做文件名）。
/// 实际合成的引擎进键：edge 失败回退离线时缓存的是离线音色，
/// 下次先查缓存可直接命中回退音色，不再白等 edge 超时。
pub fn tts_cache_key(engine: &str, sel: &TtsSelection, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{engine}|{}|{}|{}", sel.voice, sel.offline, text.trim()).as_bytes());
    hex_upper(&h.finalize())[..32].to_lowercase()
}

fn tts_cache_path_in(dir: &Path, engine: &str, sel: &TtsSelection, text: &str) -> PathBuf {
    dir.join(format!("{}.pcm", tts_cache_key(engine, sel, text)))
}

/// 读缓存 PCM（i16 LE 单声道 @24k）；缺失/损坏返回 None 走正常合成。
pub fn tts_cache_load_in(dir: &Path, engine: &str, sel: &TtsSelection, text: &str) -> Option<Vec<f32>> {
    let bytes = std::fs::read(tts_cache_path_in(dir, engine, sel, text)).ok()?;
    if bytes.len() < 2 || bytes.len() % 2 != 0 {
        return None;
    }
    let samples: Vec<f32> = bytes
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect();
    if samples.is_empty() { None } else { Some(samples) }
}

/// 写缓存（先写临时文件再改名，防半截文件被读到）；失败静默。
pub fn tts_cache_store_in(dir: &Path, engine: &str, sel: &TtsSelection, text: &str, samples: &[f32]) {
    if samples.is_empty() || std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    let path = tts_cache_path_in(dir, engine, sel, text);
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 模型文件是否齐（与 Python models_ready 同清单）。
pub fn models_ready(model_dir: &Path) -> bool {
    [
        model_dir.join("sensevoice").join("model.int8.onnx"),
        model_dir.join("sensevoice").join("tokens.txt"),
        model_dir.join("matcha").join("model-steps-3.onnx"),
        model_dir.join("matcha").join("vocos-22khz-univ.onnx"),
        model_dir.join("silero_vad.onnx"),
    ]
    .iter()
    .all(|p| p.is_file())
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------- 纯逻辑

pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// 自适应增益（与 Python 版同公式）：实测麦克风电平可低至万分之几
/// （Nahimic/Realtek 降噪压制），下限 2e-5、上限 x256、快速攻击，
/// 静默时缓慢回落；播放期不调整（防回声把增益顶满）。
pub fn adaptive_gain(prev: f32, frame_rms: f32, speaking: bool) -> f32 {
    if speaking {
        return prev;
    }
    if frame_rms > 0.00002 {
        let desired = (0.025 / frame_rms).clamp(1.0, 256.0);
        if desired > prev {
            desired.min(prev * 3.0 + 1.0)
        } else {
            // 快速释放：WASAPI 电平正常时静默攒出的高增益若慢降（旧 0.995/帧
            // 需约 20 秒），人声会被削波成方波、VAD 判不出（2026-12-16 实测
            // rms=0.15 gain=232 speech_frames=0）。0.85/帧约 0.5 秒降到个位。
            desired.max(prev * 0.85)
        }
    } else {
        (prev * 0.999).max(1.0)
    }
}

/// 喂 VAD/ASR 前限幅：增益再高也不许削波。按帧峰值把有效增益压到
/// 峰值 ≤0.95，保住波形（削波方波会被 Silero VAD 判为非人声）。
pub fn feed_frame(frame: &[f32], gain: f32) -> Vec<f32> {
    let p = peak(frame);
    let eff = if p > 0.0 {
        gain.min(0.95 / p)
    } else {
        gain
    };
    frame.iter().map(|s| (s * eff).clamp(-1.0, 1.0)).collect()
}

/// 线性插值重采样（与 Python np.interp 同口径）。
pub fn resample_linear(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if samples.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return samples.to_vec();
    }
    let n = ((samples.len() as f64) * (dst_rate as f64) / (src_rate as f64)) as usize;
    if n == 0 {
        return Vec::new();
    }
    let last = (samples.len() - 1) as f64;
    (0..n)
        .map(|i| {
            let pos = if n > 1 {
                last * (i as f64) / ((n - 1) as f64)
            } else {
                0.0
            };
            let lo = pos.floor() as usize;
            let hi = (lo + 1).min(samples.len() - 1);
            let frac = (pos - lo as f64) as f32;
            samples[lo] * (1.0 - frac) + samples[hi] * frac
        })
        .collect()
}

/// 流式重采样切帧：任意采样率的单声道块进，512@16k 帧出。
/// WASAPI 采集只能开设备原生格式（多为 48k），靠它降到 16k 喂 VAD。
pub struct FrameResampler {
    step: f64,
    buf: VecDeque<f32>,
    pos: f64,
}

impl FrameResampler {
    pub fn new(src_rate: u32) -> Self {
        FrameResampler {
            step: (src_rate.max(1) as f64) / (SAMPLE_RATE as f64),
            buf: VecDeque::new(),
            pos: 0.0,
        }
    }

    pub fn push(&mut self, samples: &[f32]) {
        self.buf.extend(samples.iter().copied());
        // 防积压无限涨：留最近约 4 秒（按源采样率估）
        let cap = (SAMPLE_RATE as f64 * self.step * 4.0) as usize + FRAME * 4;
        while self.buf.len() > cap {
            self.buf.pop_front();
            self.pos = (self.pos - 1.0).max(0.0);
        }
    }

    pub fn next_frame(&mut self) -> Option<Vec<f32>> {
        let need = self.pos + ((FRAME - 1) as f64) * self.step;
        if (self.buf.len() as f64) <= need + 1.0 {
            return None;
        }
        let mut frame = Vec::with_capacity(FRAME);
        for i in 0..FRAME {
            let p = self.pos + (i as f64) * self.step;
            let lo = p.floor() as usize;
            let frac = (p - lo as f64) as f32;
            let a = self.buf.get(lo).copied().unwrap_or(0.0);
            let b = self.buf.get(lo + 1).copied().unwrap_or(a);
            frame.push(a * (1.0 - frac) + b * frac);
        }
        self.pos += (FRAME as f64) * self.step;
        let drop = self.pos.floor() as usize;
        if drop > 0 {
            self.buf.drain(..drop.min(self.buf.len()));
            self.pos -= drop as f64;
        }
        Some(frame)
    }
}

/// 多声道取电平较强的一路（防单声道恰是抵消/参考路，与 Python 版一致）。
pub fn strongest_channel(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    let frames = interleaved.len() / channels;
    let mut best = 0usize;
    let mut best_rms = -1.0f32;
    for ch in 0..channels {
        let mut acc = 0.0f32;
        for f in 0..frames {
            let s = interleaved[f * channels + ch];
            acc += s * s;
        }
        let r = if frames > 0 {
            (acc / frames as f32).sqrt()
        } else {
            0.0
        };
        if r > best_rms {
            best_rms = r;
            best = ch;
        }
    }
    (0..frames)
        .map(|f| interleaved[f * channels + best])
        .collect()
}

/// 麦克风挑选打分：虚拟/混音/映射器/蓝牙免提直接排除（None），
/// 麦克风阵列 +10、麦克风/Mic +5。cpal 只有 WASAPI 一档，
/// Python 版的 MME/WASAPI 加分在此无对应（行为差异见模块头）。
pub fn mic_score(name: &str) -> Option<i32> {
    const EXCLUDE: [&str; 8] = [
        "虚拟",
        "Virtual",
        "立体声混音",
        "Stereo Mix",
        "声音映射器",
        "主声音捕获",
        "Hands-Free",
        "hands-free",
    ];
    if EXCLUDE.iter().any(|k| name.contains(k)) {
        return None;
    }
    let mut score = 0;
    if name.contains("麦克风阵列") {
        score += 10;
    }
    if name.contains("麦克风") || name.contains("Mic") {
        score += 5;
    }
    Some(score)
}

/// 打断检测状态机：播放中且已武装时，VAD 判人声且电平明显
/// 高于回声基线持续 6 帧（约 0.2 秒）即打断（2026-12-17 用户
/// 实证旧门限太钝：说话打不断、指令被晾一分钟）；低于门限的帧
/// 更新回声基线滑动估计。
/// 2026-12-16 实测根因：旧门限 0.0006 是 Python 弱麦时代的，
/// WASAPI 下自家播报回声 rms 约 0.003~0.005 就超门限，垫话
/// 播完等正文时回声把整队打断作废（speak_stream_done ok=false、
/// 正文永不入队，用户只听垫话没下文）。真人声 rms 约 0.1，
/// 与回声差 20 倍以上，门限抬到 0.02 且须超基线 5 倍。
#[derive(Default)]
pub struct BargeDetector {
    pub speech_run: u32,
    pub echo_rms: f32,
}

impl BargeDetector {
    /// 返回 true 表示应立即停播。
    pub fn update(&mut self, speaking: bool, armed: bool, detected: bool, frame_rms: f32) -> bool {
        if !(speaking && armed) {
            return false;
        }
        if detected && frame_rms > 0.012f32.max(self.echo_rms * 3.5) {
            self.speech_run += 1;
            if self.speech_run >= 6 {
                self.speech_run = 0;
                return true;
            }
        } else {
            self.speech_run = 0;
            self.echo_rms = 0.92 * self.echo_rms + 0.08 * frame_rms;
        }
        false
    }
}

/// 去掉 SenseVoice 结果里的 <|zh|><|NEUTRAL|> 等标签。
pub fn strip_sensevoice_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("<|") {
            Some(start) => {
                out.push_str(&rest[..start]);
                match rest[start..].find("|>") {
                    Some(end) => rest = &rest[start + end + 2..],
                    None => {
                        out.push_str(&rest[start..]);
                        break;
                    }
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out.trim().to_string()
}

/// 转写归一键：去标点/空白、英文小写。回声/碎片/黑名单判定共用，
/// 免得「好。」「好」「 好 」被当成三句话。
pub fn normalize_transcript_key(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 无意义碎片表（2026-12-17 实证日志：自家播报被麦收回，转写出
/// 「啊/嗯/谁是你/是/谢谢/好/这个/这是你/。/不」，每条开新一轮）。
const FRAGMENT_ONLY: &[&str] = &[
    "啊", "嗯", "哦", "额", "呃", "唉", "是", "不", "这个", "那个",
    "就是", "然后", "谢谢", "谁是你", "这是你", "谁是", "这是",
];

/// 短句白名单：≤3 字但本身是完整指令/问句/答复，碎片门槛放行。
const SHORT_MEANINGFUL: &[&str] = &[
    "停", "停下", "停止", "暂停", "继续", "取消", "闭嘴", "别说了",
    "对", "对的", "不对", "不是", "是的", "可以", "不行", "没有",
    "要", "不要", "换一首", "下一首", "上一首", "几点", "几号",
    "星期几", "天气呢", "为什么", "怎么了", "怎么办",
];

/// 停播类短指令：播放期唯一可绕过打断确认的转写（用户控制优先）。
const STOP_COMMANDS: &[&str] = &[
    "停", "停下", "停止", "暂停", "取消", "闭嘴", "别说了", "不要说了", "等一下", "停止任务", "取消任务", "先停一下",
];

pub fn is_stop_command(text: &str) -> bool {
    STOP_COMMANDS.contains(&normalize_transcript_key(text).as_str())
}

/// 播放期派发闸（2026-12-17 11:33 实证）：播报时麦克风收回自家
/// 声音，ASR 转成「两个人都行。」「没有。」这类与原文对不上的
/// 碎片，文本回声比对滤不掉、又绕过打断检测直接派发，把正在
/// 说的介绍打断成新一轮。真人插话电平（rms~0.08）比回声
/// （~0.002）高一个量级，打断检测必触发；所以播放期捕获的段
/// 没有打断确认就不派发，停播指令除外。
pub fn playback_dispatch_allowed(
    captured_during_playback: bool,
    barge_confirmed: bool,
    text: &str,
) -> bool {
    !captured_during_playback || barge_confirmed || is_stop_command(text)
}

/// 是不是垫话/应答本身或其片段（自听黑名单）：垫话只有 2–3 字，
/// 旧 is_self_echo 的 ≥4 字门槛永远滤不掉，垫话被收回当新话、
/// 新轮又播垫话，循环几分钟（2026-12-17 实证）。整句等于或
/// 是某句垫话/应答的 ≥2 字片段即判黑名单，不依赖 last_spoken。
pub fn is_filler_blacklisted(text: &str) -> bool {
    let key = normalize_transcript_key(text);
    if key.is_empty() {
        return true;
    }
    ACKS.iter().chain(FILLERS.iter()).any(|f| {
        let fk = normalize_transcript_key(f);
        fk == key || (key.chars().count() >= 2 && fk.contains(&key))
    })
}

/// 碎片/黑名单判定（脑子入口第二道闸用）：空、纯标点、垫话
/// 黑名单、无意义碎片一律不派发、不开新话轮、不停播旧轮。
pub fn is_fragment_or_blacklisted(text: &str) -> bool {
    let key = normalize_transcript_key(text);
    key.is_empty()
        || FRAGMENT_ONLY.contains(&key.as_str())
        || is_filler_blacklisted(text)
}

/// 转写是否值得派发。recently_spoke = Core 正在播报或刚播完
/// （回声窗口）：窗口内 ≤3 字的非白名单短句按回声碎片丢弃；
/// 窗口外用户主动说的短句照常派发，不误伤「微信」这类答复。
pub fn is_meaningful_utterance(text: &str, recently_spoke: bool) -> bool {
    let key = normalize_transcript_key(text);
    if key.is_empty() || is_fragment_or_blacklisted(text) {
        return false;
    }
    if SHORT_MEANINGFUL.contains(&key.as_str()) {
        // 回声窗口内只有停播类放行：「没有/对/可以」这类短答复
        // 极易是自家播报的尾音碎片（11:33「没有。」自打断实证），
        // 窗口外照常放行，不误伤真人短答复。
        return !recently_spoke || is_stop_command(text);
    }
    let n = key.chars().count();
    if n <= 1 {
        return false;
    }
    if recently_spoke && n <= 3 {
        return false;
    }
    true
}

/// 防自听：转写若是刚播报内容的一段，丢弃。垫话黑名单先行
/// （2–3 字也滤）；其余 ≥2 字且出现在刚播报内容里即判回声
/// （旧版 ≥4 字，短回声全漏，是自听循环的主洞）。
pub fn is_self_echo(text: &str, last_spoken: &str) -> bool {
    let key = normalize_transcript_key(text);
    if key.is_empty() || is_filler_blacklisted(text) {
        return true;
    }
    if last_spoken.is_empty() || key.chars().count() < 2 {
        return false;
    }
    normalize_transcript_key(last_spoken).contains(&key)
}

// Classify the start of the segment, not the end of decoding: an echo
// can finish decoding long after the loudspeaker has gone quiet.
#[derive(Clone, Copy, Default)]
struct ReplyOrigin {
    began:Option<Instant>,
    during_playback: bool,
    confirmed: bool,
    quiet_start: bool,
}

impl ReplyOrigin {
    fn begin(&mut self, speaking: bool, since_playback: Option<Duration>) {
        self.began.get_or_insert_with(Instant::now);
        self.during_playback |= speaking;
        self.quiet_start = !self.during_playback
            && since_playback.is_none_or(|gap| gap >= Duration::from_millis(600));
    }

    fn accepts(self, raw: &str, text: &str, last: &str, recent: bool) -> bool {
        let key = normalize_transcript_key(text);
        // Never treat the tail of our own “等一下，我想想” filler as a user stop.
        if is_stop_command(text) {
            if self.confirmed || self.quiet_start { return true; }
            return !recent || !normalize_transcript_key(last).contains(&key);
        }
        if task_check(&key) && !self.during_playback && !is_self_echo(text,last) {
            return true;
        }
        if self.during_playback && !self.confirmed { return false; }
        if (self.confirmed || self.quiet_start) && conversational_reply(&key) {
            return true;
        }
        if recent && (is_self_echo(raw, last) || is_self_echo(text, last)) {
            return false;
        }
        is_meaningful_utterance(text, recent && !self.quiet_start && !self.confirmed)
    }
}

pub fn permission_reply(key:&str)->Option<bool> {
    match key {
        "允许这次"|"只允许这次"|"同意这次"|"这次允许"|"批准这次"=>Some(true),
        "拒绝这次"|"这次拒绝"|"这次不允许"|"不允许这次"|"不同意这次"=>Some(false),
        _=>None,
    }
}

pub fn task_check(key: &str) -> bool {
    matches!(key, "打开了吗" | "打开了没" | "打开没有" | "开了吗" | "好了没" | "好了吗"
        | "弄好了吗" | "做到哪一步了" | "到哪一步了" | "做到哪了" | "进度怎么样"
        | "怎么样了" | "还在吗" | "在吗" | "你好" | "喂")
}

pub fn conversational_reply(key: &str) -> bool {
    task_check(key) || matches!(key, "好" | "好的" | "继续" | "对" | "对的" | "不对" | "可以" | "不行"
        | "不是" | "不要" | "是的" | "换一个" | "微信" | "记事本" | "浏览器" | "画布")
}

/// 专名热词纠正（2026-12-17 实证：DeepSeek Harness 被转写成
/// deept hunts / deept honor / deep sick harness，模型往音乐
/// 软件猜）。SenseVoice 离线模型无热词注入接口，改转写后
/// 近音表纠正 + 语音提示词专名表双保险；长词优先替换，
/// 英文不分大小写，中文近音只收无歧义的。
pub fn apply_hotwords(text: &str) -> String {
    const ASCII_VARIANTS: &[(&str, &str)] = &[
        ("deept hunts", "DeepSeek Harness"),
        ("deept honor", "DeepSeek Harness"),
        ("deept harness", "DeepSeek Harness"),
        ("deep sick harness", "DeepSeek Harness"),
        ("deep seek harness", "DeepSeek Harness"),
        ("deepseek harness", "DeepSeek Harness"),
        ("deep sick", "DeepSeek"),
        ("deep seek", "DeepSeek"),
        ("deepseek", "DeepSeek"),
        ("work buddy", "WorkBuddy"),
        ("workbuddy", "WorkBuddy"),
        ("code x", "Codex"),
        ("codex", "Codex"),
        ("git hub", "GitHub"),
        ("github", "GitHub"),
        ("chat gpt", "ChatGPT"),
        ("chatgpt", "ChatGPT"),
        ("open ai", "OpenAI"),
        ("openai", "OpenAI"),
        ("claude", "Claude"),
        ("gemini", "Gemini"),
        ("kimi", "Kimi"),
        ("agnes", "Agnes"),
        ("comfy ui", "ComfyUI"),
        ("comfyui", "ComfyUI"),
        ("toon flow", "ToonFlow"),
        ("toonflow", "ToonFlow"),
        ("minimax", "MiniMax"),
        ("seedance", "Seedance"),
        ("cogvideox", "CogVideoX"),
        ("spotify", "Spotify"),
        ("qq 音乐", "QQ音乐"),
        ("qq音乐", "QQ音乐"),
    ];
    const ZH_VARIANTS: &[(&str, &str)] = &[
        ("哈尼斯", "Harness"),
        ("哈内斯", "Harness"),
        ("沃克巴迪", "WorkBuddy"),
        ("给特哈布", "GitHub"),
    ];
    let mut out = text.to_string();
    // Restrict homophone correction to questions about currently open software.
    if ["我现在开展", "我目前开展", "我当前开展"].iter().any(|k| text.contains(k)) && !["开发","研究","测试","项目"].iter().any(|k|text.contains(k)) {
        for noun in ["什么软件","哪些软件","哪些应用","什么应用","哪些程序","哪些窗口"] {
            out = out.replace(&format!("开展{noun}"), &format!("开着{noun}"));
        }
    }
    // Resolve ambiguous product names only in app-launch requests.
    if ["打开","启动","运行","切换到"].iter().any(|verb|text.contains(verb)) {
        out = replace_ascii_ci(&out, "chagpt", "ChatGPT");
        out = replace_ascii_ci(&out, "tuneflow", "ToonFlow");
    }
    for (from, to) in ASCII_VARIANTS {
        out = replace_ascii_ci(&out, from, to);
    }
    for (from, to) in ZH_VARIANTS {
        out = out.replace(from, to);
    }
    out
}

/// ASCII 不分大小写替换（from 只含 ASCII/空格时安全按字节扫，
/// 命中处必在字符边界上：ASCII 字节不会出现在多字节字符内部）。
fn replace_ascii_ci(text: &str, from: &str, to: &str) -> String {
    let hay = text.as_bytes();
    let needle = from.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < hay.len() {
        if i + needle.len() <= hay.len()
            && hay[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            out.push_str(to);
            i += needle.len();
        } else {
            // 按原字符推进，避免切碎多字节字符
            let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            out.push_str(&text[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

/// 转写前电平归一：峰值在 (0, 0.5) 时抬到 0.7。
pub fn normalize_for_asr(samples: &[f32]) -> Vec<f32> {
    let p = peak(samples);
    if p > 0.0 && p < 0.5 {
        let g = 0.7 / p;
        samples.iter().map(|s| (s * g).clamp(-1.0, 1.0)).collect()
    } else {
        samples.to_vec()
    }
}

/// 朗读前清洗（clean_for_tts 等价）：代码块整段换句号、行内代码留内容、
/// 链接留文字、去 markdown 符号与列表标记、空白折叠。
pub fn clean_for_tts(text: &str) -> String {
    // ```...``` -> 。
    let mut stage = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find("```") {
            Some(start) => {
                stage.push_str(&rest[..start]);
                match rest[start + 3..].find("```") {
                    Some(end) => {
                        stage.push('。');
                        rest = &rest[start + 3 + end + 3..];
                    }
                    None => {
                        stage.push_str(&rest[start..]);
                        break;
                    }
                }
            }
            None => {
                stage.push_str(rest);
                break;
            }
        }
    }
    // `code` -> code；[text](url) -> text
    let mut stage2 = String::with_capacity(stage.len());
    let chars: Vec<char> = stage.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '`' => {
                if let Some(end) = (i + 1..chars.len()).find(|&j| chars[j] == '`') {
                    stage2.extend(&chars[i + 1..end]);
                    i = end + 1;
                } else {
                    i += 1;
                }
            }
            '[' => {
                let close = (i + 1..chars.len()).find(|&j| chars[j] == ']');
                let linked = close.and_then(|c| {
                    if c + 1 < chars.len() && chars[c + 1] == '(' {
                        (c + 2..chars.len())
                            .find(|&j| chars[j] == ')')
                            .map(|e| (c, e))
                    } else {
                        None
                    }
                });
                match linked {
                    Some((c, e)) => {
                        stage2.extend(&chars[i + 1..c]);
                        i = e + 1;
                    }
                    None => {
                        stage2.push('[');
                        i += 1;
                    }
                }
            }
            c => {
                stage2.push(c);
                i += 1;
            }
        }
    }
    // 去 *_#>|~ 与行首列表标记（- / + / 数字[.、)]）
    let mut lines: Vec<String> = Vec::new();
    for line in stage2.lines() {
        let mut s: String = line
            .chars()
            .filter(|c| !"*_#>|~".contains(*c))
            .collect();
        let trimmed = s.trim_start().to_string();
        s = trimmed;
        if (s.starts_with("- ") || s.starts_with("+ ")) && s.len() > 2 {
            s = s[2..].trim_start().to_string();
        } else {
            let digits: usize = s.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                let after: String = s.chars().skip(digits).collect();
                if let Some(rest) = after
                    .strip_prefix('.')
                    .or_else(|| after.strip_prefix('、'))
                    .or_else(|| after.strip_prefix(')'))
                {
                    if rest.starts_with(char::is_whitespace) {
                        s = rest.trim_start().to_string();
                    }
                }
            }
        }
        lines.push(s);
    }
    lines
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 分句（split_sentences 等价）：按句末标点切，超长句在逗号/顿号处再切，
/// 每段不超过 max_len 字（按字符计，与 Python len(str) 一致）。
pub fn split_sentences(text: &str, max_len: usize) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        cur.push(c);
        if "。！？!?；;…".contains(c) {
            parts.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        let mut p: Vec<char> = p.trim().chars().collect();
        while p.len() > max_len {
            let cut = (0..max_len.min(p.len()))
                .rev()
                .find(|&j| "，,、".contains(p[j]))
                .filter(|&j| j >= 10)
                .unwrap_or(max_len - 1);
            out.push(p[..=cut].iter().collect());
            p = p[cut + 1..].to_vec();
        }
        if !p.is_empty() {
            out.push(p.iter().collect());
        }
    }
    out
}

/// edge-tts 不兼容控制字符剔除（与上游 remove_incompatible_characters 一致）。
pub fn strip_incompatible_chars(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            let n = c as u32;
            !(n <= 8 || n == 11 || n == 12 || (14..=31).contains(&n))
        })
        .collect()
}

pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// SSML（所选神经音色 +6% 语速，与 Python Communicate(rate="+6%") 一致）。
pub fn build_ssml(sentence: &str, voice: &str) -> String {
    let voice = if EDGE_VOICES.contains(&voice) { voice } else { EDGE_VOICE };
    format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='zh-CN'>\
         <voice name='{voice}'><prosody pitch='+0Hz' rate='{EDGE_RATE}' volume='+0%'>{}</prosody></voice></speak>",
        xml_escape(&strip_incompatible_chars(sentence))
    )
}

fn edge_timestamp() -> String {
    // 与 edge-tts date_to_string 同格式
    chrono::Utc::now()
        .format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
        .to_string()
}

/// 解析 HTTP Date 头（RFC 2822，如 "Wed, 16 Dec 2026 00:20:00 GMT"）为
/// unix 秒；403 校时钟用。手写解析避免给 chrono 加 feature。
pub fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    // [Wed,] 16 Dec 2026 00:20:00 GMT
    let (day, mon, year, hms) = if parts.len() >= 6 {
        (parts[1], parts[2], parts[3], parts[4])
    } else if parts.len() >= 5 {
        (parts[0], parts[1], parts[2], parts[3])
    } else {
        return None;
    };
    let month = match mon {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: i64 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let mut it = hms.split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let sec: i64 = it.next()?.parse().ok()?;
    // days-from-civil（Howard Hinnant 算法）
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + m * 60 + sec)
}

// ------------------------------------------------- Sec-MS-GEC v2 令牌
// 微软 2026-10 起 Read Aloud 握手改 v2 令牌：<16 hex CS64>-<64 hex
// SHA256 变体>，Sec-MS-GEC-Version=2-<Chromium 版本>。算法为协议互操作
// 所需的逆向常量与变换（edge-tts 7.3+ 的 drm.py 同理，LGPL-3.0；
// 本实现按协议行为重写，发布前请确认许可证标注，见 ATTRIBUTION）。
// 载荷 = 5 分钟取整的 Windows filetime ticks(100ns) 十进制串 + 固定
// TrustedClientToken。v1（普通 SHA256）已被服务端拒绝，不要回退。

const GEC_SHA256_INITIAL: [u32; 8] = [
    0x6A09_E667, 0xBB67_AE85, 0x3C6E_F372, 0xA54F_F53A, 0x510E_527F, 0x9B05_688C, 0x1F83_D9AB,
    0x5BE0_CD19,
];
const GEC_SHA256_STATE: [u32; 8] = [
    0xFD9F_BEA2, 0x9124_3CE7, 0xBE49_9094, 0xCD2E_1E0A, 0x6C00_6F49, 0x04BD_35AB, 0xFEB0_A7E4,
    0x03EF_FBD2,
];
const GEC_SHA256_SCHEDULE: [u32; 14] = [
    0xEB24_BF9E, 0x1558_691F, 0xA0C0_9EE2, 0x0CFA_32BA, 0xA622_EE8C, 0xD1DD_9491, 0xC0DD_25A0,
    0xF9E7_0AB6, 0xF0C3_1573, 0x7058_CE4E, 0x7188_E606, 0x00E5_AB33, 0xD258_B060, 0x7276_6564,
];
const GEC_SHA256_K: [u32; 64] = [
    0x428A_2F98, 0x7137_4491, 0xB5C0_FBCF, 0xE9B5_DBA5, 0x3956_C25B, 0x59F1_11F1, 0x923F_82A4,
    0xAB1C_5ED5, 0xD807_AA98, 0x1283_5B01, 0x2431_85BE, 0x550C_7DC3, 0x72BE_5D74, 0x80DE_B1FE,
    0x9BDC_06A7, 0xC19B_F174, 0xE49B_69C1, 0xEFBE_4786, 0x0FC1_9DC6, 0x240C_A1CC, 0x2DE9_2C6F,
    0x4A74_84AA, 0x5CB0_A9DC, 0x76F9_88DA, 0x983E_5152, 0xA831_C66D, 0xB003_27C8, 0xBF59_7FC7,
    0xC6E0_0BF3, 0xD5A7_9147, 0x06CA_6351, 0x1429_2967, 0x27B7_0A85, 0x2E1B_2138, 0x4D2C_6DFC,
    0x5338_0D13, 0x650A_7354, 0x766A_0ABB, 0x81C2_C92E, 0x9272_2C85, 0xA2BF_E8A1, 0xA81A_664B,
    0xC24B_8B70, 0xC76C_51A3, 0xD192_E819, 0xD699_0624, 0xF40E_3585, 0x106A_A070, 0x19A4_C116,
    0x1E37_6C08, 0x2748_774C, 0x34B0_BCB5, 0x391C_0CB3, 0x4ED8_AA4A, 0x5B9C_CA4F, 0x682E_6FF3,
    0x748F_82EE, 0x78A5_636F, 0x84C8_7814, 0x8CC7_0208, 0x90BE_FFFA, 0xA450_6CEB, 0xBEF9_A3F7,
    0xC671_78F2,
];
const GEC_CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E_91B1, 0xB327_00D0),
    (0x44DE_24C6, 0x88DF_F51D),
    (0x3BEB_65BC, 0x2951_4038),
    (0xC89C_5933, 0xB328_CBDF),
    (0x8D1E_C211, 0xD405_B4D5),
    (0x314E_F5D5, 0x26E5_5F3C),
    (0xE924_91B1, 0x6078_01C6),
    (0xF0A5_B9D5, 0x82B2_C1FB),
    (0x0606_4CF3, 0xFA51_A3DA),
    (0xDA79_FA60, 0x207C_C464),
    (0xBED2_0560, 0x3C3C_74F3),
    (0x89F9_C9F8, 0xD2D1_4B61),
    (0x35FA_38C6, 0xBB04_A2C1),
    (0xCB49_E3C6, 0xC562_6167),
];

fn gec_sigma0(v: u32) -> u32 {
    v.rotate_right(7) ^ v.rotate_right(18) ^ (v >> 3)
}
fn gec_sigma1(v: u32) -> u32 {
    v.rotate_right(17) ^ v.rotate_right(19) ^ (v >> 10)
}

fn gec_sha256_rounds(state: [u32; 8], words: &[u32; 64], first_round: usize) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
    for i in first_round..64 {
        // 第 14 轮起步时 K 换成调整值（v2 变体的关键差异）
        let k = if first_round == 14 && i == 14 {
            0xC9DC_06A7
        } else {
            GEC_SHA256_K[i]
        };
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(words[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    [a, b, c, d, e, f, g, h]
}

fn gec_expand_schedule(words: &mut [u32; 64], first_word: usize) {
    for i in first_word..64 {
        words[i] = gec_sigma1(words[i - 2])
            .wrapping_add(words[i - 7])
            .wrapping_add(gec_sigma0(words[i - 15]))
            .wrapping_add(words[i - 16]);
    }
}

/// v2 的 SHA256 变体：前 7 字节走预置状态/调度表，余下按标准分块，
/// 总长按 57+len 计（等效于在载荷前有 57 字节固定前缀）。
fn gec_sha256_v2_digest(data: &[u8]) -> [u8; 32] {
    let prefix: [u8; 7] = data[..7].try_into().expect("token payload >= 7 bytes");
    let mut words = [0u32; 64];
    words[14] = u32::from_be_bytes([0, prefix[0], prefix[1], prefix[2]]);
    words[15] = u32::from_be_bytes([prefix[3], prefix[4], prefix[5], prefix[6]]);
    for i in 16..30 {
        let mut val = GEC_SHA256_SCHEDULE[i - 16];
        if i - 2 >= 14 {
            let s1 = if i == 16 {
                gec_sigma1(words[i - 2]) ^ 0x000B_92C0
            } else {
                gec_sigma1(words[i - 2])
            };
            val = val.wrapping_add(s1);
        }
        if i - 7 >= 14 {
            val = val.wrapping_add(words[i - 7]);
        }
        if i - 15 >= 14 {
            let s0 = if i == 29 {
                gec_sigma0(words[i - 15]) ^ 0x059C_0B80
            } else {
                gec_sigma0(words[i - 15])
            };
            val = val.wrapping_add(s0);
        }
        words[i] = val;
    }
    words[30] = gec_sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(gec_sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(0xC9DC_06A7)
        .wrapping_sub(GEC_SHA256_K[14]);
    gec_expand_schedule(&mut words, 31);
    let working = gec_sha256_rounds(GEC_SHA256_STATE, &words, 14);
    let mut state = [0u32; 8];
    for i in 0..8 {
        state[i] = GEC_SHA256_INITIAL[i].wrapping_add(working[i]);
    }

    let length = 57 + data.len();
    let pad_zeros = (55i64 - length as i64).rem_euclid(64) as usize;
    let mut padded = Vec::with_capacity(data.len() - 7 + 1 + pad_zeros + 8);
    padded.extend_from_slice(&data[7..]);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&((length as u64) * 8).to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        gec_expand_schedule(&mut w, 16);
        let working = gec_sha256_rounds(state, &w, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }
    let mut out = [0u8; 32];
    for (i, w) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

fn gec_cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factors = [
        key_a.wrapping_mul(0x8289_3933),
        key_b.wrapping_mul(0x8289_3933),
    ];
    let mut terms: Vec<u32> = GEC_CS64_COEFFICIENTS
        .iter()
        .enumerate()
        .map(|(i, &(coeff, _))| coeff.wrapping_mul(factors[i % 2]))
        .collect();
    let mut offsets: Vec<u32> = GEC_CS64_COEFFICIENTS.iter().map(|&(_, off)| off).collect();

    // 载荷前置一个 0 字节后按小端 u32 切词，词数补偶
    let mut prefixed = Vec::with_capacity(1 + data.len());
    prefixed.push(0);
    prefixed.extend_from_slice(data);
    while prefixed.len() % 4 != 0 {
        prefixed.push(0);
    }
    let mut words: Vec<u32> = prefixed
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words.len() % 2 == 1 {
        words.push(0);
    }
    for (idx, word) in words.into_iter().enumerate() {
        let even = idx % 2 == 0;
        let mut term = word.wrapping_mul(if even { key_a } else { key_b });
        let mut offset = word
            .rotate_left(16)
            .wrapping_mul(if even { 0xEF05_69FB } else { 0xC317_13DB });
        if idx == 0 {
            term = term.wrapping_add(0xF2F9_0B1A_u32.wrapping_mul(factors[0]));
            offset = offset.wrapping_add(0x0B1A_0000);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let (mut swap_acc, mut swap_last, mut state, mut acc) = (0u32, 0u32, 0u32, 0u32);
    for i in (0..terms.len()).step_by(2) {
        let (x, y) = (terms[i], terms[i + 1]);
        let q = offsets[i].wrapping_add(x).rotate_left(16).wrapping_mul(0x76F5_0F34);
        swap_acc = swap_acc
            .wrapping_add(q.rotate_left(16).wrapping_mul(0xC3EF_EA97).wrapping_add(q));
        let q = offsets[i + 1]
            .wrapping_add(y)
            .rotate_left(16)
            .wrapping_mul(0x1881_CE3C);
        swap_last = q.rotate_left(16).wrapping_mul(0x35BD_1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        for m in [0xCF98_B111u32, 0x8708_5B9F, 0x12CE_B96D, 0x257E_1D83] {
            state = state.rotate_left(16).wrapping_mul(m);
        }
        acc = acc.wrapping_add(state);
        let mut t = state.wrapping_mul(key_b).wrapping_add(y);
        for m in [0xA274_16F5u32, 0xD383_96FF] {
            t = t.rotate_left(16).wrapping_mul(m);
        }
        state = t
            .rotate_left(16)
            .wrapping_mul(0x7C93_2B89)
            .rotate_left(16)
            .wrapping_mul(0xBFA4_9F69);
        acc = acc.wrapping_add(state);
    }
    (swap_last ^ state, swap_acc ^ acc)
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// 生成 Sec-MS-GEC v2 令牌（<16 hex>-<64 hex>），unix_secs 为当前
/// UTC 秒（已含时钟偏移校正）。5 分钟内同一令牌。
pub fn sec_ms_gec_v2(unix_secs: i64) -> String {
    const WIN_EPOCH_SECS: i64 = 11_644_473_600;
    let mut ticks = unix_secs + WIN_EPOCH_SECS;
    ticks -= ticks.rem_euclid(300);
    let payload = format!("{}{}", (ticks as i128) * 10_000_000, EDGE_TRUSTED_TOKEN);
    let digest = gec_sha256_v2_digest(payload.as_bytes());
    let (w0, w1) = gec_cs64_digest(payload.as_bytes(), &digest);
    let mut cs = [0u8; 8];
    cs[0..4].copy_from_slice(&w0.to_le_bytes());
    cs[4..8].copy_from_slice(&w1.to_le_bytes());
    format!("{}-{}", hex_upper(&cs), hex_upper(&digest))
}

fn sec_ms_gec_now() -> String {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + EDGE_CLOCK_SKEW_SECS.load(Ordering::Relaxed);
    sec_ms_gec_v2(unix)
}

// ---------------------------------------------------------------- 引擎

struct Shared {
    callbacks: VoiceCallbacks,
    model_dir: PathBuf,
    active: AtomicBool,
    speaking: AtomicBool,
    thinking: AtomicBool,
    stop_listen: AtomicBool,
    play_stop: AtomicBool,
    barge_armed: AtomicBool,
    generation: AtomicU64,
    device_name: Mutex<String>,
    last_spoken: Mutex<String>,
    /// 最近一句播报入队时刻：回声窗口判定（播报中/刚播完 10 秒内
    /// 短碎片按回声丢弃，窗口外短答复照常派发）。
    last_spoken_at: Mutex<Option<Instant>>,
    play_buf: Mutex<VecDeque<f32>>,
    speak_lock: Mutex<()>,
    selection: Mutex<TtsSelection>,
    selection_set: AtomicBool,
    prewarming: AtomicBool,
    /// 播报流代次：新流/stop_speaking 递增，旧生产者据此作废，
    /// 防打断后旧句合成完又串进新一轮。
    speak_gen: AtomicU64,
    playback_task: Mutex<Option<Arc<AtomicBool>>>,
    #[cfg(windows)]
    models: Mutex<Option<Arc<win::Models>>>,
}

pub struct VoiceEngine {
    shared: Arc<Shared>,
}

impl VoiceEngine {
    pub fn new(model_dir: PathBuf, callbacks: VoiceCallbacks) -> Arc<Self> {
        Arc::new(VoiceEngine {
            shared: Arc::new(Shared {
                callbacks,
                model_dir,
                active: AtomicBool::new(false),
                speaking: AtomicBool::new(false),
                thinking: AtomicBool::new(false),
                stop_listen: AtomicBool::new(true),
                play_stop: AtomicBool::new(true),
                barge_armed: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                device_name: Mutex::new(String::new()),
                last_spoken: Mutex::new(String::new()),
                last_spoken_at: Mutex::new(None),
                play_buf: Mutex::new(VecDeque::new()),
                speak_lock: Mutex::new(()),
                selection: Mutex::new(TtsSelection::default()),
                selection_set: AtomicBool::new(false),
                prewarming: AtomicBool::new(false),
                speak_gen: AtomicU64::new(0),
                playback_task: Mutex::new(None),
                #[cfg(windows)]
                models: Mutex::new(None),
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn simulate_listener(&self) {
        self.shared.active.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn simulate_listening(&self,active:bool){self.shared.active.store(active,Ordering::SeqCst);}
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst)
    }

    pub fn is_speaking(&self) -> bool {
        self.shared.speaking.load(Ordering::SeqCst)
    }

    /// 设置里改语音选择后即时生效（下一次 speak 用新选择）；
    /// 选择真的变了就后台预热垫话缓存（首次注入配置不预热，
    /// 等语音启动时再热，免得没开语音先烧网络合成）。
    pub fn set_selection(&self, sel: TtsSelection) {
        vlog(&format!(
            "tts selection engine={} voice={} offline={}",
            sel.engine, sel.voice, sel.offline
        ));
        let changed = {
            let mut cur = self.shared.selection.lock().unwrap();
            let changed = *cur != sel;
            *cur = sel;
            changed
        };
        let was_set = self.shared.selection_set.swap(true, Ordering::SeqCst);
        if changed && was_set {
            self.prewarm_fillers();
        }
    }

    /// 后台预热垫话+应答的 TTS 缓存（已缓存的 synth 直接命中，
    /// 几乎零成本）；语音启动与选择变更时调用，防重复并发。
    pub fn prewarm_fillers(&self) {
        #[cfg(windows)]
        {
            if self.shared.prewarming.swap(true, Ordering::SeqCst) {
                return;
            }
            let shared = self.shared.clone();
            std::thread::Builder::new()
                .name("voice-prewarm".into())
                .spawn(move || {
                    let t0 = Instant::now();
                    let sel = shared.selection.lock().unwrap().clone();
                    // 预热串行后台热完。短应答最先热（简单问题
                    // 延迟应答靠它），复杂垫话随后；全部走缓存。
                    let texts: Vec<&str> =
                        ACKS.iter().chain(FILLERS.iter()).copied().collect();
                    // edge 握手偶发超时：预热中首句 edge 失败后，
                    // 其余句直接走离线入缓存，不逐句白等 edge 超时
                    // （缓存按实际引擎存，播报时先查缓存直接命中）。
                    let edge_failed = AtomicBool::new(false);
                    for pair in texts.chunks(1) {
                    std::thread::scope(|scope| {
                        for text in pair.iter().copied() {
                            let shared = &shared;
                            let sel = &sel;
                            let edge_failed = &edge_failed;
                            scope.spawn(move || {
                                // 选择中途又变了：旧选择预热作废
                                if *shared.selection.lock().unwrap() != *sel {
                                    return;
                                }
                                let use_sel = if sel.engine == "edge"
                                    && edge_failed.load(Ordering::SeqCst)
                                {
                                    TtsSelection { engine: "matcha".into(), ..sel.clone() }
                                } else {
                                    sel.clone()
                                };
                                let mut models = shared.models.try_lock().ok().and_then(|m| m.clone());
                                match win::synth_sentence(shared, &mut models, text, &use_sel, false, &mut None) {
                                    Ok(_) => {
                                        if use_sel.engine == "edge"
                                            && tts_cache_load_in(&tts_cache_dir(), "edge", sel, text)
                                                .is_none()
                                        {
                                            edge_failed.store(true, Ordering::SeqCst);
                                        }
                                    }
                                    Err(e) => {
                                        vlog(&format!("timing prewarm fail text={text:?} {e}"));
                                    }
                                }
                            });
                        }
                    });
                    }
                    vlog(&format!(
                        "timing prewarm_done engine={} ms={}",
                        sel.engine,
                        t0.elapsed().as_millis()
                    ));
                    shared.prewarming.store(false, Ordering::SeqCst);
                })
                .ok();
        }
    }

    pub fn selection(&self) -> TtsSelection {
        self.shared.selection.lock().unwrap().clone()
    }

    pub fn device_name(&self) -> String {
        self.shared.device_name.lock().unwrap().clone()
    }

    pub fn models_ready(&self) -> bool {
        models_ready(&self.shared.model_dir)
    }

    /// 脑子思考期标记（转写已交脑子、答案未回）：发 thinking 状态，
    /// speak 开始时自动清。Python 版引擎从不发 thinking，服务层靠
    /// 状态字段；Rust 侧由接线方在 on_utterance 后调用本方法补齐。
    pub fn set_thinking(&self, thinking: bool) {
        self.shared.thinking.store(thinking, Ordering::SeqCst);
        if thinking && self.is_active() {
            (self.shared.callbacks.on_state)("thinking");
        }
    }

    /// 后台预加载识别和断句模型，失败时首次开麦重试。
    pub fn preload(&self) {
        #[cfg(windows)]
        {
            let shared = self.shared.clone();
            std::thread::Builder::new()
                .name("voice-preload".into())
                .spawn(move || {
                    let t = Instant::now();
                    match win::load_models(&shared) {
                        Ok(_) => vlog(&format!("timing asr_preload ms={}", t.elapsed().as_millis())),
                        Err(e) => vlog(&format!("asr preload failed; retry on activation: {e}")),
                    }
                })
                .ok();
        }
    }

    /// 启动聆听。模型未齐返回 Err("本机语音模型还没下载完")，
    /// 与 Python start() 的 (False, msg) 对应；已在运行直接 Ok。
    pub fn start(&self) -> Result<(), String> {
        if self.is_active() {
            return Ok(());
        }
        if !self.models_ready() {
            return Err("本机语音模型还没下载完".into());
        }
        #[cfg(not(windows))]
        {
            return Err("语音通话模式仅 Windows 可用".into());
        }
        #[cfg(windows)]
        {
            // 只读记录一笔启动（不查、不调系统音量，见模块头铁律）
            vlog("start (no volume request; volume untouched)");
            self.shared.stop_listen.store(false, Ordering::SeqCst);
            self.shared.active.store(true, Ordering::SeqCst);
            let generation = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
            let started = Instant::now();
            self.prewarm_fillers();
            let shared = self.shared.clone();
            std::thread::Builder::new()
                .name("voice-mode".into())
                .spawn(move || win::listen_loop(shared, generation, started))
                .map_err(|e| {
                    self.shared.active.store(false, Ordering::SeqCst);
                    format!("语音线程启动失败：{e}")
                })?;
            return Ok(());
        }
        #[allow(unreachable_code)]
        Err("语音通话模式仅 Windows 可用".into())
    }

    pub fn stop(&self) {
        vlog("stop (no volume request; volume untouched)");
        self.shared.active.store(false, Ordering::SeqCst);
        self.shared.stop_listen.store(true, Ordering::SeqCst);
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        self.stop_speaking();
        (self.shared.callbacks.on_state)("off");
    }

    /// 分句合成播放（预取流水线：播当前句时合成下一句）；
    /// 阻塞到播完或被打断。返回 true=完整播完。
    pub fn speak(&self, text: &str) -> bool {
        self.speak_with(text, None)
    }

    /// 指定选择朗读（设置试听用，不改当前选择）；None 用当前选择。
    pub fn speak_with(&self, text: &str, sel: Option<TtsSelection>) -> bool {
        #[cfg(not(windows))]
        {
            let _ = (text, sel);
            (self.shared.callbacks.on_error)("语音通话模式仅 Windows 可用".into());
            return false;
        }
        #[cfg(windows)]
        {
            let sel = sel.unwrap_or_else(|| self.selection());
            return win::speak(&self.shared, text, &sel);
        }
        #[allow(unreachable_code)]
        false
    }

    /// 单流连续播报：句子经 channel 陆续到达（垫话→模型分句），
    /// 生产者预合成下一句与当前句播放并行，消除句间合成空档。
    /// channel 关闭且全部播完返回 true；barge-in/停止返回 false，
    /// 剩余句子整队作废（调用方据此取消后续入队）。
    pub fn speak_stream(&self, rx: std::sync::mpsc::Receiver<String>) -> bool {
        #[cfg(not(windows))]
        {
            let _ = rx;
            (self.shared.callbacks.on_error)("语音通话模式仅 Windows 可用".into());
            return false;
        }
        #[cfg(windows)]
        {
            let sel = self.selection();
            return win::speak_stream(&self.shared, rx, &sel);
        }
        #[allow(unreachable_code)]
        false
    }

    pub fn stop_speaking(&self) {
        self.shared.speak_gen.fetch_add(1, Ordering::SeqCst);
        self.shared.play_stop.store(true, Ordering::SeqCst);
        self.shared.play_buf.lock().unwrap().clear();
    }
}

impl Drop for VoiceEngine {
    fn drop(&mut self) {
        self.shared.stop_listen.store(true, Ordering::SeqCst);
        self.shared.play_stop.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- Windows 实现

#[cfg(windows)]
mod win {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::sync::mpsc;

    pub struct Models {
        recognizer: Mutex<sherpa_onnx::OfflineRecognizer>,
        vad: Mutex<sherpa_onnx::VoiceActivityDetector>,
        tts: Mutex<Option<sherpa_onnx::OfflineTts>>,
    }

    pub fn load_models(shared: &Arc<Shared>) -> Result<Arc<Models>, String> {
        let mut guard = shared.models.lock().unwrap();
        if let Some(m) = guard.as_ref() {
            return Ok(m.clone());
        }
        let dir = &shared.model_dir;
        // SenseVoice 离线识别（中文优先、ITN 开，与 Python 版一致）
        let mut asr_cfg = sherpa_onnx::OfflineRecognizerConfig::default();
        asr_cfg.model_config.sense_voice = sherpa_onnx::OfflineSenseVoiceModelConfig {
            model: Some(path_str(&dir.join("sensevoice").join("model.int8.onnx"))),
            language: Some("zh".into()),
            use_itn: true,
        };
        asr_cfg.model_config.tokens =
            Some(path_str(&dir.join("sensevoice").join("tokens.txt")));
        asr_cfg.model_config.num_threads = 4;
        let recognizer = sherpa_onnx::OfflineRecognizer::create(&asr_cfg)
            .ok_or("SenseVoice 识别器创建失败")?;

        let vad_cfg = sherpa_onnx::VadModelConfig {
            silero_vad: sherpa_onnx::SileroVadModelConfig {
                model: Some(path_str(&dir.join("silero_vad.onnx"))),
                threshold: 0.35,
                min_silence_duration: SILENCE_SECONDS,
                min_speech_duration: 0.15,
                window_size: FRAME as i32,
                ..Default::default()
            },
            sample_rate: SAMPLE_RATE as i32,
            ..Default::default()
        };
        let vad = sherpa_onnx::VoiceActivityDetector::create(&vad_cfg, 120.0)
            .ok_or("Silero VAD 创建失败")?;

        let models = Arc::new(Models {
            recognizer: Mutex::new(recognizer),
            vad: Mutex::new(vad),
            tts: Mutex::new(None),
        });
        *guard = Some(models.clone());
        Ok(models)
    }

    fn offline_tts(dir: &Path) -> Result<sherpa_onnx::OfflineTts,String> {
        let mdir = dir.join("matcha");
        let tts_cfg = sherpa_onnx::OfflineTtsConfig {
            model: sherpa_onnx::OfflineTtsModelConfig {
                matcha: sherpa_onnx::OfflineTtsMatchaModelConfig {
                    acoustic_model: Some(path_str(&mdir.join("model-steps-3.onnx"))),
                    vocoder: Some(path_str(&mdir.join("vocos-22khz-univ.onnx"))),
                    lexicon: Some(path_str(&mdir.join("lexicon.txt"))),
                    tokens: Some(path_str(&mdir.join("tokens.txt"))),
                    data_dir: Some(path_str(&mdir.join("dict"))),
                    ..Default::default()
                },
                num_threads: 4,
                provider: Some("cpu".into()),
                ..Default::default()
            },
            rule_fsts: Some(
                ["phone.fst", "date.fst", "number.fst"]
                    .iter()
                    .map(|f| path_str(&mdir.join(f)))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            max_num_sentences: 1,
            ..Default::default()
        };
        let tts = sherpa_onnx::OfflineTts::create(&tts_cfg).ok_or("Matcha TTS 创建失败")?;

        Ok(tts)
    }

    /// 回声窗口：正在播报，或最近一句播报在 10 秒内。
    fn recently_spoke(shared: &Arc<Shared>) -> bool {
        if shared.speaking.load(Ordering::SeqCst) {
            return true;
        }
        shared
            .last_spoken_at
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
    }

    #[test]
    #[ignore="requires local synthetic WAV fixtures"]
    fn replay_r11() {
        let engine=VoiceEngine::new(PathBuf::from(std::env::var("WBAGENT_VOICE_MODELS").unwrap()), VoiceCallbacks {
            on_utterance:Arc::new(|_,_|{}), on_state:Arc::new(|_|{}), on_level:Arc::new(|_|{}), on_error:Arc::new(|_|{})
        });
        let m=load_models(&engine.shared).unwrap();
        let dir=PathBuf::from(std::env::var("CORE_QA_AUDIO").unwrap());let mut lines=vec![]; for i in 0..40 {
            let Ok(b)=std::fs::read(dir.join(format!("{i}.wav"))) else {break};
            let audio=resample_linear(&parse_wav_pcm16(&b).unwrap(),OUT_RATE,SAMPLE_RATE);
            let mut clip=vec![0f32;4096]; clip.extend_from_slice(&audio); clip.extend(vec![0f32;24000]);
            let t=Instant::now();
            let vad=m.vad.lock().unwrap();
            for f in clip.chunks_exact(FRAME) {vad.accept_waveform(f);}
            let mut out=Vec::new();
            while !vad.is_empty() {
                let seg=vad.front().unwrap().samples().to_vec();
                vad.pop();
                if seg.len()>=4800 {out.push(transcribe(&m,&seg,"",false,ReplyOrigin{quiet_start:true,..Default::default()}));}
            }
            let line=out.join("");lines.push(line.clone());
            println!("QA {i} {} {} {:?}",t.elapsed().as_millis(),ReplyOrigin{quiet_start:true,..Default::default()}.accepts(&line,&line,"请继续，微信还是浏览器",true),line);
        }
        assert!(!lines.is_empty());
        std::fs::write(dir.join("recognized.json"),serde_json::to_vec(&lines).unwrap()).unwrap();
    }

    fn transcribe(
        models: &Models,
        samples: &[f32],
        last_spoken: &str,
        recently_spoke: bool,
        origin: ReplyOrigin,
    ) -> String {
        let normalized = normalize_for_asr(samples);
        let text = {
            let recognizer = models.recognizer.lock().unwrap();
            let stream = recognizer.create_stream();
            stream.accept_waveform(SAMPLE_RATE as i32, &normalized);
            recognizer.decode(&stream);
            stream
                .get_result()
                .map(|r| r.text)
                .unwrap_or_default()
        };
        let raw = strip_sensevoice_tags(text.trim());
        let text = apply_hotwords(&raw);
        // 自听/碎片闸：垫话黑名单、回声片段、回声窗口内短碎片
        // 一律不派发——这是自听循环的断点（2026-12-17 实证）。
        if !origin.accepts(&raw, &text, last_spoken, recently_spoke) {
            if !raw.is_empty() {
                vlog(&format!(
                    "transcript dropped echo/fragment {raw:?} recently_spoke={recently_spoke}"
                ));
            }
            String::new()
        } else {
            text
        }
    }

    // ------------------------------------------------------------ 录音

    trait ToF32: Copy {
        fn to_f32(self) -> f32;
    }
    impl ToF32 for f32 {
        fn to_f32(self) -> f32 {
            self
        }
    }
    impl ToF32 for f64 {
        fn to_f32(self) -> f32 {
            self as f32
        }
    }
    impl ToF32 for i16 {
        fn to_f32(self) -> f32 {
            self as f32 / 32768.0
        }
    }
    impl ToF32 for u16 {
        fn to_f32(self) -> f32 {
            (self as f32 - 32768.0) / 32768.0
        }
    }
    impl ToF32 for i32 {
        fn to_f32(self) -> f32 {
            self as f32 / 2_147_483_648.0
        }
    }
    impl ToF32 for u8 {
        fn to_f32(self) -> f32 {
            (self as f32 - 128.0) / 128.0
        }
    }

    struct MicPick {
        device: cpal::Device,
        name: String,
        config: cpal::StreamConfig,
        format: cpal::SampleFormat,
    }

    fn pick_input_device() -> Option<MicPick> {
        let host = cpal::default_host();
        let mut best: Option<(i32, MicPick)> = None;
        if let Ok(devices) = host.input_devices() {
            for device in devices {
                let name = device
                    .description()
                    .map(|d| d.name().to_string())
                    .unwrap_or_default();
                let Some(score) = mic_score(&name) else {
                    continue;
                };
                let Ok(supported) = device.default_input_config() else {
                    continue;
                };
                let pick = MicPick {
                    device,
                    name,
                    config: supported.config(),
                    format: supported.sample_format(),
                };
                if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                    best = Some((score, pick));
                }
            }
        }
        if let Some((_, pick)) = best {
            return Some(pick);
        }
        // 全部被排除/枚举失败时退系统默认（Python 版同样退默认）
        let device = host.default_input_device()?;
        let supported = device.default_input_config().ok()?;
        Some(MicPick {
            name: device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_else(|_| "系统默认".into()),
            config: supported.config(),
            format: supported.sample_format(),
            device,
        })
    }

    #[derive(Default)]
    struct MicStats {
        blocks: AtomicU64,
        first_us: AtomicU64,
        startup_xruns: AtomicU64,
        runtime_xruns: AtomicU64,
        dropped: AtomicU64,
    }
    impl MicStats {
        fn snapshot(&self) -> String {
            let read = |v: &AtomicU64| v.load(Ordering::Relaxed);
            format!("first_us={} blocks={} startup_xruns={} runtime_xruns={} queue_drops={}",
                read(&self.first_us),read(&self.blocks),read(&self.startup_xruns),
                read(&self.runtime_xruns),read(&self.dropped))
        }
    }

    fn build_input<T>(
        pick: &MicPick,
        tx: mpsc::SyncSender<Vec<f32>>,
        free: mpsc::Receiver<Vec<f32>>,
        stats: Arc<MicStats>,
        started: Instant,
    ) -> Result<cpal::Stream, String>
    where
        T: cpal::SizedSample + ToF32,
    {
        let errors = stats.clone();
        pick.device
            .build_input_stream::<T, _, _>(
                pick.config,
                move |data: &[T], _: &cpal::InputCallbackInfo| {
                    if stats.blocks.fetch_add(1, Ordering::Relaxed) == 0 {
                        stats.first_us.store(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                    // Do not score channels, resample or write files on the WASAPI callback.
                    let Ok(mut buf) = free.try_recv() else {
                        stats.dropped.fetch_add(1, Ordering::Relaxed);
                        return;
                    };
                    buf.clear();
                    buf.extend(data.iter().map(|s| s.to_f32()));
                    if tx.try_send(buf).is_err() { stats.dropped.fetch_add(1, Ordering::Relaxed); }
                },
                move |err| {
                    if err.kind() == cpal::ErrorKind::Xrun {
                        let counter = if errors.blocks.load(Ordering::Relaxed)==0 {
                            &errors.startup_xruns
                        } else { &errors.runtime_xruns };
                        counter.fetch_add(1,Ordering::Relaxed);
                    } else { vlog(&format!("mic stream error {err}")); }
                },
                None,
            )
            .map_err(|e| e.to_string())
    }

    pub fn listen_loop(shared: Arc<Shared>, generation: u64, started: Instant) {
        let alive = |shared: &Arc<Shared>| {
            !shared.stop_listen.load(Ordering::SeqCst)
                && shared.generation.load(Ordering::SeqCst) == generation
        };
        let Some(mut pick) = pick_input_device() else {
            shared.active.store(false, Ordering::SeqCst);
            (shared.callbacks.on_error)("麦克风打不开（无可用输入设备）".into());
            return;
        };
        let rate = pick.config.sample_rate;
        let chans = pick.config.channels;
        vlog(&format!(
            "mic device={} rate={} chans={} format={:?}",
            pick.name, rate, chans, pick.format
        ));
        *shared.device_name.lock().unwrap() = pick.name.clone();

        let stats=Arc::new(MicStats::default());
        if !alive(&shared) { return; }
        // WASAPI shared-mode capture still delivers small packets. Reserve space
        // for scheduler jitter instead of relying on the device minimum.
        let open = |pick: &MicPick| -> Result<_, String> {
            const BLOCKS: usize = 512;
            let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(BLOCKS);
            let (recycle, free) = mpsc::sync_channel(BLOCKS);
            for _ in 0..BLOCKS {
                let _ = recycle.try_send(Vec::with_capacity((rate as usize/50)*chans as usize));
            }
            let stream = match pick.format {
                cpal::SampleFormat::F32 => build_input::<f32>(pick, tx, free, stats.clone(), started),
                cpal::SampleFormat::F64 => build_input::<f64>(pick, tx, free, stats.clone(), started),
                cpal::SampleFormat::I16 => build_input::<i16>(pick, tx, free, stats.clone(), started),
                cpal::SampleFormat::U16 => build_input::<u16>(pick, tx, free, stats.clone(), started),
                cpal::SampleFormat::I32 => build_input::<i32>(pick, tx, free, stats.clone(), started),
                cpal::SampleFormat::U8 => build_input::<u8>(pick, tx, free, stats.clone(), started),
                other => Err(format!("不支持的采样格式 {other:?}")),
            };
            let stream = stream?;
            stream.play().map_err(|e| e.to_string())?;
            Ok((stream,rx,recycle))
        };
        let original = pick.config.buffer_size;
        pick.config.buffer_size = cpal::BufferSize::Fixed(rate / 10);
        let input = open(&pick).or_else(|err| {
            if !alive(&shared) { return Err(err); }
            vlog(&format!("mic 100ms buffer unsupported, retry default: {err}"));
            pick.config.buffer_size = original;
            open(&pick)
        });
        let (stream,rx,recycle) = match input {
            Err(_) if !alive(&shared) => return,
            Ok(s) => s,
            Err(e) => {
                shared.active.store(false, Ordering::SeqCst);
                vlog(&format!("mic open error {} {e}", pick.name));
                (shared.callbacks.on_error)(format!("麦克风打不开（{}）：{e}", pick.name));
                return;
            }
        };
        if !alive(&shared) { return; }
        vlog(&format!("timing mic_stream_started ms={} buffer={:?}",started.elapsed().as_millis(),pick.config.buffer_size));
        (shared.callbacks.on_state)("listening");
        // Capture speech during cold initialization; consume buffered frames in order.
        let models = match load_models(&shared) {
            Ok(m) => m,
            Err(e) => {
                if !alive(&shared) { return; }
                shared.active.store(false, Ordering::SeqCst);
                (shared.callbacks.on_error)(format!("语音模型加载失败：{e}"));
                return;
            }
        };
        if !alive(&shared) { return; }
        vlog(&format!("timing asr_ready ms={} {}",started.elapsed().as_millis(),stats.snapshot()));
        models.vad.lock().unwrap().reset();
        let mut resampler = FrameResampler::new(rate);
        let mut gain = 1.0f32;
        let mut barge = BargeDetector::default();
        // Freefall 部分转写提前开工：自维护语音缓冲，静默 350ms 起
        // 增量转写+离线完整性判断，完整即派发，不等 VAD 1s 断句。
        // early_text 记已提前派发的文本，VAD 段到达时去重。
        let mut partial_buf: Vec<f32> = Vec::new();
        let mut last_voice_at: Option<Instant> = None;
        let mut last_partial_at = Instant::now() - Duration::from_secs(1);
        let mut early_text: Option<String> = None;
        // 播放期派发闸状态：本段语音是否在播报时捕获、打断检测
        // 是否确认过真人插话。段处理完即清。
        let mut origin = ReplyOrigin::default();
        let mut last_level = Instant::now() - Duration::from_millis(200);
        let mut stat_t = Instant::now();
        let (mut stat_max_rms, mut stat_max_peak, mut stat_speech) = (0.0f32, 0.0f32, 0u32);

        while alive(&shared) {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(block) => {
                    let mono = strongest_channel(&block, chans as usize);
                    let _ = recycle.try_send(block);
                    resampler.push(&mono);
                },
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            while let Some(frame) = resampler.next_frame() {
                if !alive(&shared) {
                    break;
                }
                let frame_rms = rms(&frame);
                let now = Instant::now();
                if now.duration_since(last_level) > Duration::from_millis(80) {
                    last_level = now;
                    (shared.callbacks.on_level)((frame_rms * 14.0).min(1.0));
                }
                stat_max_rms = stat_max_rms.max(frame_rms);
                stat_max_peak = stat_max_peak.max(peak(&frame));
                let speaking = shared.speaking.load(Ordering::SeqCst);
                gain = adaptive_gain(gain, frame_rms, speaking);
                let feed = feed_frame(&frame, gain);
                let detected = {
                    let vad = models.vad.lock().unwrap();
                    vad.accept_waveform(&feed);
                    vad.detected()
                };
                if detected {
                    stat_speech += 1;
                }
                if now.duration_since(stat_t) >= Duration::from_secs(5) {
                    vlog(&format!(
                        "listen max_rms={stat_max_rms:.6} max_peak={stat_max_peak:.6} gain={gain:.1} speech_frames={stat_speech} speaking={speaking}"
                    ));
                    vlog(&format!("mic_stats {}",stats.snapshot()));
                    stat_t = now;
                    stat_max_rms = 0.0;
                    stat_max_peak = 0.0;
                    stat_speech = 0;
                }
                // ---- 打断检测：播放中人声持续约 0.3 秒且电平明显高于回声
                if barge.update(
                    speaking,
                    shared.barge_armed.load(Ordering::SeqCst),
                    detected,
                    frame_rms,
                ) {
                    vlog(&format!(
                        "timing barge_in rms={frame_rms:.4} echo={:.4}",
                        barge.echo_rms
                    ));
                    origin.confirmed = true;
                    // Cancel the owner of this playback, not a later voice task.
                    if let Some(flag) = shared.playback_task.lock().unwrap().as_ref() {
                        flag.store(true, Ordering::Release);
                    }
                    shared.play_stop.store(true, Ordering::SeqCst);
                    shared.play_buf.lock().unwrap().clear();
                    (shared.callbacks.on_state)("listening");
                }
                // ---- 部分转写提前开工（Freefall 借鉴）
                // 播放期也保留人声缓冲：打断成功后这段就是新指令，
                // 不再整段丢弃（旧版 speaking 时清空+段丢弃，用户
                // 说话打不断就等于没说）。回声由 is_self_echo 过滤。
                if detected {
                    // 只认「播报中才开始」的语音段：用户先开口、垫话
                    // 后响起的续说不算回声捕获，免得误杀真人指令。
                    let new_speech = last_voice_at
                        .map_or(true, |lv| now.duration_since(lv) > Duration::from_millis(700));
                    if new_speech {
                        let gap = shared.last_spoken_at.lock().unwrap().map(|t| t.elapsed());
                        origin.begin(speaking, gap);
                    }
                    partial_buf.extend_from_slice(&feed);
                    if partial_buf.len() > SAMPLE_RATE as usize * 30 {
                        partial_buf.clear();
                    }
                    last_voice_at = Some(now);
                } else if let Some(lv) = last_voice_at {
                    let silence_ms = now.duration_since(lv).as_millis() as u64;
                    let dur = partial_buf.len() as f32 / SAMPLE_RATE as f32;
                    if silence_ms >= 350
                        && dur >= 0.5
                        && now.duration_since(last_partial_at) >= Duration::from_millis(300)
                    {
                        last_partial_at = now;
                        let last = shared.last_spoken.lock().unwrap().clone();
                        let text = transcribe(
                            &models,
                            &partial_buf,
                            &last,
                            recently_spoke(&shared), origin,
                        );
                        let decision =
                            super::super::freefall::assess_partial(&text, silence_ms);
                        vlog(&format!(
                            "partial {text:?} silence={silence_ms} complete={} reason={}",
                            decision.complete, decision.reason
                        ));
                        if permission_reply(&normalize_transcript_key(&text)).is_none()
                            && (is_stop_command(&text)||!["点击","勾选","点一下","聚焦","输入","打开","关闭","删除","发送"].iter().any(|verb|text.contains(verb)))
                            && decision.addressed
                            && decision.complete
                            && !text.is_empty()
                            && playback_dispatch_allowed(
                                origin.during_playback,
                                origin.confirmed,
                                &text,
                            )
                        {
                            early_text = Some(text.clone());
                            partial_buf.clear();
                            last_voice_at = None;
                            if alive(&shared) { (shared.callbacks.on_utterance)(text,None); }
                        }
                    }
                    if silence_ms > 2500 {
                        origin = ReplyOrigin::default();
                        partial_buf.clear();
                        last_voice_at = None;
                    }
                }
                // ---- 一句话说完（静默满 1 秒由 VAD 断句；提前派发过的去重）
                loop {
                    let segment = {
                        let vad = models.vad.lock().unwrap();
                        if vad.is_empty() {
                            None
                        } else {
                            // 必须先拷贝 samples 再 pop（Python 版 2026-12-14
                            // 光听不说话根因：pop 后 samples 变空）
                            let samples = vad
                                .front()
                                .map(|seg| seg.samples().to_vec())
                                .unwrap_or_default();
                            vad.pop();
                            Some(samples)
                        }
                    };
                    let Some(samples) = segment else { break };
                    let segment_origin = std::mem::take(&mut origin);
                    let dur = samples.len() as f32 / SAMPLE_RATE as f32;
                    vlog(&format!(
                        "segment dur={dur:.2} peak={:.4} speaking={}",
                        peak(&samples),
                        shared.speaking.load(Ordering::SeqCst)
                    ));
                    if dur < 0.3 || dur > MAX_UTTERANCE {
                        continue;
                    }
                    // 播放期的段不再整段丢弃：转写后靠 is_self_echo
                    // 滤自家回声，真人新指令照常派发（派发即停播旧轮）。
                    let last = shared.last_spoken.lock().unwrap().clone();
                    let text = transcribe(
                        &models,
                        &samples,
                        &last,
                        recently_spoke(&shared), segment_origin,
                    );
                    vlog(&format!("transcript {text:?}"));
                    partial_buf.clear();
                    last_voice_at = None;
                    // 已提前派发同一句：VAD 段只作确认，不重复派发。
                    // 段文本明显更长（用户续说了）则照常派发完整句。
                    let gate_ok = playback_dispatch_allowed(
                        segment_origin.during_playback,
                        segment_origin.confirmed,
                        &text,
                    );
                    if !gate_ok && !text.is_empty() {
                        vlog(&format!(
                            "transcript dropped playback echo (no barge) {text:?}"
                        ));
                    }

                    let dup = early_text.take().is_some_and(|e| {
                        text == e || (text.contains(&e) && text.chars().count() <= e.chars().count() + 2)
                    });
                    if dup {
                        vlog("transcript dup of early partial, skipped");
                    } else if gate_ok && !text.is_empty() {
                        if alive(&shared) { (shared.callbacks.on_utterance)(text,
                                segment_origin.began.filter(|_|segment_origin.quiet_start && !segment_origin.during_playback)); }
                    }
                }
            }
        }
        drop(stream);
        vlog(&format!("mic_end {}",stats.snapshot()));
        if shared.generation.load(Ordering::SeqCst)==generation || !shared.active.load(Ordering::SeqCst) {
            models.vad.lock().unwrap().reset();
        }
    }

    // ------------------------------------------------------------ 合成

    fn synth_matcha(dir: &Path, models: &Models, sentence: &str, pitch: f32) -> Result<Vec<f32>, String> {
        let (samples, src_rate) = {
            let mut guard = models.tts.lock().unwrap();
            if guard.is_none() { *guard = Some(offline_tts(dir)?); }
            let tts = guard.as_ref().ok_or("离线语音模型未就绪")?;
            let gen = sherpa_onnx::GenerationConfig {
                sid: 0,
                speed: 1.05,
                ..Default::default()
            };
            let audio = tts
                .generate_with_config::<fn(&[f32], f32) -> bool>(sentence, &gen, None)
                .ok_or("Matcha 合成失败")?;
            (audio.samples().to_vec(), audio.sample_rate())
        };
        if src_rate <= 0 {
            return Err("Matcha 返回采样率异常".into());
        }
        // 变调：按 pitch 缩放等效采样率（低沉拉长/明亮缩短）
        let eff = ((src_rate as f32) * pitch).round().max(1.0) as u32;
        Ok(resample_linear(&samples, eff, OUT_RATE))
    }

    /// 解析 http://host:port 形态代理（resolved_proxy 的输出形态）。
    fn parse_proxy(proxy: &str) -> Option<(String, u16)> {
        let rest = proxy.split("://").nth(1).unwrap_or(proxy);
        let hostport = rest.split('/').next().unwrap_or("");
        let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
        let (host, port) = hostport.rsplit_once(':')?;
        Some((
            host.trim_matches(['[', ']']).to_string(),
            port.parse().ok()?,
        ))
    }

    fn dial_edge(deadline: Instant) -> Result<TcpStream, String> {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        if timeout.is_zero() {
            return Err("edge-tts 连接超时".into());
        }
        // 代理与模型/搜索同口径（环境变量失效落注册表，60 秒缓存）
        let proxy = super::super::brain::llm::resolved_proxy();
        let mut stream = match proxy.as_deref().and_then(parse_proxy) {
            Some((phost, pport)) => {
                let addr = (phost.as_str(), pport)
                    .to_socket_addrs()
                    .map_err(|e| format!("代理地址解析失败：{e}"))?
                    .next()
                    .ok_or("代理地址解析为空")?;
                let mut s = TcpStream::connect_timeout(&addr, timeout)
                    .map_err(|e| format!("代理连接失败：{e}"))?;
                s.set_read_timeout(Some(timeout)).ok();
                s.set_write_timeout(Some(timeout)).ok();
                let req = format!(
                    "CONNECT {EDGE_HOST}:443 HTTP/1.1\r\nHost: {EDGE_HOST}:443\r\nProxy-Connection: Keep-Alive\r\n\r\n"
                );
                s.write_all(req.as_bytes())
                    .map_err(|e| format!("代理 CONNECT 发送失败：{e}"))?;
                // 读响应头到 \r\n\r\n 为止（逐字节，防吞掉后续 TLS 字节）
                let mut head = Vec::with_capacity(256);
                let mut byte = [0u8; 1];
                loop {
                    if Instant::now() >= deadline || head.len() > 8192 {
                        return Err("代理 CONNECT 超时".into());
                    }
                    let n = s
                        .read(&mut byte)
                        .map_err(|e| format!("代理 CONNECT 读取失败：{e}"))?;
                    if n == 0 {
                        return Err("代理 CONNECT 被关闭".into());
                    }
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&head);
                if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
                    let first = head.lines().next().unwrap_or("");
                    return Err(format!("代理 CONNECT 拒绝：{first}"));
                }
                s
            }
            None => {
                let addr = (EDGE_HOST, 443)
                    .to_socket_addrs()
                    .map_err(|e| format!("edge 域名解析失败：{e}"))?
                    .next()
                    .ok_or("edge 域名解析为空")?;
                TcpStream::connect_timeout(&addr, timeout)
                    .map_err(|e| format!("edge 连接失败：{e}"))?
            }
        };
        stream.set_nodelay(true).ok();
        // 读超时 2 秒一轮：握手够用，读循环靠它查 deadline/打断
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
        Ok(stream)
    }

    fn random_hex32() -> String {
        format!("{:032x}", rand::random::<u128>())
    }

    /// edge-tts 直连合成一句 -> f32 PCM @24k。失败抛 Err 由上层回退 Matcha。
    /// 403 且带 Date 头时校正时钟偏移重试一次（与上游 drm 同理）。
    fn synth_edge(shared: &Arc<Shared>, sentence: &str, voice: &str, interruptible: bool, warm: &mut EdgeWarm) -> Result<Vec<f32>, String> {
        let deadline = Instant::now() + EDGE_TIMEOUT;
        let mut last_err = String::new();
        let mut socket = warm.take().and_then(|rx| {
            let until = Instant::now() + Duration::from_millis(1300);
            while Instant::now() < until && !shared.play_stop.load(Ordering::SeqCst) {
                match rx.recv_timeout(Duration::from_millis(40)) {
                    Ok((at,ws)) if at.elapsed() < Duration::from_secs(4) => return Some(ws),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    _ => break,
                }
            }
            None
        });
        for attempt in 0..2 {
            if interruptible && shared.play_stop.load(Ordering::SeqCst) { return Err("播报已停止".into()); }
            let reused = socket.is_some();
            if reused { vlog("timing edge_ready reused=true"); }
            match synth_edge_once(shared, sentence, voice, deadline, interruptible, socket.take()) {
                Ok(samples) => return Ok(samples),
                Err(e) => {
                    let retryable = reused || e.starts_with("edge-tts 403");
                    last_err = e;
                    if attempt == 0 && retryable && Instant::now() < deadline {
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err)
    }

    type EdgeSocket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;
    pub(super) type EdgeWarm = Option<mpsc::Receiver<(Instant, EdgeSocket)>>;

    fn prepare_edge() -> EdgeWarm {
        let (tx,rx)=mpsc::sync_channel(1);
        std::thread::Builder::new().name("voice-edge-connect".into()).spawn(move || {
            let t=Instant::now();
            if let Ok(socket)=connect_edge(t+EDGE_TIMEOUT) {
                vlog(&format!("timing edge_connected ms={}",t.elapsed().as_millis()));
                let _=tx.send((Instant::now(),socket));
            }
        }).ok()?;
        Some(rx)
    }

    fn connect_edge(deadline: Instant) -> Result<EdgeSocket,String> {
        use tungstenite::client::IntoClientRequest;
        let url = format!(
            "wss://{EDGE_HOST}/consumer/speech/synthesize/readaloud/edge/v1\
             ?TrustedClientToken={EDGE_TRUSTED_TOKEN}\
             &ConnectionId={}\
             &Sec-MS-GEC={}\
             &Sec-MS-GEC-Version=2-{EDGE_CHROMIUM_FULL}",
            random_hex32(),
            sec_ms_gec_now()
        );
        let mut req = url
            .into_client_request()
            .map_err(|e| format!("edge 请求构造失败：{e}"))?;
        {
            let headers = req.headers_mut();
            let ua = format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/{EDGE_CHROMIUM_MAJOR}.0.0.0 \
                 Safari/537.36 Edg/{EDGE_CHROMIUM_MAJOR}.0.0.0"
            );
            for (k, v) in [
                ("User-Agent", ua.as_str()),
                ("Origin", "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold"),
                ("Pragma", "no-cache"),
                ("Cache-Control", "no-cache"),
                ("Accept-Encoding", "gzip, deflate, br, zstd"),
                ("Accept-Language", "en-US,en;q=0.9"),
            ] {
                if let Ok(val) = tungstenite::http::HeaderValue::from_str(v) {
                    headers.insert(k, val);
                }
            }
            let muid = format!("muid={};", random_hex32().to_uppercase());
            if let Ok(val) = tungstenite::http::HeaderValue::from_str(&muid) {
                headers.insert("Cookie", val);
            }
        }
        let tcp = dial_edge(deadline)?;
        let (ws, _resp) = tungstenite::client_tls(req, tcp).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(resp)) => {
                let status = resp.status().as_u16();
                if status == 403 {
                    if let Some(date) = resp
                        .headers()
                        .get("date")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_http_date)
                    {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        EDGE_CLOCK_SKEW_SECS.store(date - now, Ordering::Relaxed);
                    }
                }
                format!("edge-tts {status} 握手被拒")
            }
            other => format!("edge-tts 握手失败：{other}"),
        })?;

        Ok(ws)
    }

    fn synth_edge_once(
        shared: &Arc<Shared>,
        sentence: &str,
        voice: &str,
        deadline: Instant,
        interruptible: bool,
        prepared: Option<EdgeSocket>,
    ) -> Result<Vec<f32>, String> {
        let mut ws=match prepared {Some(ws)=>ws, None=>connect_edge(deadline)?};
        if interruptible && shared.play_stop.load(Ordering::SeqCst) {
            return Err("edge-tts 被打断".into());
        }
        let ts = edge_timestamp();
        let config_msg = format!(
            "X-Timestamp:{ts}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n\
             {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n"
        );
        ws.send(tungstenite::Message::Text(config_msg.into()))
            .map_err(|e| format!("edge-tts 配置发送失败：{e}"))?;
        let ssml_msg = format!(
            "X-RequestId:{}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{ts}Z\r\nPath:ssml\r\n\r\n{}",
            random_hex32(),
            build_ssml(sentence, voice)
        );
        ws.send(tungstenite::Message::Text(ssml_msg.into()))
            .map_err(|e| format!("edge-tts SSML 发送失败：{e}"))?;

        let mut mp3: Vec<u8> = Vec::new();
        loop {
            if interruptible && shared.play_stop.load(Ordering::SeqCst) {
                return Err("edge-tts 被打断".into());
            }
            if Instant::now() >= deadline {
                return Err("edge-tts 合成超时".into());
            }
            match ws.read() {
                Ok(tungstenite::Message::Binary(data)) => {
                    if data.len() < 2 {
                        continue;
                    }
                    let header_len = u16::from_be_bytes([data[0], data[1]]) as usize;
                    let start = 2 + header_len;
                    if start > data.len() {
                        continue;
                    }
                    let head = String::from_utf8_lossy(&data[2..start]);
                    if head.contains("Path:audio") {
                        mp3.extend_from_slice(&data[start..]);
                    }
                }
                Ok(tungstenite::Message::Text(text)) => {
                    if text.contains("Path:turn.end") {
                        break;
                    }
                }
                Ok(tungstenite::Message::Close(_)) => break,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(format!("edge-tts 读取失败：{e}")),
            }
        }
        let _ = ws.close(None);
        if mp3.is_empty() {
            return Err("edge-tts 返回空音频".into());
        }
        decode_mp3_mono_24k(&mp3)
    }

    /// symphonia 解 mp3 -> 单声道 f32 @24k。
    fn decode_mp3_mono_24k(mp3: &[u8]) -> Result<Vec<f32>, String> {
        use symphonia::core::codecs::audio::AudioDecoderOptions;
        use symphonia::core::formats::{FormatOptions, TrackType};
        use symphonia::core::io::MediaSourceStream;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::formats::probe::Hint;

        let cursor = std::io::Cursor::new(mp3.to_vec());
        let mss = MediaSourceStream::new(Box::new(cursor), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("mp3");
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| format!("mp3 探测失败：{e}"))?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or("mp3 无音频轨")?
            .clone();
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or("mp3 编解码参数缺失")?
            .clone();
        let src_rate = params.sample_rate.unwrap_or(OUT_RATE);
        let channels = params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(1)
            .max(1);
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("mp3 解码器创建失败：{e}"))?;
        let mut interleaved: Vec<f32> = Vec::new();
        while let Some(packet) = format
            .next_packet()
            .map_err(|e| format!("mp3 读包失败：{e}"))?
        {
            match decoder.decode(&packet) {
                Ok(buf) => {
                    let start = interleaved.len();
                    interleaved.resize(start + buf.samples_interleaved(), 0.0);
                    buf.copy_to_slice_interleaved(&mut interleaved[start..]);
                }
                Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
                Err(e) => return Err(format!("mp3 解码失败：{e}")),
            }
        }
        if interleaved.is_empty() {
            return Err("mp3 解码为空".into());
        }
        let mono: Vec<f32> = interleaved
            .chunks(channels)
            .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
            .collect();
        Ok(resample_linear(&mono, src_rate, OUT_RATE))
    }

    /// Windows 系统语音（SAPI）：System.Speech 合成到临时 wav 再解析，
    /// 文本与路径走环境变量不拼进脚本（防注入）。优先中文慧慧。
    fn synth_sapi(sentence: &str) -> Result<Vec<f32>, String> {
        let wav = std::env::temp_dir().join(format!(
            "core-sapi-{}-{}.wav",
            std::process::id(),
            rand::random::<u32>()
        ));
        let script = "Add-Type -AssemblyName System.Speech; \
            $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
            $zh = $s.GetInstalledVoices() | Where-Object { $_.VoiceInfo.Culture.Name -eq 'zh-CN' } | Select-Object -First 1; \
            if ($zh) { $s.SelectVoice($zh.VoiceInfo.Name) }; \
            $s.Rate = 1; \
            $s.SetOutputToWaveFile($env:CORE_TTS_WAV); \
            $s.Speak($env:CORE_TTS_TEXT); \
            $s.Dispose()";
        use std::os::windows::process::CommandExt as _;
        let out = std::process::Command::new("powershell.exe")
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("CORE_TTS_TEXT", sentence)
            .env("CORE_TTS_WAV", &wav)
            .output()
            .map_err(|e| format!("系统语音启动失败：{e}"))?;
        let bytes = std::fs::read(&wav).unwrap_or_default();
        let _ = std::fs::remove_file(&wav);
        if bytes.is_empty() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "系统语音合成失败：{}",
                err.trim().chars().take(160).collect::<String>()
            ));
        }
        parse_wav_pcm16(&bytes)
    }

    /// 按所选顺序逐路合成，失败记日志回退下一路。
    /// 短句先查磁盘缓存（按回退顺序逐路查，任一命中即播，
    /// 不再为已缓存的回退音色白等 edge 超时）；合成成功后
    /// 按实际引擎写缓存。计时日志 timing synth_* 供复测拆段。
    /// interruptible：播报生产者传 true（barge-in 可打断 edge
    /// 读取）；预热传 false——play_stop 初值 true 且只在播报流
    /// 开始时清，预热若查它 edge 必被误判打断（真机实测）。
    pub fn synth_sentence(
        shared: &Arc<Shared>,
        models: &mut Option<Arc<Models>>,
        sentence: &str,
        sel: &TtsSelection,
        interruptible: bool,
        warm: &mut EdgeWarm,
    ) -> Result<Vec<f32>, String> {
        let t0 = Instant::now();
        let chars = sentence.chars().count();
        let cacheable = tts_cacheable(sentence);
        if cacheable {
            let dir = tts_cache_dir();
            for engine in sel.fallback_order() {
                if let Some(samples) = tts_cache_load_in(&dir, engine, sel, sentence) {
                    vlog(&format!(
                        "timing synth_cache_hit engine={engine} chars={chars} ms={}",
                        t0.elapsed().as_millis()
                    ));
                    return Ok(samples);
                }
            }
        }
        vlog(&format!(
            "timing synth_start engine_pref={} chars={chars} cacheable={cacheable}",
            sel.engine
        ));
        let mut last_err = String::new();
        for engine in sel.fallback_order() {
            if interruptible && shared.play_stop.load(Ordering::SeqCst) {return Err("播报已停止".into());}
            let result = match engine {
                "edge" => synth_edge(shared, sentence, &sel.voice, interruptible, warm),
                "matcha" => {
                    // 懒加载：只有真正走到离线路才加载全部模型，
                    // edge/系统语音试听不再先等约 9 秒模型加载。
                    if models.is_none() {
                        match load_models(shared) {
                            Ok(m) => *models = Some(m),
                            Err(e) => {
                                vlog(&format!("voice models unavailable: {e}"));
                            }
                        }
                    }
                    match models.as_deref() {
                        Some(m) => synth_matcha(&shared.model_dir, m, sentence, sel.offline_pitch()),
                        None => Err("离线模型未加载".into()),
                    }
                }
                _ => synth_sapi(sentence),
            };
            match result {
                Ok(samples) => {
                    if cacheable {
                        tts_cache_store_in(&tts_cache_dir(), engine, sel, sentence, &samples);
                    }
                    vlog(&format!(
                        "tts {engine} ok voice={} offline={} chars={} dur={:.1}s synth_ms={}",
                        sel.voice,
                        sel.offline,
                        chars,
                        samples.len() as f32 / OUT_RATE as f32,
                        t0.elapsed().as_millis()
                    ));
                    return Ok(samples);
                }
                Err(e) => {
                    vlog(&format!(
                        "tts {engine} fail {e} -> fallback ms={}",
                        t0.elapsed().as_millis()
                    ));
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    // ------------------------------------------------------------ 播放

    pub fn speak(shared: &Arc<Shared>, text: &str, sel: &TtsSelection) -> bool {
        let sentences = split_sentences(&clean_for_tts(text), 60);
        vlog(&format!(
            "speak sentences={} engine={} text={:?}",
            sentences.len(),
            sel.engine,
            text.chars().take(120).collect::<String>()
        ));
        if sentences.is_empty() {
            return true;
        }
        let (tx, rx) = mpsc::channel::<String>();
        for sentence in sentences {
            let _ = tx.send(sentence);
        }
        drop(tx);
        speak_stream(shared, rx, sel)
    }

    /// 单流播报：句子陆续到达，生产者线程预合成（容量 2）与
    /// 播放并行——垫话播放时正文已在合成，句间不再有合成空档。
    /// speaking 状态等第一句到达才置（思考期不冒充说话，
    /// 也不误武装 barge-in）；barge-in 置 play_stop 后整队作废。
    pub fn speak_stream(
        shared: &Arc<Shared>,
        sentence_rx: mpsc::Receiver<String>,
        sel: &TtsSelection,
    ) -> bool {
        // 串行化播报流：上一流没播完/没被打断前，下一流排队
        let _speak_guard = shared.speak_lock.lock().unwrap();
        if super::super::stopped() { return false; }
        let t0 = Instant::now();
        let gen = shared.speak_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // 不预加载模型：edge/系统语音不依赖本机模型，离线路在
        // synth_sentence 里懒加载。
        let models = shared.models.try_lock().ok().and_then(|m| m.clone());
        shared.last_spoken.lock().unwrap().clear();
        // 不清 last_spoken_at：上一流刚播完的回声窗口要延续到
        // 本流第一句入队，否则流间隙回声碎片能开新轮。
        shared.play_stop.store(false, Ordering::SeqCst);
        shared.barge_armed.store(false, Ordering::SeqCst);

        if super::super::stopped() { return false; }
        *shared.playback_task.lock().unwrap() = super::super::current_stop_flag();
        let result = speak_stream_inner(shared, models, sentence_rx, sel, gen, t0);
        shared.playback_task.lock().unwrap().take();

        shared.speaking.store(false, Ordering::SeqCst);
        shared.barge_armed.store(false, Ordering::SeqCst);
        shared.play_buf.lock().unwrap().clear();
        if shared.active.load(Ordering::SeqCst) {
            // The listener owns segmentation. Resetting VAD here loses an
            // in-progress user interruption; ReplyOrigin filters playback echo.
            (shared.callbacks.on_state)("listening");
        }
        // 回声窗口从播完起算：尾音/混响被麦收回多在播完后几秒
        if !shared.last_spoken.lock().unwrap().is_empty() {
            *shared.last_spoken_at.lock().unwrap() = Some(Instant::now());
        }
        vlog(&format!(
            "timing speak_stream_done ok={result} ms={}",
            t0.elapsed().as_millis()
        ));
        result
    }

    fn stream_alive(shared: &Arc<Shared>, gen: u64) -> bool {
        !shared.play_stop.load(Ordering::SeqCst)
            && shared.speak_gen.load(Ordering::SeqCst) == gen
    }

    fn speak_stream_inner(
        shared: &Arc<Shared>,
        models: Option<Arc<Models>>,
        sentence_rx: mpsc::Receiver<String>,
        sel: &TtsSelection,
        gen: u64,
        t0: Instant,
    ) -> bool {
        let mut warm = if sel.engine == "edge" && shared.active.load(Ordering::Acquire) {
            prepare_edge()
        } else { None };
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            (shared.callbacks.on_error)("扬声器打不开（无默认输出设备）".into());
            return false;
        };
        let default_cfg = match device.default_output_config() {
            Ok(c) => c,
            Err(e) => {
                (shared.callbacks.on_error)(format!("扬声器配置读取失败：{e}"));
                return false;
            }
        };
        let channels = default_cfg.channels().max(1);
        // 优先 24k 直开（WASAPI 共享模式引擎重采样）；开不了退设备
        // 原生率，合成样本入队前重采样对齐。
        let (stream, out_rate) = {
            let shared_cb = shared.clone();
            let make = |rate: u32| {
                let shared_cb = shared_cb.clone();
                device.build_output_stream::<f32, _, _>(
                    cpal::StreamConfig {
                        channels,
                        sample_rate: rate,
                        buffer_size: cpal::BufferSize::Fixed(1024),
                    },
                    move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                        let frames = data.len() / channels as usize;
                        let mut taken: Vec<f32> = Vec::with_capacity(frames);
                        {
                            let mut buf = shared_cb.play_buf.lock().unwrap();
                            for _ in 0..frames {
                                taken.push(buf.pop_front().unwrap_or(0.0));
                            }
                        }
                        for (f, s) in taken.iter().enumerate() {
                            for ch in 0..channels as usize {
                                data[f * channels as usize + ch] = *s;
                            }
                        }
                        let level = rms(&taken);
                        if level > 0.0 {
                            (shared_cb.callbacks.on_level)((level * 3.0).min(1.0));
                        }
                    },
                    |err| vlog(&format!("speaker stream error {err}")),
                    None,
                )
            };
            match make(OUT_RATE) {
                Ok(s) => (s, OUT_RATE),
                Err(_) => match make(default_cfg.sample_rate()) {
                    Ok(s) => (s, default_cfg.sample_rate()),
                    Err(e) => {
                        (shared.callbacks.on_error)(format!("扬声器打不开：{e}"));
                        return false;
                    }
                },
            }
        };
        if let Err(e) = stream.play() {
            (shared.callbacks.on_error)(format!("扬声器启动失败：{e}"));
            return false;
        }
        // 生产者线程：收句→清洗分句→合成→入队（容量 2 预取）。
        // 当前句播放期间下一句已在合成，消除句间空档。
        let (tx, rx) = mpsc::sync_channel::<Option<(String, Vec<f32>)>>(2);
        {
            let shared = shared.clone();
            let mut models = models.clone();
            let sel = sel.clone();
            std::thread::Builder::new()
                .name("voice-tts".into())
                .spawn(move || {
                    let mut first = true;
                    'outer: loop {
                        if !stream_alive(&shared, gen) {
                            break;
                        }
                        let chunk = match sentence_rx.recv_timeout(Duration::from_millis(200)) {
                            Ok(c) => c,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        };
                        for sentence in split_sentences(&clean_for_tts(&chunk), 60) {
                            if !stream_alive(&shared, gen) {
                                break 'outer;
                            }
                            if first {
                                first = false;
                                vlog(&format!(
                                    "timing first_sentence_synth ms_since_stream={}",
                                    t0.elapsed().as_millis()
                                ));
                            }
                            let samples = match synth_sentence(&shared, &mut models, &sentence, &sel, true, &mut warm) {
                                Ok(s) => s,
                                Err(e) => {
                                    vlog(&format!("tts synth error {e}"));
                                    Vec::new()
                                }
                            };
                            let samples = resample_linear(&samples, OUT_RATE, out_rate);
                            loop {
                                if !stream_alive(&shared, gen) {
                                    break 'outer;
                                }
                                match tx.try_send(Some((sentence.to_string(), samples.clone()))) {
                                    Ok(()) => break,
                                    Err(mpsc::TrySendError::Full(_)) => {
                                        std::thread::sleep(Duration::from_millis(100));
                                    }
                                    Err(mpsc::TrySendError::Disconnected(_)) => return,
                                }
                            }
                        }
                    }
                    let _ = tx.send(None);
                })
                .ok();
        }
        let mut play_started = false;
        while stream_alive(shared, gen) {
            // A live producer can wait for a tool for minutes after the acknowledgement.
            if play_started && shared.play_buf.lock().unwrap().is_empty() {
                play_started = false;
                *shared.last_spoken_at.lock().unwrap() = Some(Instant::now());
                shared.barge_armed.store(false, Ordering::SeqCst);
                shared.speaking.store(false, Ordering::SeqCst);
                if shared.active.load(Ordering::SeqCst) {
                    (shared.callbacks.on_state)("listening");
                }
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Some((sentence, samples))) => {
                    if samples.is_empty() || !stream_alive(shared, gen) { continue; }
                    shared.last_spoken.lock().unwrap().push_str(&sentence);
                    *shared.last_spoken_at.lock().unwrap() = Some(Instant::now());
                    if !play_started {
                        play_started = true;
                        shared.speaking.store(true, Ordering::SeqCst);
                        shared.thinking.store(false, Ordering::SeqCst);
                        (shared.callbacks.on_state)("speaking");
                        vlog(&format!(
                            "timing play_start ms_since_stream={}",
                            t0.elapsed().as_millis()
                        ));
                        // 开播 0.3 秒后武装打断，兼顾回声与响应速度
                        let shared_arm = shared.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(300));
                            if shared_arm.speaking.load(Ordering::SeqCst)
                                && shared_arm.speak_gen.load(Ordering::SeqCst) == gen
                            {
                                shared_arm.barge_armed.store(true, Ordering::SeqCst);
                            }
                        });
                    }
                    let mut buf = shared.play_buf.lock().unwrap();
                    if !stream_alive(shared, gen) { return false; }
                    buf.extend(samples);
                    drop(buf);
                    // 等缓冲降到 0.4 秒以下再取下一句，防堆太多打断不干净；
                    // 等待期间生产者继续预合成后续句。
                    while stream_alive(shared, gen) {
                        let remain =
                            shared.play_buf.lock().unwrap().len() as f32 / out_rate as f32;
                        if remain < 0.4 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Ok(None) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while stream_alive(shared, gen) {
            if shared.play_buf.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(stream);
        stream_alive(shared, gen)
    }
}

// ---------------------------------------------------------------- 单测

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_and_split() {
        assert_eq!(
            clean_for_tts("# 标题\n- 第一 **重点**\n1. 看 `code` 和 [链接](https://x.y)"),
            "标题 第一 重点 看 code 和 链接"
        );
        assert_eq!(clean_for_tts("前```rust\nlet a=1;\n```后"), "前。后");
        assert_eq!(clean_for_tts(""), "");
        assert_eq!(
            split_sentences("你好。今天天气不错！走吗？", 60),
            vec!["你好。", "今天天气不错！", "走吗？"]
        );
        // 超长句在逗号处切，每段 <=60 字
        let long = format!("{}，{}", "甲".repeat(50), "乙".repeat(50));
        let parts = split_sentences(&long, 60);
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.chars().count() <= 60));
        assert!(parts[0].ends_with('，'));
        // 无逗号超长句硬切
        let parts = split_sentences(&"丙".repeat(130), 60);
        assert_eq!(
            parts.iter().map(|p| p.chars().count()).collect::<Vec<_>>(),
            vec![60, 60, 10]
        );
    }

    #[test]
    fn gain_and_barge() {
        // 极低电平快速攻击、上限 x256
        assert_eq!(adaptive_gain(1.0, 0.0001, false), 4.0);
        assert!(adaptive_gain(200.0, 0.00003, false) <= 256.0);
        // 静默缓慢回落但不低于 1
        assert!(adaptive_gain(10.0, 0.0, false) < 10.0);
        assert_eq!(adaptive_gain(1.0, 0.0, false), 1.0);
        // 播放期不调整；正常电平增益回落向 1
        assert_eq!(adaptive_gain(50.0, 0.1, true), 50.0);
        assert!(adaptive_gain(50.0, 0.1, false) < 50.0);
        // 正常电平人声 + 静默攒出的高增益：半秒内降到个位，不再长期削波
        let mut g = 232.0f32;
        for _ in 0..16 {
            g = adaptive_gain(g, 0.15, false);
        }
        assert!(g < 20.0, "gain still {g}");
        // 限幅：高增益喂大电平帧，峰值不超 0.95 且波形比例保留
        let feed = feed_frame(&[0.3, -0.15, 0.06], 232.0);
        assert!(peak(&feed) <= 0.95 + 1e-6);
        assert!((feed[1] / feed[0] + 0.5).abs() < 1e-6);
        // 小电平帧仍吃满增益
        let quiet = feed_frame(&[0.0001, -0.00005], 100.0);
        assert!((quiet[0] - 0.01).abs() < 1e-6);

        let mut b = BargeDetector::default();
        // 未武装不打断
        for _ in 0..20 {
            assert!(!b.update(true, false, true, 0.05));
        }
        // 自家播报回声电平（实测 rms 0.003~0.005）永不打断，
        // 只抬基线——旧门限 0.0006 在此误触发整队作废
        for _ in 0..200 {
            assert!(!b.update(true, true, true, 0.005));
        }
        // 持续真人声 6 帧（约 0.2 秒）打断；中等电平 0.03 也能打断
        let mut fired = false;
        for _ in 0..6 {
            fired = b.update(true, true, true, 0.1);
        }
        assert!(fired);
        let mut b2 = BargeDetector::default();
        for _ in 0..50 {
            assert!(!b2.update(true, true, true, 0.005));
        }
        let mut fired2 = false;
        for _ in 0..6 {
            fired2 = b2.update(true, true, true, 0.03);
        }
        assert!(fired2);
    }

    #[test]
    fn resample_and_frames() {
        let s: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let out = resample_linear(&s, 48_000, 16_000);
        assert_eq!(out.len(), 160);
        assert_eq!(resample_linear(&s, 16_000, 16_000), s);
        assert!(resample_linear(&[], 48_000, 16_000).is_empty());

        // 48k 流式进、512@16k 帧出：48000 样本（1 秒）应出 31 帧
        let mut r = FrameResampler::new(48_000);
        r.push(&vec![0.5; 48_000]);
        let mut frames = 0;
        while let Some(f) = r.next_frame() {
            assert_eq!(f.len(), FRAME);
            assert!(f.iter().all(|v| (*v - 0.5).abs() < 1e-6));
            frames += 1;
        }
        assert_eq!(frames, 31);
        // 16k 直通
        let mut r = FrameResampler::new(16_000);
        r.push(&vec![0.25; 512]);
        assert!(r.next_frame().is_none()); // 需多 1 个样本做插值端点
        r.push(&[0.25]);
        assert_eq!(r.next_frame().unwrap().len(), FRAME);
    }

    #[test]
    fn channels_and_mic_score() {
        // 双声道第二路更强
        let inter = vec![0.01, 0.5, -0.01, -0.5, 0.01, 0.5];
        assert_eq!(strongest_channel(&inter, 2), vec![0.5, -0.5, 0.5]);
        assert_eq!(strongest_channel(&inter, 1), inter);
        assert_eq!(mic_score("麦克风阵列 (Realtek)"), Some(15));
        assert_eq!(mic_score("麦克风 (USB)"), Some(5));
        assert_eq!(mic_score("虚拟麦克风"), None);
        assert_eq!(mic_score("立体声混音"), None);
        assert_eq!(mic_score("耳机 Hands-Free"), None);
        assert_eq!(mic_score("线路输入"), Some(0));
    }

    #[test]
    fn transcript_cleanup() {
        assert_eq!(
            strip_sensevoice_tags("<|zh|><|NEUTRAL|>你好世界<|Speech|>"),
            "你好世界"
        );
        assert_eq!(strip_sensevoice_tags("没有标签"), "没有标签");
        assert!(is_self_echo("今天天气不错", "嗯，今天天气不错，适合出门。"));
        assert!(!is_self_echo("明天呢", "今天天气不错"));
        // 2026-12-17 自听循环修复：短回声也判（旧 ≥4 字门槛全漏）
        assert!(is_self_echo("你好", "你好呀你好呀"));
        assert!(is_self_echo("好", "好。"));
        assert!(is_self_echo("马上", ""));
        assert!(is_self_echo("稍等", "稍等。"));
        assert!(is_self_echo("我看看。", ""));
        assert!(is_self_echo("让我想想", ""));
        assert!(is_self_echo("想想", "")); // 垫话片段
        assert!(!is_self_echo("打开微信", "好，打开QQ音乐播放。"));
        assert!(!is_self_echo("播放一首歌", ""));
        let n = normalize_for_asr(&[0.1, -0.05]);
        assert!((peak(&n) - 0.7).abs() < 1e-6);
        assert_eq!(normalize_for_asr(&[0.9]), vec![0.9]);
    }

    #[test]
    fn echo_fragments_never_dispatch() {
        // 2026-12-17 实证日志碎片原话：一条都不许开新轮
        for frag in ["啊", "嗯", "谁是你", "是", "谢谢", "好", "这个",
                     "这是你", "。", "不", "马上", "稍等", "我看看", ""] {
            assert!(is_fragment_or_blacklisted(frag), "{frag:?}");
            assert!(!is_meaningful_utterance(frag, true), "{frag:?}");
            assert!(!is_meaningful_utterance(frag, false), "{frag:?}");
        }
        // 回声窗口内 ≤3 字非白名单按碎片丢；窗口外短答复放行
        assert!(!is_meaningful_utterance("微信", true));
        assert!(is_meaningful_utterance("微信", false));
        // 回声窗口内只有停播类放行；短答复/问句按回声碎片丢
        for ok in ["停止", "暂停", "别说了"] {
            assert!(is_meaningful_utterance(ok, true), "{ok:?}");
        }
        for frag in ["没有", "对", "可以", "继续", "几点", "为什么", "不要"] {
            assert!(!is_meaningful_utterance(frag, true), "{frag:?}");
            assert!(is_meaningful_utterance(frag, false), "{frag:?}");
        }
        // 播放期派发闸：11:33 实证碎片无打断确认不派发
        for frag in ["两个人都行。", "没有。", "打开微信"] {
            assert!(!playback_dispatch_allowed(true, false, frag), "{frag:?}");
            assert!(playback_dispatch_allowed(true, true, frag), "{frag:?}");
            assert!(playback_dispatch_allowed(false, false, frag), "{frag:?}");
        }
        assert!(playback_dispatch_allowed(true, false, "停下"));
        // 正常指令不受影响
        for ok in ["打开微信", "播放一首歌", "打开QQ音乐播放",
                   "DeepSeek Harness必要的插件都有哪些"] {
            assert!(is_meaningful_utterance(ok, true), "{ok:?}");
            assert!(!is_fragment_or_blacklisted(ok), "{ok:?}");
        }
    }

    #[test]
    fn followups_after_ack_are_not_echo() {
        let mut gap = ReplyOrigin::default();
        gap.begin(false, Some(Duration::from_millis(850)));
        for q in ["打开了吗？","做到哪一步了？","你好。"] {
            assert!(gap.accepts(q,q,"好。",true));
            assert!(task_check(&normalize_transcript_key(q)));
        }
        assert!(!gap.accepts("我看看。","我看看。","我看看。",true));
        let mut playing = ReplyOrigin::default();
        playing.begin(true,None);
        assert!(!playing.accepts("你好","你好","你好。",true));
    }

    #[test]
    fn short_replies_require_quiet_onset_or_confirmed_interruption() {
        let mut tail = ReplyOrigin::default();
        tail.begin(false, Some(Duration::from_millis(100)));
        let mut quiet = ReplyOrigin::default();
        quiet.begin(false, Some(Duration::from_millis(650)));
        let mut playing = ReplyOrigin::default();
        playing.begin(true, None);
        let confirmed = ReplyOrigin { confirmed: true, ..playing };
        for word in ["好", "对", "可以", "继续", "微信", "不对", "换一个", "等一下"] {
            let spoken = format!("好的，等一下，{}。", word);
            assert!(!tail.accepts(word, word, &spoken, true), "{word}");
            assert!(!playing.accepts(word, word, &spoken, true), "{word}");
            assert!(quiet.accepts(word, word, &spoken, true), "{word}");
            assert!(confirmed.accepts(word, word, &spoken, true), "{word}");
        }
        for echo in ["嗯", "啊", "我看看", "稍等", "让我想想", "谢谢", "马上", "。"] {
            assert!(!quiet.accepts(echo, echo, "", true), "{echo}");
            assert!(!confirmed.accepts(echo, echo, "", true), "{echo}");
        }
        assert!(playing.accepts("停止", "停止", "正在查询", true));
        assert!(!playing.accepts("打开微信", "打开微信", "", true));
        assert!(!quiet.accepts("打开微信", "打开微信", "打开微信", true));
        assert!(quiet.accepts("打开微信", "打开微信", "打开微信", false));
    }

    #[test]
    fn audio_queue_preserves_startup_frames() {
        let mut audio = FrameResampler::new(16_000);
        let mut stereo = vec![0.0; 2*FRAME];
        for pair in stereo.chunks_exact_mut(2) { pair[1]=0.25; }
        for _ in 0..4 { audio.push(&strongest_channel(&stereo,2)); }
        for _ in 0..3 {
            let frame=audio.next_frame().unwrap();
            assert!(frame.iter().all(|v| (*v-0.25).abs()<0.001));
        }
    }

    #[test]
    fn hotwords_fix_tech_names() {
        assert_eq!(apply_hotwords("帮我打开chaGPT。"),"帮我打开ChatGPT。");
        assert_eq!(apply_hotwords("打开tuneflow"),"打开ToonFlow");
        assert_eq!(apply_hotwords("介绍TuneFlow"),"介绍TuneFlow");
        assert_eq!(apply_hotwords("我现在开展什么软件？"),"我现在开着什么软件？");
        assert_eq!(apply_hotwords("开展软件开发工作"),"开展软件开发工作");
        // 2026-12-17 实证转写错法原话
        assert_eq!(
            apply_hotwords("deept hunts必要的插件都有哪些"),
            "DeepSeek Harness必要的插件都有哪些"
        );
        assert_eq!(
            apply_hotwords("deept honor必要的插件"),
            "DeepSeek Harness必要的插件"
        );
        assert_eq!(
            apply_hotwords("deep sick harness必要的插件"),
            "DeepSeek Harness必要的插件"
        );
        assert_eq!(apply_hotwords("用codex和work buddy"), "用Codex和WorkBuddy");
        assert_eq!(apply_hotwords("打开qq 音乐"), "打开QQ音乐");
        assert_eq!(apply_hotwords("今天天气怎么样"), "今天天气怎么样");
    }

    #[test]
    fn ssml_and_dates() {
        let ssml = build_ssml("你好<世界>&\"引号\"", "zh-CN-YunxiNeural");
        assert!(ssml.contains("zh-CN-YunxiNeural"));
        assert!(ssml.contains("rate='+6%'"));
        assert!(ssml.contains("你好&lt;世界&gt;&amp;&quot;引号&quot;"));
        assert_eq!(strip_incompatible_chars("a\u{1}b\u{b}c"), "abc");
        // 2026-12-16 00:20:00 UTC = ?
        assert_eq!(
            parse_http_date("Wed, 16 Dec 2026 00:20:00 GMT"),
            Some(1_797_380_400)
        );
        assert_eq!(parse_http_date("garbage"), None);
    }

    #[test]
    fn sec_ms_gec_v2_format_and_bucket() {
        let t1 = sec_ms_gec_v2(1_733_500_000);
        // 同一 5 分钟桶内令牌不变（该时刻距桶边界 >99 秒时成立，
        // 与上游测试同取值）
        let t2 = sec_ms_gec_v2(1_733_500_099);
        assert_eq!(t1, t2);
        let parts: Vec<&str> = t1.split('-').collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].len(), 16);
        assert_eq!(parts[1].len(), 64);
        assert!(parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())));
        // 跨桶必变
        assert_ne!(sec_ms_gec_v2(1_733_500_000), sec_ms_gec_v2(1_733_500_000 + 600));
    }

    #[test]
    fn tts_selection_and_wav() {
        let d = TtsSelection::default();
        assert_eq!(d.engine, "edge");
        assert_eq!(d.fallback_order(), ["edge", "matcha", "sapi"]);
        assert_eq!(
            TtsSelection::from_strs("matcha", "bad", "deep").fallback_order(),
            ["matcha", "sapi", "edge"]
        );
        assert_eq!(
            TtsSelection::from_strs("sapi", "zh-CN-YunxiNeural", "bright").voice,
            "zh-CN-YunxiNeural"
        );
        assert_eq!(TtsSelection::from_strs("x", "y", "z"), d);
        assert!(TtsSelection::from_strs("matcha", "", "deep").offline_pitch() < 1.0);
        // 构造 PCM16 wav（22050 单声道 2205 样本）解析应重采样到 24k
        let mut wav = Vec::new();
        let data_len = 2205u32 * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&22050u32.to_le_bytes());
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for _ in 0..2205 {
            wav.extend_from_slice(&16384i16.to_le_bytes());
        }
        let samples = parse_wav_pcm16(&wav).unwrap();
        assert!((samples.len() as i32 - 2400).abs() <= 2);
        assert!((samples[100] - 0.5).abs() < 0.01);
        assert!(parse_wav_pcm16(b"nope").is_err());
    }

    #[test]
    fn tts_cache_key_and_roundtrip() {
        let sel = TtsSelection::default();
        // 垫话/应答都在缓存长度内，长句不缓存
        assert!(FILLERS.iter().all(|f| tts_cacheable(f)));
        assert!(ACKS.iter().all(|a| tts_cacheable(a)));
        // 用户定：垫话/应答不再出现只「嗯」的应答，垫话不以嗯开头
        assert!(!ACKS.contains(&"嗯。"));
        assert!(FILLERS.iter().all(|f| !f.starts_with('嗯')));
        assert!(tts_cacheable(&"甲".repeat(30)));
        assert!(!tts_cacheable(&"甲".repeat(31)));
        assert!(!tts_cacheable("  "));
        // 键随 engine/voice/offline/text 任一变化而变化
        let k = tts_cache_key("edge", &sel, "嗯。");
        assert_ne!(k, tts_cache_key("matcha", &sel, "嗯。"));
        assert_ne!(k, tts_cache_key("edge", &sel, "嗯，让我想想。"));
        let sel2 = TtsSelection::from_strs("edge", "zh-CN-YunxiNeural", "deep");
        assert_ne!(k, tts_cache_key("edge", &sel2, "嗯。"));
        // PCM 往返（i16 量化误差内）
        let dir = std::env::temp_dir().join(format!("core-tts-cache-test-{}", std::process::id()));
        let samples = vec![0.0f32, 0.5, -0.5, 0.25, -1.0];
        assert!(tts_cache_load_in(&dir, "edge", &sel, "嗯。").is_none());
        tts_cache_store_in(&dir, "edge", &sel, "嗯。", &samples);
        let loaded = tts_cache_load_in(&dir, "edge", &sel, "嗯。").unwrap();
        assert_eq!(loaded.len(), samples.len());
        for (a, b) in loaded.iter().zip(&samples) {
            assert!((a - b).abs() < 0.001, "{a} vs {b}");
        }
        // 不同引擎不串缓存
        assert!(tts_cache_load_in(&dir, "sapi", &sel, "嗯。").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_degrades_without_models() {
        let engine = VoiceEngine::new(
            PathBuf::from("/nonexistent-voice-models"),
            VoiceCallbacks::default(),
        );
        assert!(!engine.models_ready());
        assert_eq!(engine.start().unwrap_err(), "本机语音模型还没下载完");
        assert!(!engine.is_active());
        engine.stop();
        engine.stop_speaking();
    }
}
