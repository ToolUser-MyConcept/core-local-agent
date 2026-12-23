//! 眼睛+手：原生 Gemini Computer Use 接管（Interactions API）。
//! `code/agent/computer.py` 的 Rust 等价迁移（Python 退役阶段）。
//!
//! 流程：截图 -> 模型回结构化动作 -> 本机执行 -> 再截图，直到模型只回文字。
//! 接管期间屏幕四周呼吸式光晕边框 + 英文提示（鼠标穿透、不抢焦点）；
//! 用户真实输入（非注入）会让管家进入绿色等待；连续 5 秒无人占用
//! 后自动继续。绿色等待中用户停顿后再次动鼠标/键盘，或持续使用
//! 累计超过 2 秒，则退出接管并询问是否继续（2026-12-16 用户定，
//! 防绿灯死等）。Esc 急停。权限随三档：chat 无此工具；approve 任务开始批一次、
//! 全程不逐步弹（2026-12-16 用户定）；full 直接执行。发送/删除/
//! 支付等敏感动作任何档位单独审批。
//! 模型 safety_decision=require_confirmation 时任何档位都问用户，
//! blocked 时直接停下。
//!
//! 与 Python 版的等价/差异（接线时注意）：
//! - 截图不再走 PowerShell（exec.rs 的 handle_screenshot 是 Gate 路由，
//!   且每步起一个 powershell.exe 慢）：本文件内直接 GDI BitBlt 抓虚拟屏、
//!   双线性缩到 ≤1280 宽、自带 PNG 编码（过滤+DEFLATE），字节上限
//!   2.5MB 超限按 0.75 倍逐级缩小，与 Python/exec.rs 同口径。
//! - 输入不再绕 Gate 路由（exec.rs handle_input 每步只过聊天档工具门）：
//!   本文件内直接 SendInput，坐标走虚拟屏归一化（exec.rs 同算法，
//!   多屏比 Python 的主屏 0-65535 直映射更准；单屏等价）。审批语义
//!   由本文件按三档执行（approve 任务级批一次、敏感动作单独问、
//!   full 只问敏感动作、chat 拒绝），
//!   接线方不要再叠一层每步 Gate 审批，否则双重弹窗。
//! - 提示层不再用 tkinter：Win32 分层窗口（颜色键透明）+ GDI 绘制，
//!   50ms 定时器呼吸明暗，截图瞬间隐藏 120ms，与 Python 同行为。
//! - 代理/预算复用脑子层：llm::http_request（统一代理解析）、
//!   llm::classify_429、store::budget_check_and_record /
//!   budget_set_cooldown（purpose="user"，与 Python budget 同口径）。
//!   审计写同一 ~/.wbagent/audit.log（audit::AuditLog，写前脱敏）。
//! - cfg 为配置 JSON 对象（Value::Object），字段与 llm.rs 一致：
//!   api_key / model / base_url / permission_mode / computer_max_steps，
//!   预算字段 llm_budget_* 透传给 store。key 只进请求头，永不回显/入日志。
//! - approve 回调收到单个字符串：第一行是标题、其余是详情
//!   （Python 的 approve(title, detail) 两参在此合并）。传 None 表示
//!   没有确认界面：需要确认时按 Python 语义停下/拒绝，不擅自执行。
//! - computer_max_steps 硬上限 30（配置给更大也截到 30，防打转烧额度；
//!   Python 版只用配置值、无硬顶，此为有意收紧）。
//! - 测试钩子与 llm.rs 一致：仅 CORE_BRAIN_TEST_MODE=1 时允许
//!   CORE_BRAIN_API_KEY_OVERRIDE / CORE_BRAIN_BASE_URL_OVERRIDE 覆盖，
//!   另加 CORE_COMPUTER_INTERACTIONS_URL 覆盖 Interactions 端点，
//!   供 mock 验收不烧真额度；日常运行不设即无此路径。
//!
//! 接线（本文件不改其他文件，由父级完成）：core/mod.rs 加
//! `pub mod computer;`，brain 的 computer_fn 改为直接调用本文件的
//! look_at_screen / take_over，approve 闭包接 Gate 审批弹窗。

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::audit::AuditLog;
use super::brain::{llm, store};
use super::freefall::{
    format_uia_for_prompt, frame_diff_ratio, gray_thumb, parse_uia_json,
    resolve_element, LineBuffer, SettleTracker, StreamAction, TakeoverMode, UiaElement,
};
use super::policy;

const INTERACTIONS_URL: &str = "https://generativelanguage.googleapis.com/v1/interactions";
const SHOT_WIDTH: u32 = 1280;
const MIN_SHOT_WIDTH: u32 = 320;
const MAX_SHOT_WIDTH: u32 = 1280;
const MAX_SHOT_BYTES: usize = 2_500_000;
const IDLE_RESUME_MS: u64 = 5_000;
/// 绿色等待中持续使用鼠标/键盘累计超过此时长，判定用户接管回去，退出。
const GREEN_EXIT_ACTIVE_MS: u64 = 2_000;
/// 绿色等待中停顿达到此时长后再次输入，判定“再次动用”，退出。
/// 小于此值的间隔视为同一次连续操作（鼠标移动事件本身很密集）。
const GREEN_REINPUT_GAP_MS: u64 = 700;
/// 累计活跃时长时单次间隔最多计入量，防稀疏点击把停顿算成使用。
const GREEN_ACTIVE_GAP_CAP_MS: u64 = 250;
const USER_INTERRUPTED_MARKER: &str = "__core_user_interrupted__";
const ESC_ABORTED_MARKER: &str = "__core_esc_aborted__";
const USER_INTERRUPTED_MESSAGE: &str =
    "接管已被你打断，已退出接管模式。任务还没有完成，需要继续进行任务吗？";
const DEFAULT_MAX_STEPS: i64 = 30;
const HARD_MAX_STEPS: i64 = 30;
const DEFAULT_MODEL: &str = "gemini-3.5-flash-lite";

// ------------------------------------------------------------------ 配置
fn cfg_map(cfg: &Value) -> Map<String, Value> {
    cfg.as_object().cloned().unwrap_or_default()
}

fn cfg_str<'a>(cfg: &'a Map<String, Value>, key: &str) -> &'a str {
    cfg.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn cfg_i64(cfg: &Map<String, Value>, key: &str, default: i64) -> i64 {
    match cfg.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|v| v.min(i64::MAX as u64) as i64))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(default),
        _ => default,
    }
}

fn permission_mode(cfg: &Map<String, Value>) -> &str {
    let m = cfg_str(cfg, "permission_mode");
    if m.is_empty() {
        "approve"
    } else {
        m
    }
}

fn model_name(cfg: &Map<String, Value>) -> String {
    let m = cfg_str(cfg, "model");
    if m.is_empty() {
        DEFAULT_MODEL.into()
    } else {
        m.into()
    }
}

fn max_steps(cfg: &Map<String, Value>) -> usize {
    cfg_i64(cfg, "computer_max_steps", DEFAULT_MAX_STEPS).clamp(1, HARD_MAX_STEPS) as usize
}

fn test_mode() -> bool {
    std::env::var("CORE_BRAIN_TEST_MODE").as_deref() == Ok("1")
}

fn api_key(cfg: &Map<String, Value>) -> String {
    if test_mode() {
        if let Ok(k) = std::env::var("CORE_BRAIN_API_KEY_OVERRIDE") {
            return k;
        }
    }
    cfg_str(cfg, "api_key").to_string()
}

fn base_url(cfg: &Map<String, Value>) -> String {
    let raw = if test_mode() {
        std::env::var("CORE_BRAIN_BASE_URL_OVERRIDE")
            .unwrap_or_else(|_| cfg_str(cfg, "base_url").to_string())
    } else {
        cfg_str(cfg, "base_url").to_string()
    };
    raw.trim_end_matches('/').to_string()
}

// Only the native Google provider can use the Interactions transport.
// Refuse incompatible configurations before any approval or screenshot.
pub fn takeover_available(cfg: &Map<String,Value>) -> bool {
    let base = base_url(cfg).to_ascii_lowercase();
    (base == "https://generativelanguage.googleapis.com"
        || base.starts_with("https://generativelanguage.googleapis.com/"))
        && model_name(cfg).to_ascii_lowercase().starts_with("gemini-")
        && !api_key(cfg).trim().is_empty()
        && interactions_url() == INTERACTIONS_URL
}

fn interactions_url() -> String {
    if test_mode() {
        if let Ok(u) = std::env::var("CORE_COMPUTER_INTERACTIONS_URL") {
            if !u.trim().is_empty() {
                return u;
            }
        }
    }
    INTERACTIONS_URL.into()
}

fn home_dir() -> std::path::PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
}

/// 预算/审计只需要 ~/.wbagent；Paths 的 repo_root 与此无关，
/// 以 home 占位（budget_* 只用 agent_dir）。
fn budget_paths() -> store::Paths {
    let home = home_dir();
    store::Paths::new(home.clone(), home)
}

fn audit(action: &str, detail: &str, mode: &str, decision: &str, result: &str) {
    let log = AuditLog::new(home_dir().join(".wbagent"));
    log.write(action, detail, mode, decision, result);
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

// ------------------------------------------------------------------ 状态
static ACTIVE: AtomicBool = AtomicBool::new(false); // 接管中（提示层显示）
static PAUSED: AtomicBool = AtomicBool::new(false); // 绿色等待（用户输入打断）
static ABORTED: AtomicBool = AtomicBool::new(false); // Esc 急停
static USER_INTERRUPTED: AtomicBool = AtomicBool::new(false); // 绿灯中再动/用超2秒，退出
static APPROVAL_OPEN: AtomicBool = AtomicBool::new(false); // 审批弹窗期间输入不算抢占
static HIDE_OVERLAY: AtomicBool = AtomicBool::new(false); // 截图瞬间隐藏提示层
static LAST_USER_INPUT_MS: AtomicU64 = AtomicU64::new(0);
static PAUSE_ACTIVE_MS: AtomicU64 = AtomicU64::new(0); // 本轮绿灯累计使用时长
static SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0); // 审批点击不算抢占
static TAKEOVER_GENERATION: AtomicU64 = AtomicU64::new(0); // 防旧请求线程跨轮重试
static TAKEOVER_LOCK: Mutex<()> = Mutex::new(());

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
enum PauseInputOutcome {
    /// 新一轮打断（首次输入，或上一轮已停满 5 秒自动恢复后又输入）。
    Started,
    /// 同一次连续操作，仍在绿色等待。
    Continuing,
    /// 停顿后再动，或累计使用超过 2 秒：退出接管。
    Exit,
}

/// 绿灯状态机纯逻辑：(上一输入时刻, 本次时刻, 本轮已累计使用) ->
/// (结果, 新累计)。间隔 >=5 秒视为上一轮已恢复、本次是新打断；
/// 间隔 >=0.7 秒视为停顿后再次动用；其余间隔计入累计（单次封顶
/// 250ms），累计超过 2 秒退出。
fn pause_input_outcome(
    prev_input_ms: u64,
    now: u64,
    active_ms: u64,
) -> (PauseInputOutcome, u64) {
    if prev_input_ms == 0 {
        return (PauseInputOutcome::Started, 0);
    }
    let gap = now.saturating_sub(prev_input_ms);
    if gap >= IDLE_RESUME_MS {
        return (PauseInputOutcome::Started, 0);
    }
    if gap >= GREEN_REINPUT_GAP_MS {
        return (PauseInputOutcome::Exit, active_ms);
    }
    let active = active_ms + gap.min(GREEN_ACTIVE_GAP_CAP_MS);
    if active > GREEN_EXIT_ACTIVE_MS {
        (PauseInputOutcome::Exit, active)
    } else {
        (PauseInputOutcome::Continuing, active)
    }
}

fn reset_pause_episode() {
    PAUSED.store(false, Ordering::SeqCst);
    USER_INTERRUPTED.store(false, Ordering::SeqCst);
    PAUSE_ACTIVE_MS.store(0, Ordering::SeqCst);
    LAST_USER_INPUT_MS.store(0, Ordering::SeqCst);
}

// Only an activity counter. No key codes or pointer positions are retained.
static HARDWARE_EVENTS: AtomicU64 = AtomicU64::new(0);
pub(crate) fn hardware_events() -> u64 { HARDWARE_EVENTS.load(Ordering::Relaxed) }
fn note_user_input(is_esc: bool) {
    HARDWARE_EVENTS.fetch_add(1,Ordering::Relaxed);
    if !ACTIVE.load(Ordering::SeqCst){return;}
    let now = now_ms();
    if now < SUPPRESS_UNTIL_MS.load(Ordering::SeqCst)
        || APPROVAL_OPEN.load(Ordering::SeqCst)
        || !ACTIVE.load(Ordering::SeqCst)
    {
        return;
    }
    let prev = LAST_USER_INPUT_MS.swap(now, Ordering::SeqCst);
    // 首次真实输入立即绿灯，不等下一步动作前的等待点。
    PAUSED.store(true, Ordering::SeqCst);
    if is_esc {
        ABORTED.store(true, Ordering::SeqCst);
        return;
    }
    if USER_INTERRUPTED.load(Ordering::SeqCst) {
        return;
    }
    let (outcome, active) =
        pause_input_outcome(prev, now, PAUSE_ACTIVE_MS.load(Ordering::SeqCst));
    PAUSE_ACTIVE_MS.store(active, Ordering::SeqCst);
    if outcome == PauseInputOutcome::Exit {
        USER_INTERRUPTED.store(true, Ordering::SeqCst);
    }
}

/// 审批点击不算抢占：抑制窗口 + 清除最近输入与绿灯累计。
fn suppress_user_input(ms: u64) {
    SUPPRESS_UNTIL_MS.store(now_ms() + ms, Ordering::SeqCst);
    reset_pause_episode();
}

/// 审批弹窗期间用户动鼠标/键盘（去点按钮）不触发绿灯/退出；
/// 关闭后抑制一小段并清状态，防点击尾巴误判。
fn call_approve(approve: &dyn Fn(&str) -> bool, message: &str) -> bool {
    APPROVAL_OPEN.store(true, Ordering::SeqCst);
    let ok = approve(message);
    APPROVAL_OPEN.store(false, Ordering::SeqCst);
    suppress_user_input(1500);
    ok
}

fn idle_ready(last_input_ms: u64, now: u64) -> bool {
    last_input_ms == 0 || now.saturating_sub(last_input_ms) >= IDLE_RESUME_MS
}

/// 提示层是否显示绿灯：停满 5 秒（已自动恢复）后即使等待点还没
/// 跑到，也先变回蓝灯。
fn overlay_paused(now: u64) -> bool {
    if !PAUSED.load(Ordering::SeqCst) {
        return false;
    }
    if USER_INTERRUPTED.load(Ordering::SeqCst) || (super::stopped() || ABORTED.load(Ordering::SeqCst)) {
        return true;
    }
    !idle_ready(LAST_USER_INPUT_MS.load(Ordering::SeqCst), now)
}

#[derive(Debug, PartialEq, Eq)]
enum WaitOutcome {
    Resume,
    EscAborted,
    UserInterrupted,
}

/// 绿色等待：连续 5 秒无人占用自动继续；绿灯中再动/累计用超
/// 2 秒退出接管；Esc 急停。50ms 轮询，退出不拖。
fn wait_user_idle() -> WaitOutcome {
    loop {
        if super::stopped() || ABORTED.load(Ordering::SeqCst) {
            PAUSED.store(false, Ordering::SeqCst);
            return WaitOutcome::EscAborted;
        }
        if USER_INTERRUPTED.load(Ordering::SeqCst) {
            PAUSED.store(false, Ordering::SeqCst);
            return WaitOutcome::UserInterrupted;
        }
        if idle_ready(LAST_USER_INPUT_MS.load(Ordering::SeqCst), now_ms()) {
            reset_pause_episode();
            return WaitOutcome::Resume;
        }
        PAUSED.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ------------------------------------------------------------ 纯逻辑：动作
/// Python 风格标量显示（描述文案与 Python 版逐字对齐用）。
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn describe(name: &str, a: &Value) -> String {
    let g = |k: &str| py_str(a.get(k));
    let base = match name {
        "click" => format!("单击 ({},{})", g("x"), g("y")),
        "double_click" => format!("双击 ({},{})", g("x"), g("y")),
        "triple_click" => format!("三击 ({},{})", g("x"), g("y")),
        "right_click" => format!("右键 ({},{})", g("x"), g("y")),
        "middle_click" => format!("中键 ({},{})", g("x"), g("y")),
        "move" => format!("移动鼠标到 ({},{})", g("x"), g("y")),
        "drag_and_drop" => format!(
            "拖拽 ({},{})->({},{})",
            g("x"),
            g("y"),
            g("end_x"),
            g("end_y")
        ),
        "type" => format!("打字: {}", truncate_chars(&py_str(a.get("text")), 80)),
        "press_key" => format!("按键 {}", g("key")),
        "hotkey" => format!("组合键 {}", g("keys")),
        "scroll" => format!("滚动 {}", g("direction")),
        "wait" => format!("等待 {} 秒", g("seconds")),
        "take_screenshot" => "截图".into(),
        _ => format!("{name} {}", truncate_chars(&a.to_string(), 120)),
    };
    let intent = a.get("intent").and_then(|v| v.as_str()).unwrap_or("");
    if intent.is_empty() {
        base
    } else {
        format!("{base}\n意图: {intent}")
    }
}

/// 解析 Interactions 响应：(function_call 列表, 文本)。
fn parse_steps(data: &Value) -> (Vec<Value>, String) {
    let mut calls = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    if let Some(steps) = data.get("steps").and_then(|v| v.as_array()) {
        for st in steps {
            match st.get("type").and_then(|v| v.as_str()) {
                Some("function_call") => calls.push(st.clone()),
                Some("model_output" | "text" | "message") => match st.get("content") {
                    Some(Value::String(s)) => texts.push(s.clone()),
                    Some(Value::Array(parts)) => {
                        for part in parts {
                            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                if !t.is_empty() {
                                    texts.push(t.to_string());
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(t) = st.get("text").and_then(|v| v.as_str()) {
                            texts.push(t.to_string());
                        }
                    }
                },
                _ => {}
            }
        }
    }
    if let Some(t) = data.get("output_text").and_then(|v| v.as_str()) {
        if !t.is_empty() {
            texts.push(t.to_string());
        }
    }
    (calls, texts.join("\n").trim().to_string())
}

/// (decision, explanation)：safety_decision 非对象时均为 None/空。
fn safety_decision(args: &Value) -> (Option<String>, String) {
    match args.get("safety_decision") {
        Some(Value::Object(s)) => (
            s.get("decision")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            s.get("explanation")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        _ => (None, String::new()),
    }
}

/// 敏感动作判定：发送/删除/支付/提交等不可逆或对外动作，
/// 任务级审批不覆盖，每次单独问。看模型 intent + 动作本身
/// （Delete 键删文件、Shift+Delete 永久删除）。
pub(crate) fn sensitive_action(name: &str, args: &Value) -> bool {
    let intent = args.get("intent").and_then(|v| v.as_str()).unwrap_or("");
    let intent_l = intent.to_lowercase();
    const WORDS: &[&str] = &[
        "发送", "删除", "删掉", "移除", "清空", "支付", "付款", "转账",
        "购买", "下单", "提交", "发布", "卸载", "格式化", "注销账号",
        "send", "delete", "remove", "pay", "purchase", "transfer",
        "submit", "publish", "post the", "uninstall", "format the",
    ];
    if WORDS.iter().any(|w| intent_l.contains(w)) {
        return true;
    }
    match name {
        "press_key" => {
            let key = args.get("key").and_then(|v| v.as_str())
                .unwrap_or("").to_lowercase();
            key == "delete" || key == "del"
        }
        "hotkey" => {
            let keys = args.get("keys").map(|v| v.to_string())
                .unwrap_or_default().to_lowercase();
            keys.contains("delete")
        }
        _ => false,
    }
}

/// 是否需要问用户：任务级审批已覆盖普通步骤；只问敏感动作与
/// 模型 require_confirmation（任何档位）。
fn need_ask(name: &str, args: &Value, decision: Option<&str>) -> bool {
    decision == Some("require_confirmation") || sensitive_action(name, args)
}

fn cu_tool(detect: bool) -> Value {
    json!([{
        "type": "computer_use",
        "environment": "desktop",
        "enable_prompt_injection_detection": detect,
    }])
}

fn is_injection_body(body: &str) -> bool {
    body.contains("Indirect prompt injection")
}

// ---------------------------------------------------------- 纯逻辑：坐标
fn norm_to_pixel(value: i64, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let normalized = value.clamp(0, 999);
    let max_pixel = i64::from(extent - 1);
    ((normalized * max_pixel + 499) / 999) as i32
}

fn pixel_to_absolute(relative_pixel: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max_pixel = i64::from(extent - 1);
    let pixel = i64::from(relative_pixel.clamp(0, extent - 1));
    ((pixel * 65_535 + max_pixel / 2) / max_pixel) as i32
}

/// 0-999 归一化坐标 -> SendInput 绝对坐标（虚拟屏，含负原点多屏）。
fn normalized_to_absolute_pair(x: i64, y: i64, bounds: (i32, i32, i32, i32)) -> (i32, i32) {
    let rel_x = norm_to_pixel(x, bounds.2);
    let rel_y = norm_to_pixel(y, bounds.3);
    (
        pixel_to_absolute(rel_x, bounds.2),
        pixel_to_absolute(rel_y, bounds.3),
    )
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    match args.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|v| v.min(i64::MAX as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.round() as i64)
            }),
        _ => None,
    }
}

fn required_i64(args: &Value, key: &str) -> Result<i64, String> {
    arg_i64(args, key).ok_or_else(|| format!("缺少或无效参数: {key}"))
}

/// 拖拽起终点（兼容 Python 的 start_x/destination_x 别名）。
fn drag_endpoints(args: &Value) -> Result<(i64, i64, i64, i64), String> {
    let x = arg_i64(args, "x")
        .or_else(|| arg_i64(args, "start_x"))
        .ok_or("缺少或无效参数: x")?;
    let y = arg_i64(args, "y")
        .or_else(|| arg_i64(args, "start_y"))
        .ok_or("缺少或无效参数: y")?;
    let ex = arg_i64(args, "end_x")
        .or_else(|| arg_i64(args, "destination_x"))
        .ok_or("缺少或无效参数: end_x")?;
    let ey = arg_i64(args, "end_y")
        .or_else(|| arg_i64(args, "destination_y"))
        .ok_or("缺少或无效参数: end_y")?;
    Ok((x, y, ex, ey))
}

// ---------------------------------------------------------- 纯逻辑：按键
fn key_vk(name: &str) -> Option<u16> {
    let key = name.trim().to_ascii_lowercase();
    let vk = match key.as_str() {
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "space" => 0x20,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page_up" => 0x21,
        "pagedown" | "page_down" => 0x22,
        "insert" => 0x2D,
        "ctrl" | "control" | "ctrl_l" | "control_l" => 0x11,
        "ctrl_r" | "control_r" => 0xA3,
        "alt" | "alt_l" => 0x12,
        "alt_r" => 0xA5,
        "shift" | "shift_l" => 0x10,
        "shift_r" => 0xA1,
        "win" | "meta" | "super" | "super_l" | "meta_l" | "win_l" => 0x5B,
        "super_r" | "meta_r" | "win_r" => 0x5C,
        "capslock" => 0x14,
        "printscreen" => 0x2C,
        "pause" => 0x13,
        "menu" => 0x5D,
        _ => {
            let bytes = key.as_bytes();
            if bytes.len() == 1 && bytes[0].is_ascii_lowercase() {
                return Some((bytes[0] - b'a' + b'A') as u16);
            }
            if bytes.len() == 1 && bytes[0].is_ascii_digit() {
                return Some(bytes[0] as u16);
            }
            if let Some(rest) = key.strip_prefix('f') {
                if let Ok(n) = rest.parse::<u16>() {
                    if (1..=12).contains(&n) {
                        return Some(0x70 + n - 1);
                    }
                }
            }
            return None;
        }
    };
    Some(vk)
}

fn is_extended_key(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

/// 组合键名单：keys 数组优先，否则 key 按 '+' 切分（Python 兼容）。
fn hotkey_names(args: &Value) -> Result<Vec<String>, String> {
    if let Some(arr) = args.get("keys").and_then(|v| v.as_array()) {
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            match v.as_str() {
                Some(s) if !s.trim().is_empty() => out.push(s.to_string()),
                _ => return Err("keys 中的每一项都必须是字符串".into()),
            }
        }
        if out.is_empty() {
            return Err("keys 不能为空".into());
        }
        return Ok(out);
    }
    let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("");
    let out: Vec<String> = key
        .split('+')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        return Err("缺少或无效参数: keys".into());
    }
    Ok(out)
}

// ---------------------------------------------------------- 纯逻辑：滚动
const MOUSEF_WHEEL: u32 = 0x0800;
const MOUSEF_HWHEEL: u32 = 0x1000;

/// (先移动到的归一化坐标, wheel 标志, mouseData)。
/// magnitude_in_pixels 约 100px 一格（Python 口径，round 后至少 1 格）；
/// amount（格数）若给出则优先（exec.rs 兼容）。
fn scroll_plan(args: &Value) -> Result<(Option<(i64, i64)>, u32, u32), String> {
    let at = match (arg_i64(args, "x"), arg_i64(args, "y")) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("down")
        .trim()
        .to_ascii_lowercase();
    let notches: i64 = if args.get("amount").is_some() {
        arg_i64(args, "amount").unwrap_or(3).clamp(1, 20)
    } else {
        let mag = arg_i64(args, "magnitude_in_pixels")
            .or_else(|| arg_i64(args, "magnitude"))
            .unwrap_or(300);
        ((mag as f64 / 100.0).round() as i64).max(1)
    };
    let data = (120 * notches) as i32;
    let (flags, signed) = match direction.as_str() {
        "down" => (MOUSEF_WHEEL, -data),
        "up" => (MOUSEF_WHEEL, data),
        "left" => (MOUSEF_HWHEEL, -data),
        "right" => (MOUSEF_HWHEEL, data),
        other => return Err(format!("不认识的滚动方向: {other}")),
    };
    Ok((at, flags, signed as u32))
}

// -------------------------------------------------------- 纯逻辑：base64
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// --------------------------------------------------- PNG 编码（无新依赖）
// 截图 PNG 自带编码：逐行选最优过滤器 + DEFLATE 固定 Huffman LZ77。
// 桌面截图以大面积纯色/重复纹理为主，压缩率足够；超 2.5MB 时
// 截图层按 0.75 倍缩小重试（与 Python/exec.rs 同口径）。

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b): (u32, u32) = (1, 0);
    for chunk in bytes.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        BitWriter {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
        }
    }
    /// 低位先行写入（DEFLATE 普通字段）。
    fn bits(&mut self, value: u32, count: u32) {
        self.acc |= value << self.nbits;
        self.nbits += count;
        while self.nbits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }
    /// Huffman 码高位先行：先把码位反转再按低位先行写。
    fn huff(&mut self, code: u32, count: u32) {
        let mut rev = 0u32;
        for i in 0..count {
            rev = (rev << 1) | ((code >> i) & 1);
        }
        self.bits(rev, count);
    }
    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push((self.acc & 0xFF) as u8);
        }
        self.out
    }
}

fn fixed_lit_code(sym: u16) -> (u32, u32) {
    match sym {
        0..=143 => (0x30 + u32::from(sym), 8),
        144..=255 => (0x190 + u32::from(sym - 144), 9),
        256..=279 => (u32::from(sym - 256), 7),
        _ => (0xC0 + u32::from(sym - 280), 8),
    }
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn write_length(w: &mut BitWriter, len: usize) {
    let mut idx = 28usize;
    while idx > 0 && (LENGTH_BASE[idx] as usize) > len {
        idx -= 1;
    }
    let (code, n) = fixed_lit_code(257 + idx as u16);
    w.huff(code, n);
    if LENGTH_EXTRA[idx] > 0 {
        w.bits((len - LENGTH_BASE[idx] as usize) as u32, LENGTH_EXTRA[idx]);
    }
}

fn write_dist(w: &mut BitWriter, dist: usize) {
    let mut idx = 29usize;
    while idx > 0 && (DIST_BASE[idx] as usize) > dist {
        idx -= 1;
    }
    w.huff(idx as u32, 5);
    if DIST_EXTRA[idx] > 0 {
        w.bits((dist - DIST_BASE[idx] as usize) as u32, DIST_EXTRA[idx]);
    }
}

/// DEFLATE（单块、固定 Huffman、哈希链贪心匹配）-> zlib 流。
fn zlib_deflate(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bits(1, 1); // BFINAL
    w.bits(0b01, 2); // BTYPE=固定 Huffman
    const HASH_BITS: u32 = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    let hash3 = |i: usize| -> usize {
        let v = (u32::from(data[i]) << 16) ^ (u32::from(data[i + 1]) << 8) ^ u32::from(data[i + 2]);
        ((v.wrapping_mul(0x9E37_79B1)) >> (32 - HASH_BITS)) as usize & (HASH_SIZE - 1)
    };
    let mut head = vec![-1i64; HASH_SIZE];
    let mut prev = vec![-1i64; data.len()];
    let mut i = 0usize;
    while i < data.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + 3 <= data.len() {
            let mut cand = head[hash3(i)];
            let mut tries = 0;
            while cand >= 0 && tries < 32 {
                let c = cand as usize;
                let dist = i - c;
                if dist > 32768 {
                    break;
                }
                let max_len = (data.len() - i).min(258);
                let mut len = 0usize;
                while len < max_len && data[c + len] == data[i + len] {
                    len += 1;
                }
                if len >= 3 && len > best_len {
                    best_len = len;
                    best_dist = dist;
                    if len >= 258 {
                        break;
                    }
                }
                cand = prev[c];
                tries += 1;
            }
        }
        if best_len >= 3 {
            write_length(&mut w, best_len);
            write_dist(&mut w, best_dist);
            // 匹配区间内每个位置都登记哈希链，后续匹配质量更好
            let end = i + best_len;
            while i < end {
                if i + 3 <= data.len() {
                    let h = hash3(i);
                    prev[i] = head[h];
                    head[h] = i as i64;
                }
                i += 1;
            }
        } else {
            let (code, n) = fixed_lit_code(u16::from(data[i]));
            w.huff(code, n);
            if i + 3 <= data.len() {
                let h = hash3(i);
                prev[i] = head[h];
                head[h] = i as i64;
            }
            i += 1;
        }
    }
    let (code, n) = fixed_lit_code(256);
    w.huff(code, n);
    let deflated = w.finish();
    let mut out = Vec::with_capacity(deflated.len() + 6);
    out.extend_from_slice(&[0x78, 0x9C]);
    out.extend_from_slice(&deflated);
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn paeth(a: i32, b: i32, c: i32) -> u8 {
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// RGB8 -> PNG 字节。rgb 长度须为 width*height*3。
fn encode_png_rgb(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let stride = w * 3;
    let mut filtered = Vec::with_capacity((stride + 1) * h);
    let mut row_buf = vec![0u8; stride];
    for y in 0..h {
        let row = &rgb[y * stride..(y + 1) * stride];
        let up: &[u8] = if y == 0 {
            &[]
        } else {
            &rgb[(y - 1) * stride..y * stride]
        };
        // 五种过滤器逐一试，按有符号字节绝对值和选最小（libpng 常用启发）
        let mut best: (u64, u8, Vec<u8>) = (u64::MAX, 0, Vec::new());
        for filter in 0u8..=4 {
            let mut score: u64 = 0;
            for x in 0..stride {
                let left = if x >= 3 { i32::from(row[x - 3]) } else { 0 };
                let above = if up.is_empty() { 0 } else { i32::from(up[x]) };
                let upper_left = if up.is_empty() || x < 3 {
                    0
                } else {
                    i32::from(up[x - 3])
                };
                let pred = match filter {
                    0 => 0,
                    1 => left,
                    2 => above,
                    3 => (left + above) / 2,
                    _ => i32::from(paeth(left, above, upper_left)),
                };
                let v = row[x].wrapping_sub(pred as u8);
                row_buf[x] = v;
                score += u64::from((v as i8).unsigned_abs());
                if score >= best.0 {
                    break;
                }
            }
            if score < best.0 {
                best = (score, filter, row_buf.clone());
            }
        }
        filtered.push(best.1);
        filtered.extend_from_slice(&best.2);
    }
    let idat = zlib_deflate(&filtered);
    let mut png = Vec::with_capacity(idat.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let chunk = |png: &mut Vec<u8>, name: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(name);
        png.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(name);
        crc_data.extend_from_slice(data);
        png.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    };
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bit RGB
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

/// RGB8 双线性缩放（截图缩到目标宽用）。
fn resize_rgb_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let mut dst = vec![0u8; (dw * dh * 3) as usize];
    let x_ratio = sw as f64 / dw as f64;
    let y_ratio = sh as f64 / dh as f64;
    for dy in 0..dh {
        let sy = ((dy as f64 + 0.5) * y_ratio - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - f64::from(y0);
        for dx in 0..dw {
            let sx = ((dx as f64 + 0.5) * x_ratio - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as u32;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - f64::from(x0);
            for c in 0..3usize {
                let p = |x: u32, y: u32| -> f64 { f64::from(src[((y * sw + x) * 3) as usize + c]) };
                let v = p(x0, y0) * (1.0 - fx) * (1.0 - fy)
                    + p(x1, y0) * fx * (1.0 - fy)
                    + p(x0, y1) * (1.0 - fx) * fy
                    + p(x1, y1) * fx * fy;
                dst[((dy * dw + dx) * 3) as usize + c] = v.round() as u8;
            }
        }
    }
    dst
}

/// 光晕渐变色（与 Python _glow_color 同公式）。
fn glow_color(edge: (u8, u8, u8), inner: (u8, u8, u8), frac: f64, level: f64) -> (u8, u8, u8) {
    let mix = |e: u8, i: u8| -> u8 {
        ((f64::from(e) + (f64::from(i) - f64::from(e)) * frac) * level).clamp(0.0, 255.0) as u8
    };
    (
        mix(edge.0, inner.0),
        mix(edge.1, inner.1),
        mix(edge.2, inner.2),
    )
}

// ---------------------------------------------------------- Win32 FFI
#[cfg(windows)]
#[allow(clippy::upper_case_acronyms, non_snake_case)]
mod win {
    pub type HWND = isize;
    pub type HDC = isize;
    pub type HGDIOBJ = isize;
    pub type HHOOK = isize;
    pub type WPARAM = usize;
    pub type LPARAM = isize;
    pub type LRESULT = isize;
    pub type WndProc = Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>;
    pub type HookProc = Option<unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT>;

    pub const INPUT_MOUSE: u32 = 0;
    pub const INPUT_KEYBOARD: u32 = 1;
    pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
    pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
    pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;

    pub const SM_CXSCREEN: i32 = 0;
    pub const SM_CYSCREEN: i32 = 1;
    pub const SM_XVIRTUALSCREEN: i32 = 76;
    pub const SM_YVIRTUALSCREEN: i32 = 77;
    pub const SM_CXVIRTUALSCREEN: i32 = 78;
    pub const SM_CYVIRTUALSCREEN: i32 = 79;

    pub const WH_KEYBOARD_LL: i32 = 13;
    pub const WH_MOUSE_LL: i32 = 14;
    pub const WM_KEYDOWN: usize = 0x0100;
    pub const WM_SYSKEYDOWN: usize = 0x0104;
    pub const LLMHF_INJECTED: u32 = 0x0001;
    pub const LLKHF_INJECTED: u32 = 0x0010;
    pub const VK_ESCAPE: u32 = 0x1B;

    pub const WS_POPUP: u32 = 0x8000_0000;
    pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    pub const WS_EX_LAYERED: u32 = 0x0008_0000;
    pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    pub const LWA_COLORKEY: u32 = 0x0000_0001;
    pub const SW_HIDE: i32 = 0;
    pub const SW_SHOWNOACTIVATE: i32 = 4;
    pub const HWND_TOPMOST: HWND = -1;
    pub const SWP_NOSIZE: u32 = 0x0001;
    pub const SWP_NOMOVE: u32 = 0x0002;
    pub const SWP_NOACTIVATE: u32 = 0x0010;
    pub const WM_DESTROY: u32 = 0x0002;
    pub const WM_PAINT: u32 = 0x000F;
    pub const WM_TIMER: u32 = 0x0113;
    pub const SRCCOPY: u32 = 0x00CC_0020;
    pub const CAPTUREBLT: u32 = 0x4000_0000;
    pub const BI_RGB: u32 = 0;
    pub const DIB_RGB_COLORS: u32 = 0;
    pub const NULL_BRUSH: i32 = 5;
    pub const PS_SOLID: i32 = 0;
    pub const TRANSPARENT_BK: i32 = 1;
    pub const DT_CENTER: u32 = 0x0000_0001;
    pub const DT_VCENTER: u32 = 0x0000_0004;
    pub const DT_SINGLELINE: u32 = 0x0000_0020;
    pub const COLORKEY_MAGENTA: u32 = 0x00FF_00FF;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct POINT {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct RECT {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    pub struct MSG {
        pub hwnd: HWND,
        pub message: u32,
        pub w_param: WPARAM,
        pub l_param: LPARAM,
        pub time: u32,
        pub pt: POINT,
        pub private: u32,
    }

    impl Default for MSG {
        fn default() -> Self {
            MSG {
                hwnd: 0,
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt: POINT::default(),
                private: 0,
            }
        }
    }

    #[repr(C)]
    pub struct WNDCLASSW {
        pub style: u32,
        pub wnd_proc: WndProc,
        pub cls_extra: i32,
        pub wnd_extra: i32,
        pub instance: isize,
        pub icon: isize,
        pub cursor: isize,
        pub background: isize,
        pub menu_name: *const u16,
        pub class_name: *const u16,
    }

    #[repr(C)]
    pub struct PAINTSTRUCT {
        pub hdc: HDC,
        pub erase: i32,
        pub paint: RECT,
        pub restore: i32,
        pub inc_update: i32,
        pub rgb_reserved: [u8; 32],
    }

    impl Default for PAINTSTRUCT {
        fn default() -> Self {
            PAINTSTRUCT {
                hdc: 0,
                erase: 0,
                paint: RECT::default(),
                restore: 0,
                inc_update: 0,
                rgb_reserved: [0; 32],
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct BITMAPINFOHEADER {
        pub size: u32,
        pub width: i32,
        pub height: i32,
        pub planes: u16,
        pub bit_count: u16,
        pub compression: u32,
        pub size_image: u32,
        pub x_pels_per_meter: i32,
        pub y_pels_per_meter: i32,
        pub clr_used: u32,
        pub clr_important: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MOUSEINPUT {
        pub dx: i32,
        pub dy: i32,
        pub mouse_data: u32,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KEYBDINPUT {
        pub w_vk: u16,
        pub w_scan: u16,
        pub dw_flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct HARDWAREINPUT {
        pub u_msg: u32,
        pub w_param_l: u16,
        pub w_param_h: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union INPUT_UNION {
        pub mi: MOUSEINPUT,
        pub ki: KEYBDINPUT,
        pub hi: HARDWAREINPUT,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct INPUT {
        pub r#type: u32,
        pub u: INPUT_UNION,
    }

    #[repr(C)]
    pub struct MSLLHOOKSTRUCT {
        pub pt: POINT,
        pub mouse_data: u32,
        pub flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[repr(C)]
    pub struct KBDLLHOOKSTRUCT {
        pub vk_code: u32,
        pub scan_code: u32,
        pub flags: u32,
        pub time: u32,
        pub dw_extra_info: usize,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetSystemMetrics(n_index: i32) -> i32;
        pub fn SendInput(c_inputs: u32, p_inputs: *const INPUT, cb_size: i32) -> u32;
        pub fn VkKeyScanW(ch: u16) -> i16;
        pub fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: HookProc,
            hmod: isize,
            dw_thread_id: u32,
        ) -> HHOOK;
        pub fn CallNextHookEx(hhk: HHOOK, n_code: i32, w_param: WPARAM, l_param: LPARAM)
            -> LRESULT;
        pub fn GetMessageW(
            lp_msg: *mut MSG,
            hwnd: HWND,
            msg_filter_min: u32,
            msg_filter_max: u32,
        ) -> i32;
        pub fn TranslateMessage(lp_msg: *const MSG) -> i32;
        pub fn DispatchMessageW(lp_msg: *const MSG) -> LRESULT;
        pub fn RegisterClassW(lp_wnd_class: *const WNDCLASSW) -> u16;
        pub fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: HWND,
            h_menu: isize,
            h_instance: isize,
            lp_param: *mut std::ffi::c_void,
        ) -> HWND;
        pub fn DefWindowProcW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        pub fn ShowWindow(hwnd: HWND, n_cmd_show: i32) -> i32;
        pub fn SetWindowPos(
            hwnd: HWND,
            hwnd_insert_after: HWND,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        pub fn SetLayeredWindowAttributes(
            hwnd: HWND,
            cr_key: u32,
            b_alpha: u8,
            dw_flags: u32,
        ) -> i32;
        pub fn SetTimer(
            hwnd: HWND,
            n_id_event: usize,
            u_elapse: u32,
            lp_timer_func: *mut std::ffi::c_void,
        ) -> usize;
        pub fn InvalidateRect(hwnd: HWND, lp_rect: *const RECT, b_erase: i32) -> i32;
        pub fn BeginPaint(hwnd: HWND, lp_paint: *mut PAINTSTRUCT) -> HDC;
        pub fn EndPaint(hwnd: HWND, lp_paint: *const PAINTSTRUCT) -> i32;
        pub fn FillRect(hdc: HDC, lprc: *const RECT, hbr: HGDIOBJ) -> i32;
        pub fn DrawTextW(
            hdc: HDC,
            lpch_text: *const u16,
            cch_text: i32,
            lprc: *mut RECT,
            format: u32,
        ) -> i32;
        pub fn SetTextColor(hdc: HDC, color: u32) -> u32;
        pub fn SetBkMode(hdc: HDC, mode: i32) -> i32;
        pub fn PostQuitMessage(n_exit_code: i32);
        pub fn GetDC(hwnd: HWND) -> HDC;
        pub fn ReleaseDC(hwnd: HWND, hdc: HDC) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: HDC) -> HDC;
        pub fn CreateCompatibleBitmap(hdc: HDC, cx: i32, cy: i32) -> HGDIOBJ;
        pub fn SelectObject(hdc: HDC, h: HGDIOBJ) -> HGDIOBJ;
        pub fn BitBlt(
            hdc: HDC,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: HDC,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> i32;
        pub fn GetDIBits(
            hdc: HDC,
            hbm: HGDIOBJ,
            start: u32,
            c_lines: u32,
            lpv_bits: *mut std::ffi::c_void,
            lpbmi: *mut BITMAPINFOHEADER,
            usage: u32,
        ) -> i32;
        pub fn DeleteObject(ho: HGDIOBJ) -> i32;
        pub fn DeleteDC(hdc: HDC) -> i32;
        pub fn CreateSolidBrush(color: u32) -> HGDIOBJ;
        pub fn CreatePen(style: i32, width: i32, color: u32) -> HGDIOBJ;
        pub fn GetStockObject(i: i32) -> HGDIOBJ;
        pub fn Rectangle(hdc: HDC, left: i32, top: i32, right: i32, bottom: i32) -> i32;
        pub fn CreateFontW(
            c_height: i32,
            c_width: i32,
            c_escapement: i32,
            c_orientation: i32,
            c_weight: i32,
            b_italic: u32,
            b_underline: u32,
            b_strike_out: u32,
            i_char_set: u32,
            i_out_precision: u32,
            i_clip_precision: u32,
            i_quality: u32,
            i_pitch_and_family: u32,
            psz_face_name: *const u16,
        ) -> HGDIOBJ;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------- 低级钩子
// 区分真实输入与合成输入：LLMHF_INJECTED / LLKHF_INJECTED。
#[cfg(windows)]
unsafe extern "system" fn mouse_hook(
    n_code: i32,
    w_param: win::WPARAM,
    l_param: win::LPARAM,
) -> win::LRESULT {
    if n_code >= 0 && l_param != 0 {
        let st = unsafe { &*(l_param as *const win::MSLLHOOKSTRUCT) };
        if st.flags & win::LLMHF_INJECTED == 0 {
            note_user_input(false);
        }
    }
    unsafe { win::CallNextHookEx(0, n_code, w_param, l_param) }
}

#[cfg(windows)]
unsafe extern "system" fn kbd_hook(
    n_code: i32,
    w_param: win::WPARAM,
    l_param: win::LPARAM,
) -> win::LRESULT {
    if n_code >= 0
        && matches!(w_param, win::WM_KEYDOWN | win::WM_SYSKEYDOWN)
        && l_param != 0
    {
        let st = unsafe { &*(l_param as *const win::KBDLLHOOKSTRUCT) };
        if st.flags & win::LLKHF_INJECTED == 0 {
            note_user_input(st.vk_code == win::VK_ESCAPE);
        }
    }
    unsafe { win::CallNextHookEx(0, n_code, w_param, l_param) }
}

static HOOKS_OK: OnceLock<bool> = OnceLock::new();

/// 启动低级钩子线程（只启动一次）。返回是否装上；
/// 装不上时暂停/Esc 急停不可用，调用方须如实告知（不静默降级）。
fn ensure_hooks() -> bool {
    *HOOKS_OK.get_or_init(|| {
        #[cfg(windows)]
        {
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            let spawned = std::thread::Builder::new()
                .name("cu-hooks".into())
                .spawn(move || {
                    let ok = unsafe {
                        let hmod = win::GetModuleHandleW(std::ptr::null());
                        let mouse =
                            win::SetWindowsHookExW(win::WH_MOUSE_LL, Some(mouse_hook), hmod, 0);
                        let kbd =
                            win::SetWindowsHookExW(win::WH_KEYBOARD_LL, Some(kbd_hook), hmod, 0);
                        mouse != 0 && kbd != 0
                    };
                    let _ = tx.send(ok);
                    if !ok {
                        return;
                    }
                    let mut msg = win::MSG::default();
                    while unsafe { win::GetMessageW(&mut msg, 0, 0, 0) } > 0 {
                        unsafe {
                            win::TranslateMessage(&msg);
                            win::DispatchMessageW(&msg);
                        }
                    }
                });
            if spawned.is_err() {
                return false;
            }
            rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            false
        }
    })
}

// ---------------------------------------------------------- 提示层光晕
static GUIDE_RECT:Mutex<Option<[i32;4]>>=Mutex::new(None);
static GUIDE_PAINTED:AtomicBool=AtomicBool::new(false);
static LOCAL_INPUT:AtomicBool=AtomicBool::new(false);

#[cfg(windows)]
pub(crate) fn guide(rect:[i32;4],ms:u64,valid:impl Fn()->bool)->Result<(),String>{
    let [l,t,r,b]=rect;
    if !(1..=32768).contains(&r.saturating_sub(l)) || !(1..=32768).contains(&b.saturating_sub(t)) || !ensure_overlay(){return Err("无法显示目标框".into())}
    struct Clear;
    impl Drop for Clear{fn drop(&mut self){*GUIDE_RECT.lock().unwrap()=None;}}
    let _clear=Clear;
    GUIDE_PAINTED.store(false,Ordering::Release);
    *GUIDE_RECT.lock().unwrap()=Some(rect);
    let start=std::time::Instant::now();
    while start.elapsed()<Duration::from_millis(ms){
        local_ready()?;
        if !valid(){return Err("目标变化，已撤销引导".into())}
        std::thread::sleep(Duration::from_millis(20));
    }
    if !GUIDE_PAINTED.load(Ordering::Acquire){return Err("未能确认目标框已显示".into())}
    Ok(())
}
static OVERLAY_OK: OnceLock<bool> = OnceLock::new();
static OVERLAY_VISIBLE: AtomicBool = AtomicBool::new(false);
static OVERLAY_SIZE: AtomicU64 = AtomicU64::new(0); // (w<<32)|h，主屏

#[cfg(windows)]
fn colorref(rgb: (u8, u8, u8)) -> u32 {
    u32::from(rgb.0) | (u32::from(rgb.1) << 8) | (u32::from(rgb.2) << 16)
}

#[cfg(windows)]
fn overlay_draw(hdc: win::HDC, sw: i32, sh: i32) {
    unsafe {
        // 颜色键底：全窗填洋红，SetLayeredWindowAttributes 使其透明
        let key_brush = win::CreateSolidBrush(win::COLORKEY_MAGENTA);
        let full = win::RECT {
            left: 0,
            top: 0,
            right: sw,
            bottom: sh,
        };
        win::FillRect(hdc, &full, key_brush);
        win::DeleteObject(key_brush);
        if !ACTIVE.load(Ordering::SeqCst) || HIDE_OVERLAY.load(Ordering::SeqCst) {
            return;
        }
        if LOCAL_INPUT.load(Ordering::Acquire){
            if GUIDE_RECT.lock().unwrap().is_some(){
                let brush=win::SelectObject(hdc,win::GetStockObject(win::NULL_BRUSH));
                for (pad,width,color) in [(5,7,(12,34,56)),(5,4,(43,232,222))]{
                    let pen=win::CreatePen(win::PS_SOLID,width,colorref(color));
                    let old=win::SelectObject(hdc,pen);
                    win::Rectangle(hdc,pad,pad,sw-pad,sh-pad);
                    win::SelectObject(hdc,old);win::DeleteObject(pen);
                }
                win::SelectObject(hdc,brush);
                GUIDE_PAINTED.store(true,Ordering::Release);
            }
            return;
        }
        // 1 秒一次呼吸式明暗（非硬闪）
        let t = now_ms() as f64 / 1000.0;
        let level = 0.68 + 0.32 * (0.5 + 0.5 * (t * 2.0 * std::f64::consts::PI).sin());
        let paused = overlay_paused(now_ms());
        let (edge, inner, text, hint) = if paused {
            (
                (64, 255, 158),
                (10, 96, 50),
                "PAUSED - WAITING FOR YOU TO FINISH",
                "Keep using mouse/keyboard to take back control - stop 5s to resume",
            )
        } else {
            (
                (84, 186, 255),
                (12, 44, 118),
                "THE LOCAL AGENT HAS TAKEN OVER YOUR COMPUTER",
                "Move your mouse or press a key to pause - Esc to stop",
            )
        };
        let old_brush = win::SelectObject(hdc, win::GetStockObject(win::NULL_BRUSH));
        // 边缘光晕：多层内收描边，边缘最亮、向内渐淡
        let layers = 16;
        for i in (0..layers).rev() {
            let inset = (f64::from(i) * 2.2).round() as i32;
            let frac = f64::from(i) / f64::from(layers - 1);
            let pen = win::CreatePen(
                win::PS_SOLID,
                3,
                colorref(glow_color(edge, inner, frac.powf(0.7), level)),
            );
            let old_pen = win::SelectObject(hdc, pen);
            win::Rectangle(hdc, inset, inset, sw - inset, sh - inset);
            win::SelectObject(hdc, old_pen);
            win::DeleteObject(pen);
        }
        // 上下横幅
        let banner_color = colorref(glow_color(edge, inner, 0.15, level));
        let dark = win::CreateSolidBrush(0x0011_1111);
        let tw = 760.min(sw);
        let x0 = (sw - tw) / 2;
        for (top, bottom, label, font_h, face) in [
            (14, 58, text, 24, "Times New Roman"),
            (sh - 52, sh - 12, hint, 15, "Segoe UI"),
        ] {
            let mut rect = win::RECT {
                left: x0,
                top,
                right: x0 + tw,
                bottom,
            };
            win::FillRect(hdc, &rect, dark);
            let pen = win::CreatePen(win::PS_SOLID, 2, banner_color);
            let old_pen = win::SelectObject(hdc, pen);
            win::Rectangle(hdc, rect.left, rect.top, rect.right, rect.bottom);
            win::SelectObject(hdc, old_pen);
            win::DeleteObject(pen);
            let font = win::CreateFontW(
                font_h,
                0,
                0,
                0,
                700,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                wide(face).as_ptr(),
            );
            let old_font = win::SelectObject(hdc, font);
            win::SetTextColor(hdc, 0x00FF_FFFF);
            win::SetBkMode(hdc, win::TRANSPARENT_BK);
            let label_w = wide(label);
            win::DrawTextW(
                hdc,
                label_w.as_ptr(),
                -1,
                &mut rect,
                win::DT_CENTER | win::DT_VCENTER | win::DT_SINGLELINE,
            );
            win::SelectObject(hdc, old_font);
            win::DeleteObject(font);
        }
        win::DeleteObject(dark);
        win::SelectObject(hdc, old_brush);
    }
}

#[cfg(windows)]
unsafe extern "system" fn overlay_wnd_proc(
    hwnd: win::HWND,
    msg: u32,
    w_param: win::WPARAM,
    l_param: win::LPARAM,
) -> win::LRESULT {
    match msg {
        win::WM_TIMER => {
            let guide=*GUIDE_RECT.lock().unwrap();
            let show = ACTIVE.load(Ordering::SeqCst) && !HIDE_OVERLAY.load(Ordering::SeqCst) && (!LOCAL_INPUT.load(Ordering::Acquire)||guide.is_some());
            if show {unsafe{
                let (x,y,w,h)=match guide{
                    Some([l,t,r,b])=>(l.saturating_sub(10),t.saturating_sub(10),r-l+20,b-t+20),
                    None=>(0,0,win::GetSystemMetrics(win::SM_CXSCREEN),win::GetSystemMetrics(win::SM_CYSCREEN))
                };
                OVERLAY_SIZE.store(((w as u64)<<32)|h as u64,Ordering::SeqCst);
                if !OVERLAY_VISIBLE.load(Ordering::SeqCst)||guide.is_some(){
                    win::SetWindowPos(hwnd,win::HWND_TOPMOST,x,y,w,h,win::SWP_NOACTIVATE);
                }
            }}
            if show != OVERLAY_VISIBLE.load(Ordering::SeqCst) {
                OVERLAY_VISIBLE.store(show, Ordering::SeqCst);
                unsafe {
                    if show {
                        win::ShowWindow(hwnd, win::SW_SHOWNOACTIVATE);
                        win::SetWindowPos(
                            hwnd,
                            win::HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            win::SWP_NOMOVE | win::SWP_NOSIZE | win::SWP_NOACTIVATE,
                        );
                    } else {
                        win::ShowWindow(hwnd, win::SW_HIDE);
                    }
                }
            }
            if show {
                unsafe { win::InvalidateRect(hwnd, std::ptr::null(), 0) };
            }
            0
        }
        win::WM_PAINT => {
            let mut ps = win::PAINTSTRUCT::default();
            let hdc = unsafe { win::BeginPaint(hwnd, &mut ps) };
            let packed = OVERLAY_SIZE.load(Ordering::SeqCst);
            overlay_draw(hdc, (packed >> 32) as i32, (packed & 0xFFFF_FFFF) as i32);
            unsafe { win::EndPaint(hwnd, &ps) };
            0
        }
        win::WM_DESTROY => {
            unsafe { win::PostQuitMessage(0) };
            0
        }
        _ => unsafe { win::DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

/// 启动光晕提示层线程（只启动一次）。返回是否建窗成功；
/// 失败时接管无视觉提示，调用方须如实告知（不静默降级）。
fn ensure_overlay() -> bool {
    *OVERLAY_OK.get_or_init(|| {
        #[cfg(windows)]
        {
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            let spawned = std::thread::Builder::new()
                .name("cu-overlay".into())
                .spawn(move || {
                    let ok = unsafe {
                        let hmod = win::GetModuleHandleW(std::ptr::null());
                        let class_name = wide("CoreComputerOverlay");
                        let wc = win::WNDCLASSW {
                            style: 0,
                            wnd_proc: Some(overlay_wnd_proc),
                            cls_extra: 0,
                            wnd_extra: 0,
                            instance: hmod,
                            icon: 0,
                            cursor: 0,
                            background: 0,
                            menu_name: std::ptr::null(),
                            class_name: class_name.as_ptr(),
                        };
                        win::RegisterClassW(&wc);
                        let sw = win::GetSystemMetrics(win::SM_CXSCREEN);
                        let sh = win::GetSystemMetrics(win::SM_CYSCREEN);
                        if sw <= 0 || sh <= 0 {
                            let _ = tx.send(false);
                            return;
                        }
                        OVERLAY_SIZE.store(
                            ((sw as u64) << 32) | (sh as u64 & 0xFFFF_FFFF),
                            Ordering::SeqCst,
                        );
                        let hwnd = win::CreateWindowExW(
                            win::WS_EX_TRANSPARENT
                                | win::WS_EX_LAYERED
                                | win::WS_EX_NOACTIVATE
                                | win::WS_EX_TOOLWINDOW,
                            class_name.as_ptr(),
                            std::ptr::null(),
                            win::WS_POPUP,
                            0,
                            0,
                            sw,
                            sh,
                            0,
                            0,
                            hmod,
                            std::ptr::null_mut(),
                        );
                        if hwnd == 0 {
                            let _ = tx.send(false);
                            return;
                        }
                        win::SetLayeredWindowAttributes(
                            hwnd,
                            win::COLORKEY_MAGENTA,
                            0,
                            win::LWA_COLORKEY,
                        );
                        win::SetTimer(hwnd, 1, 50, std::ptr::null_mut());
                        true
                    };
                    let _ = tx.send(ok);
                    if !ok {
                        return;
                    }
                    let mut msg = win::MSG::default();
                    while unsafe { win::GetMessageW(&mut msg, 0, 0, 0) } > 0 {
                        unsafe {
                            win::TranslateMessage(&msg);
                            win::DispatchMessageW(&msg);
                        }
                    }
                });
            if spawned.is_err() {
                return false;
            }
            rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            false
        }
    })
}

// ---------------------------------------------------------- 截图
pub(crate) struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub phys_width: u32,
    pub phys_height: u32,
    /// 64x36 灰度缩略图（变化帧检测，不上传）
    pub thumb: Vec<u8>,
}

/// 全屏截图 -> PNG。截图瞬间隐藏提示层（接管中时）。
/// GDI 直抓虚拟屏，不起 PowerShell；宽 ≤1280、PNG ≤2.5MB。
pub(crate) fn screenshot_png(width: u32) -> Result<Shot, String> {
    let target = width.clamp(MIN_SHOT_WIDTH, MAX_SHOT_WIDTH);
    if ACTIVE.load(Ordering::SeqCst) {
        HIDE_OVERLAY.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(120));
    }
    let captured = capture_rgb();
    HIDE_OVERLAY.store(false, Ordering::SeqCst);
    let (rgb, phys_w, phys_h) = captured?;
    let mut out_w = target.min(phys_w);
    loop {
        let out_h = ((u64::from(phys_h) * u64::from(out_w) + u64::from(phys_w) / 2)
            / u64::from(phys_w))
        .max(1) as u32;
        let resized = resize_rgb_bilinear(&rgb, phys_w, phys_h, out_w, out_h);
        let png = encode_png_rgb(&resized, out_w, out_h);
        if png.len() <= MAX_SHOT_BYTES || out_w <= MIN_SHOT_WIDTH {
            return Ok(Shot {
                png,
                width: out_w,
                height: out_h,
                phys_width: phys_w,
                phys_height: phys_h,
                thumb: gray_thumb(&resized, out_w, out_h, 64, 36),
            });
        }
        let next = ((out_w * 3) / 4).max(MIN_SHOT_WIDTH);
        if next >= out_w {
            return Ok(Shot {
                png,
                width: out_w,
                height: out_h,
                phys_width: phys_w,
                phys_height: phys_h,
                thumb: gray_thumb(&resized, out_w, out_h, 64, 36),
            });
        }
        out_w = next;
    }
}

fn shot_b64() -> Result<(String, (u32, u32)), String> {
    let shot = screenshot_png(SHOT_WIDTH)?;
    Ok((
        base64_encode(&shot.png),
        (shot.phys_width, shot.phys_height),
    ))
}

/// 只抓变化检测缩略图（不编码 PNG、不上传）。
fn capture_thumb() -> Result<Vec<u8>, String> {
    let (rgb, w, h) = capture_rgb()?;
    Ok(gray_thumb(&rgb, w, h, 64, 36))
}

/// OpenDive settle：动作后等屏幕静止再截图，替代固定 sleep。
/// 最多等 1.5 秒；静止判定走本地缩略图，零额度。
fn settle_wait() {
    std::thread::sleep(Duration::from_millis(250));
    let mut tracker = SettleTracker::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    while std::time::Instant::now() < deadline {
        match capture_thumb() {
            Ok(t) => {
                if tracker.feed(&t) {
                    return;
                }
            }
            Err(_) => return,
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Windows UIA 编号定位：PowerShell UIAutomationClient 读前台窗口
/// 元素（名/类型/矩形，密码字段在解析层丢弃）。失败返回空表，
/// 接管回退纯视觉坐标。待真机验证（2026-12-16 云端新增）。
#[cfg(windows)]
fn uia_snapshot() -> Vec<UiaElement> {
    const SCRIPT: &str = r#"
Add-Type -AssemblyName UIAutomationClient
$ae = [System.Windows.Automation.AutomationElement]
$focused = $ae::FocusedElement
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
$win = $focused
while ($win -ne $null -and $win.Current.ControlType -ne [System.Windows.Automation.ControlType]::Window) { $win = $walker.GetParent($win) }
if ($win -eq $null) { $win = $ae::RootElement }
$cond = [System.Windows.Automation.Condition]::TrueCondition
$els = $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
$out = @()
foreach ($e in $els) {
  if ($out.Count -ge 120) { break }
  try {
    $c = $e.Current
    if ($c.IsOffscreen) { continue }
    $r = $c.BoundingRectangle
    if ($r.Width -le 0 -or $r.Height -le 0) { continue }
    $out += [pscustomobject]@{ name=$c.Name; controlType=$c.ControlType.ProgrammaticName.Replace('ControlType.',''); x=[int]$r.X; y=[int]$r.Y; w=[int]$r.Width; h=[int]$r.Height; isPassword=[bool]$c.IsPassword }
  } catch {}
}
$out | ConvertTo-Json -Compress
"#;
    use std::os::windows::process::CommandExt as _;
    let output = std::process::Command::new("powershell")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .output();
    match output {
        Ok(o) if o.status.success() => {
            parse_uia_json(&String::from_utf8_lossy(&o.stdout), 80)
        }
        _ => Vec::new(),
    }
}

#[cfg(not(windows))]
fn uia_snapshot() -> Vec<UiaElement> {
    Vec::new()
}

/// 逐行流式命令 -> 与 CU function_call 同形的调用（统一走审批/执行）。
fn stream_to_call(a: &StreamAction, elements: &[UiaElement], phys: (u32, u32)) -> Option<Value> {
    let (name, args) = match a {
        StreamAction::Click { x, y } => ("click", json!({"x": x, "y": y})),
        StreamAction::DoubleClick { x, y } => ("double_click", json!({"x": x, "y": y})),
        StreamAction::RightClick { x, y } => ("right_click", json!({"x": x, "y": y})),
        StreamAction::Move { x, y } => ("move", json!({"x": x, "y": y})),
        StreamAction::Type(t) => ("type", json!({"text": t})),
        StreamAction::PressKey(k) => ("press_key", json!({"key": k})),
        StreamAction::Hotkey(keys) => ("hotkey", json!({"keys": keys})),
        StreamAction::Scroll { x, y, dy } => (
            "scroll",
            json!({"x": x, "y": y, "direction": if *dy < 0 { "up" } else { "down" }, "amount": dy.abs().clamp(1, 20)}),
        ),
        StreamAction::Wait(s) => ("wait", json!({"seconds": s})),
        StreamAction::ClickElement(id) => {
            let el = resolve_element(elements, *id)?;
            let (cx, cy) = el.center_norm(phys.0, phys.1);
            ("click", json!({"x": cx, "y": cy, "intent": format!("点击元素#{} {}", id, el.name)}))
        }
    };
    Some(json!({"name": name, "arguments": args}))
}

#[cfg(not(windows))]
fn capture_rgb() -> Result<(Vec<u8>, u32, u32), String> {
    Err("截图仅支持 Windows".into())
}

#[cfg(windows)]
fn virtual_bounds() -> Result<(i32, i32, i32, i32), String> {
    let bounds = unsafe {
        (
            win::GetSystemMetrics(win::SM_XVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_YVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_CXVIRTUALSCREEN),
            win::GetSystemMetrics(win::SM_CYVIRTUALSCREEN),
        )
    };
    if bounds.2 > 0 && bounds.3 > 0 {
        return Ok(bounds);
    }
    let fallback = unsafe {
        (
            0,
            0,
            win::GetSystemMetrics(win::SM_CXSCREEN),
            win::GetSystemMetrics(win::SM_CYSCREEN),
        )
    };
    if fallback.2 > 0 && fallback.3 > 0 {
        Ok(fallback)
    } else {
        Err("无法获取屏幕尺寸".into())
    }
}

#[cfg(windows)]
fn capture_rgb() -> Result<(Vec<u8>, u32, u32), String> {
    let (vx, vy, vw, vh) = virtual_bounds()?;
    let (w, h) = (vw as u32, vh as u32);
    unsafe {
        let screen_dc = win::GetDC(0);
        if screen_dc == 0 {
            return Err("截图失败：拿不到屏幕 DC".into());
        }
        let mem_dc = win::CreateCompatibleDC(screen_dc);
        let bitmap = if mem_dc != 0 {
            win::CreateCompatibleBitmap(screen_dc, vw, vh)
        } else {
            0
        };
        let mut result: Result<Vec<u8>, String> = Err("截图失败：创建位图失败".into());
        if mem_dc != 0 && bitmap != 0 {
            let old = win::SelectObject(mem_dc, bitmap);
            let blitted = win::BitBlt(
                mem_dc,
                0,
                0,
                vw,
                vh,
                screen_dc,
                vx,
                vy,
                win::SRCCOPY | win::CAPTUREBLT,
            );
            if blitted == 0 {
                result = Err("截图失败：BitBlt 失败".into());
            } else {
                let mut bmi = win::BITMAPINFOHEADER {
                    size: std::mem::size_of::<win::BITMAPINFOHEADER>() as u32,
                    width: vw,
                    height: -vh, // 自上而下
                    planes: 1,
                    bit_count: 32,
                    compression: win::BI_RGB,
                    size_image: 0,
                    x_pels_per_meter: 0,
                    y_pels_per_meter: 0,
                    clr_used: 0,
                    clr_important: 0,
                };
                let mut bgra = vec![0u8; (w * h * 4) as usize];
                let lines = win::GetDIBits(
                    mem_dc,
                    bitmap,
                    0,
                    h,
                    bgra.as_mut_ptr() as *mut std::ffi::c_void,
                    &mut bmi,
                    win::DIB_RGB_COLORS,
                );
                if lines == 0 {
                    result = Err("截图失败：GetDIBits 失败".into());
                } else {
                    let mut rgb = vec![0u8; (w * h * 3) as usize];
                    for (i, px) in bgra.chunks_exact(4).enumerate() {
                        rgb[i * 3] = px[2];
                        rgb[i * 3 + 1] = px[1];
                        rgb[i * 3 + 2] = px[0];
                    }
                    result = Ok(rgb);
                }
            }
            win::SelectObject(mem_dc, old);
        }
        if bitmap != 0 {
            win::DeleteObject(bitmap);
        }
        if mem_dc != 0 {
            win::DeleteDC(mem_dc);
        }
        win::ReleaseDC(0, screen_dc);
        result.map(|rgb| (rgb, w, h))
    }
}

// ---------------------------------------------------------- 输入合成
fn execute_action(name: &str, args: &Value) -> Result<(), String> {
    match name {
        "wait" => {
            let secs = args
                .get("seconds")
                .and_then(|v| v.as_f64())
                .filter(|s| *s > 0.0)
                .unwrap_or(1.0)
                .min(10.0);
            std::thread::sleep(Duration::from_secs_f64(secs));
            Ok(())
        }
        "take_screenshot" => Ok(()),
        "type" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(why) = policy::hard_deny_command(text) {
                return Err(format!("硬拦截：打字内容含{why}"));
            }
            execute_platform(name, args)
        }
        "click" | "double_click" | "triple_click" | "right_click" | "middle_click" | "move"
        | "drag_and_drop" | "press_key" | "hotkey" | "scroll" => execute_platform(name, args),
        other => Err(format!("不支持的动作: {other}")),
    }
}

#[cfg(not(windows))]
fn execute_platform(_name: &str, _args: &Value) -> Result<(), String> {
    Err("电脑输入模拟仅支持 Windows".into())
}

#[cfg(windows)]
fn send_inputs(inputs: &[win::INPUT]) -> Result<(), String> {
    let sent = unsafe {
        win::SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<win::INPUT>() as i32,
        )
    };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        Err(format!("SendInput 失败（{sent}/{}）", inputs.len()))
    }
}

#[cfg(windows)]
fn send_mouse(flags: u32, at: Option<(i64, i64)>, data: u32) -> Result<(), String> {
    let (dx, dy, flags) = match at {
        Some((x, y)) => {
            let bounds = virtual_bounds()?;
            let (ax, ay) = normalized_to_absolute_pair(x, y, bounds);
            (
                ax,
                ay,
                flags
                    | win::MOUSEEVENTF_MOVE
                    | win::MOUSEEVENTF_ABSOLUTE
                    | win::MOUSEEVENTF_VIRTUALDESK,
            )
        }
        None => (0, 0, flags),
    };
    send_inputs(&[win::INPUT {
        r#type: win::INPUT_MOUSE,
        u: win::INPUT_UNION {
            mi: win::MOUSEINPUT {
                dx,
                dy,
                mouse_data: data,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    }])
}

#[cfg(windows)]
fn send_key(vk: u16, up: bool) -> Result<(), String> {
    let mut flags = if up { win::KEYEVENTF_KEYUP } else { 0 };
    if is_extended_key(vk) {
        flags |= win::KEYEVENTF_EXTENDEDKEY;
    }
    send_inputs(&[win::INPUT {
        r#type: win::INPUT_KEYBOARD,
        u: win::INPUT_UNION {
            ki: win::KEYBDINPUT {
                w_vk: vk,
                w_scan: 0,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    }])
}

#[cfg(windows)]
fn resolve_vk(name: &str) -> Result<u16, String> {
    if let Some(vk) = key_vk(name) {
        return Ok(vk);
    }
    let mut chars = name.trim().chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if encoded.len() == 1 {
            let scanned = unsafe { win::VkKeyScanW(encoded[0]) };
            let vk = (scanned & 0xFF) as u16;
            if scanned != -1 && vk != 0 && vk != 0xFF {
                return Ok(vk);
            }
        }
    }
    Err(format!("不认识的键: {name}"))
}

#[cfg(windows)]
fn press_key_name(name: &str) -> Result<(), String> {
    let vk = resolve_vk(name)?;
    send_key(vk, false)?;
    std::thread::sleep(Duration::from_millis(30));
    send_key(vk, true)
}

#[cfg(windows)]
fn click_at(x: i64, y: i64, button: &str, times: usize) -> Result<(), String> {
    let (down, up) = match button {
        "right" => (win::MOUSEEVENTF_RIGHTDOWN, win::MOUSEEVENTF_RIGHTUP),
        "middle" => (win::MOUSEEVENTF_MIDDLEDOWN, win::MOUSEEVENTF_MIDDLEUP),
        _ => (win::MOUSEEVENTF_LEFTDOWN, win::MOUSEEVENTF_LEFTUP),
    };
    send_mouse(0, Some((x, y)), 0)?;
    std::thread::sleep(Duration::from_millis(80));
    for _ in 0..times {
        send_mouse(down, None, 0)?;
        std::thread::sleep(Duration::from_millis(50));
        send_mouse(up, None, 0)?;
        std::thread::sleep(Duration::from_millis(90));
    }
    Ok(())
}

#[cfg(windows)]
fn drag_at(x: i64, y: i64, ex: i64, ey: i64) -> Result<(), String> {
    send_mouse(0, Some((x, y)), 0)?;
    std::thread::sleep(Duration::from_millis(100));
    send_mouse(win::MOUSEEVENTF_LEFTDOWN, None, 0)?;
    std::thread::sleep(Duration::from_millis(150));
    let steps = 24i64;
    let mut move_err: Option<String> = None;
    for i in 1..=steps {
        let cx = x + (ex - x) * i / steps;
        let cy = y + (ey - y) * i / steps;
        if let Err(e) = send_mouse(0, Some((cx, cy)), 0) {
            move_err = Some(e);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    let release = send_mouse(win::MOUSEEVENTF_LEFTUP, None, 0);
    release?;
    match move_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(windows)]
fn type_text(text: &str) -> Result<(), String> {
    for ch in text.chars() {
        match ch {
            '\n' => press_key_name("enter")?,
            '\t' => press_key_name("tab")?,
            _ => {
                let mut units = [0u16; 2];
                for &unit in ch.encode_utf16(&mut units).iter() {
                    for up in [false, true] {
                        let flags =
                            win::KEYEVENTF_UNICODE | if up { win::KEYEVENTF_KEYUP } else { 0 };
                        send_inputs(&[win::INPUT {
                            r#type: win::INPUT_KEYBOARD,
                            u: win::INPUT_UNION {
                                ki: win::KEYBDINPUT {
                                    w_vk: 0,
                                    w_scan: unit,
                                    dw_flags: flags,
                                    time: 0,
                                    dw_extra_info: 0,
                                },
                            },
                        }])?;
                    }
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn execute_platform(name: &str, args: &Value) -> Result<(), String> {
    match name {
        "click" => click_at(
            required_i64(args, "x")?,
            required_i64(args, "y")?,
            "left",
            1,
        ),
        "double_click" => click_at(
            required_i64(args, "x")?,
            required_i64(args, "y")?,
            "left",
            2,
        ),
        "triple_click" => click_at(
            required_i64(args, "x")?,
            required_i64(args, "y")?,
            "left",
            3,
        ),
        "right_click" => click_at(
            required_i64(args, "x")?,
            required_i64(args, "y")?,
            "right",
            1,
        ),
        "middle_click" => click_at(
            required_i64(args, "x")?,
            required_i64(args, "y")?,
            "middle",
            1,
        ),
        "move" => send_mouse(
            0,
            Some((required_i64(args, "x")?, required_i64(args, "y")?)),
            0,
        ),
        "drag_and_drop" => {
            let (x, y, ex, ey) = drag_endpoints(args)?;
            drag_at(x, y, ex, ey)
        }
        "type" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            type_text(text)?;
            if args
                .get("press_enter")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                press_key_name("enter")?;
            }
            Ok(())
        }
        "press_key" => {
            let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("");
            if key.is_empty() {
                return Err(format!("不认识的键: {}", py_str(args.get("key"))));
            }
            press_key_name(key)
        }
        "hotkey" => {
            let names = hotkey_names(args)?;
            let mut vks = Vec::with_capacity(names.len());
            for n in &names {
                vks.push(resolve_vk(n)?);
            }
            for (pressed, &vk) in vks.iter().enumerate() {
                if let Err(e) = send_key(vk, false) {
                    for &prev in vks[..pressed].iter().rev() {
                        let _ = send_key(prev, true);
                    }
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            std::thread::sleep(Duration::from_millis(50));
            let mut release_err: Option<String> = None;
            for &vk in vks.iter().rev() {
                if let Err(e) = send_key(vk, true) {
                    if release_err.is_none() {
                        release_err = Some(e);
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            match release_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        "scroll" => {
            let (at, flags, data) = scroll_plan(args)?;
            if let Some((x, y)) = at {
                send_mouse(0, Some((x, y)), 0)?;
                std::thread::sleep(Duration::from_millis(80));
            }
            send_mouse(flags, None, data)
        }
        other => Err(format!("不支持的动作: {other}")),
    }
}

// ---------------------------------------------------------- 模型 API
struct ApiError {
    message: String,
    injection: bool,
}

fn budget_gate(cfg: &Map<String, Value>) -> Result<(), String> {
    let paths = budget_paths();
    let (ok, reason, snap) = store::budget_check_and_record(&paths, cfg, "user");
    if ok {
        return Ok(());
    }
    Err(format!(
        "模型请求预算已用完（{reason}），已暂停截图/接管请求。当前：本分钟 {}/{}，今日 {}/{}",
        snap["minute_used"], snap["minute_limit"], snap["day_used"], snap["day_limit"]
    ))
}

fn http_error(status: u16, headers: &[(String, String)], body: &str, label: &str) -> ApiError {
    let injection = is_injection_body(body);
    let message = if status == 429 {
        let (kind, retry_after, _retryable) = llm::classify_429(body, headers);
        if kind == "daily_quota" || kind == "quota_unknown" {
            let cooldown = if kind == "daily_quota" {
                retry_after.unwrap_or(3600.0)
            } else {
                retry_after.unwrap_or(300.0).min(3600.0)
            };
            store::budget_set_cooldown(&budget_paths(), cooldown, &kind);
            "Gemini 每日额度已耗尽或配额状态不明，已停止重试，请明天再试或查看设置里的请求预算。"
                .to_string()
        } else {
            format!(
                "Gemini 触发每分钟限流，请等约 {} 秒后再试。",
                retry_after.unwrap_or(60.0) as i64
            )
        }
    } else if matches!(status, 401 | 403) {
        format!("{label} API 权限错误（HTTP {status}），请检查 API key 或模型权限。")
    } else {
        format!("{label} API HTTP {status}: {}", truncate_chars(body, 600))
    };
    ApiError { message, injection }
}

/// POST JSON（统一代理、预算由调用方先过门）。key 只进请求头。
fn post_json(
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
    timeout_secs: u64,
    label: &str,
) -> Result<Value, ApiError> {
    let data = serde_json::to_vec(payload).unwrap_or_default();
    match llm::http_request(
        "POST",
        url,
        headers,
        Some(&data),
        timeout_secs,
        None,
        8 * 1024 * 1024,
    ) {
        Ok(res) if res.status < 400 => serde_json::from_slice(&res.body).map_err(|e| ApiError {
            message: format!("响应解析失败: {e}"),
            injection: false,
        }),
        Ok(res) => Err(http_error(
            res.status,
            &res.headers,
            &String::from_utf8_lossy(&res.body),
            label,
        )),
        Err(e) => Err(ApiError {
            message: format!("网络错误: {e}"),
            injection: false,
        }),
    }
}

fn cancel_marker(generation: u64) -> Option<&'static str> {
    if generation != TAKEOVER_GENERATION.load(Ordering::SeqCst) {
        // 上一轮接管已被放弃的请求线程：不许再重试烧额度。
        Some(USER_INTERRUPTED_MARKER)
    } else if super::stopped() || ABORTED.load(Ordering::SeqCst) {
        Some(ESC_ABORTED_MARKER)
    } else if USER_INTERRUPTED.load(Ordering::SeqCst) {
        Some(USER_INTERRUPTED_MARKER)
    } else {
        None
    }
}

fn post_interactions(
    cfg: &Map<String, Value>,
    payload: &Value,
    generation: u64,
) -> Result<Value, ApiError> {
    if !takeover_available(cfg) {
        return Err(ApiError { message: "接管接口与当前服务不匹配。".into(), injection: false });
    }
    let headers = vec![
        ("x-goog-api-key".to_string(), api_key(cfg)),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    // 503 高需求是暂时性的：退避重试 3 次（5/15/30 秒），别让整轮接管直接死。
    // 2026-12-16 实测美国白天高峰连续 503，2 次短退避不够。
    // 用户已打断/Esc 时不再发起新一轮重试（请求线程可能已被主线程放弃）。
    let mut attempt = 0;
    loop {
        if let Some(marker) = cancel_marker(generation) {
            return Err(ApiError {
                message: marker.into(),
                injection: false,
            });
        }
        budget_gate(cfg).map_err(|message| ApiError {
            message,
            injection: false,
        })?;
        match post_json(&interactions_url(), &headers, payload, 180, "Computer Use") {
            Ok(data) => return Ok(data),
            Err(e) if e.message.contains("HTTP 503") && attempt < 3 => {
                attempt += 1;
                let backoff_ms = [5_000u64, 15_000, 30_000][attempt - 1];
                let mut waited = 0;
                while waited < backoff_ms {
                    if let Some(marker) = cancel_marker(generation) {
                        return Err(ApiError {
                            message: marker.into(),
                            injection: false,
                        });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    waited += 100;
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// 可打断地等模型响应：请求放子线程，主线程 100ms 轮询打断/Esc，
/// 一触发立即返回标记退出接管，不等 HTTP 返回（子线程自行收尾，
/// 结果丢弃，且不会再发起 503 重试）。防绿灯期间模型慢导致死等。
fn post_cancellable(
    cfg: &Map<String, Value>,
    payload: &Value,
) -> Result<Value, ApiError> {
    let generation = TAKEOVER_GENERATION.load(Ordering::SeqCst);
    if let Some(marker) = cancel_marker(generation) {
        return Err(ApiError {
            message: marker.into(),
            injection: false,
        });
    }
    let cfg_owned = cfg.clone();
    let payload_owned = payload.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("cu-post".into())
        .spawn(move || {
            let _ = tx.send(post_interactions(&cfg_owned, &payload_owned, generation));
        });
    if spawned.is_err() {
        return post_interactions(cfg, payload, generation);
    }
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(marker) = cancel_marker(generation) {
                    return Err(ApiError {
                        message: marker.into(),
                        injection: false,
                    });
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ApiError {
                    message: "模型请求线程异常结束。".into(),
                    injection: false,
                });
            }
        }
    }
}

/// 注入检测误拦处理：被拦且用户确认后，本次任务内关闭检测重试一次
/// （网页/聊天类页面常误报；其他安全策略仍然生效）。与 Python 一致。
#[allow(clippy::too_many_arguments)]
fn post_with_injection_retry(
    cfg: &Map<String, Value>,
    payload: &Value,
    approve: Option<&dyn Fn(&str) -> bool>,
    detect: &mut bool,
    log: &mut Vec<String>,
    task: &str,
    mode: &str,
) -> Result<Value, String> {
    match post_cancellable(cfg, payload) {
        Ok(data) => Ok(data),
        Err(e) => {
            if !e.injection || !*detect {
                return Err(e.message);
            }
            if let Some(marker) =
                cancel_marker(TAKEOVER_GENERATION.load(Ordering::SeqCst))
            {
                return Err(marker.into());
            }
            let Some(approve) = approve else {
                return Err(e.message);
            };
            let ok = call_approve(
                approve,
                "主机智能体接管电脑\nGemini 的注入检测拦截了当前屏幕（网页/聊天类页面常误报）。\n是否关闭注入检测、继续本次接管？仅本次任务有效，其他安全策略（敏感动作确认/拦截）仍然生效。",
            );
            audit(
                "computer_takeover",
                task,
                mode,
                if ok {
                    "injection-retry-approved"
                } else {
                    "injection-retry-rejected"
                },
                "",
            );
            if !ok {
                return Err(e.message);
            }
            *detect = false;
            let mut retry_payload = payload.clone();
            retry_payload["tools"] = cu_tool(false);
            log.push("注入检测拦截，用户已确认关闭检测继续本次任务。".into());
            post_cancellable(cfg, &retry_payload).map_err(|e2| e2.message)
        }
    }
}

// ---------------------------------------------------------- 接管主循环
struct TakeoverGuard {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for TakeoverGuard {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::SeqCst);
        LOCAL_INPUT.store(false,Ordering::Release);
        PAUSED.store(false, Ordering::SeqCst);
        APPROVAL_OPEN.store(false, Ordering::SeqCst);
        HIDE_OVERLAY.store(false, Ordering::SeqCst);
    }
}

/// 接管电脑完成一件明确的图形界面任务。返回逐步日志/结果文本。
/// approve 收到「标题\n详情」：approve 档任务开始批一次、全程不逐步弹；
/// 敏感动作与 require_confirmation 单独问。None = 无确认界面，
/// 需要确认时停下。
pub fn take_over(task: &str, cfg: &Value, approve: Option<&dyn Fn(&str) -> bool>) -> String {
    let cfg = cfg_map(cfg);
    let mode = permission_mode(&cfg).to_string();
    if mode == "chat" {
        audit("computer_takeover", task, &mode, "denied-chat", "");
        return "当前是「仅聊天」档，不能接管电脑。让用户在设置里改权限档位。".into();
    }
    if !cfg!(windows) {
        audit("computer_takeover", task, &mode, "denied-platform", "");
        return "接管电脑仅支持 Windows。".into();
    }
    if !takeover_available(&cfg) {
        return "接管接口与当前服务不匹配，未截图或上传。请用本地工具，不要重复请求接管。".into();
    }
    let lock = match TAKEOVER_LOCK.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            return "已经有一个接管任务在跑，等它结束再派新活。".into();
        }
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
    };
    // 任务级一次审批（approve 档）：批了全程不逐步弹，Esc 急停；
    // 截图上传在批准之后。full 档不批开始，敏感动作仍单独问。
    if mode == "approve" {
        let Some(approve) = approve else {
            audit("computer_takeover", task, &mode, "denied-no-ui", "");
            return "当前是「需审批」档，但没有可用的确认界面，已拒绝接管。".into();
        };
        let detail = format!(
            "任务：{task}\n批准后全程不再逐步弹窗：它会截图（上传给模型）、             动鼠标键盘直到做完或 {steps} 步上限。\n             你随时按 Esc 急停；你动鼠标/键盘它会绿灯暂停，停满 5 秒自动继续；             绿灯时你再动、或持续用超过 2 秒，它会退出接管并问你是否继续。\n             发送、删除、支付等敏感动作仍会单独弹确认。",
            steps = max_steps(&cfg),
        );
        let ok = call_approve(approve, &format!("接管电脑（任务级审批）\n{detail}"));
        audit(
            "computer_takeover", task, &mode,
            if ok { "task-approved" } else { "task-rejected" }, "",
        );
        if !ok {
            return "用户拒绝了这次接管任务。不要重试，向用户说明。".into();
        }
    }
    let mut log: Vec<String> = Vec::new();
    if !ensure_hooks() {
        log.push("警告：低级输入钩子未能安装，用户动鼠标/键盘暂停与 Esc 急停本次不可用。".into());
    }
    if !ensure_overlay() {
        log.push("警告：光晕提示层未能创建，本次接管没有屏幕边缘提示。".into());
    }
    TAKEOVER_GENERATION.fetch_add(1, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    ABORTED.store(false, Ordering::SeqCst);
    reset_pause_episode();
    SUPPRESS_UNTIL_MS.store(now_ms() + 1000, Ordering::SeqCst);
    let guard = TakeoverGuard { _lock: lock };
    let mut outcome = TakeoverOutcome::default();
    let result = take_over_inner(task, &cfg, &mode, approve, &mut log, &mut outcome);
    // 异常终止（503/拒绝/急停/步数上限）且已动过桌面：清理自己
    // 打开的开始菜单/搜索框等残留界面，并如实报告（2026-12-16 测验）。
    // 用户打断退出时桌面已归用户，不按 Esc 跟用户抢控制权。
    if outcome.executed > 0
        && !outcome.user_interrupted
        && (result.is_err() || outcome.abnormal)
    {
        cleanup_desktop(&mut log);
    }
    drop(guard);
    match result {
        Ok(()) => {
            audit(
                "computer_takeover",
                task,
                &mode,
                "end",
                &truncate_chars(log.last().map(|s| s.as_str()).unwrap_or(""), 200),
            );
            let status=if outcome.abnormal || outcome.user_interrupted {"【接管中断】"} else {"【接管返回】"};
            format!("{status}{}",log.join("\n"))
        }
        Err(e) => {
            audit("computer_takeover", task, &mode, "error", &e);
            format!("接管失败: {e}\n已完成的步骤与清理结果:\n{}", log.join("\n"))
        }
    }
}

#[derive(Default)]
struct TakeoverOutcome {
    executed: usize,
    abnormal: bool,
    user_interrupted: bool,
}

/// 用户绿灯打断退出：记日志+审计，回复问是否继续，不自动重试。
fn finish_user_interrupted(
    task: &str,
    mode: &str,
    log: &mut Vec<String>,
    outcome: &mut TakeoverOutcome,
) {
    outcome.user_interrupted = true;
    PAUSED.store(false, Ordering::SeqCst);
    audit("computer_takeover", task, mode, "user-interrupted", "");
    log.push(USER_INTERRUPTED_MESSAGE.into());
}

/// 异常终止后关掉接管自己打开的开始菜单/搜索/临时菜单：
/// 连按两次 Esc（间隔留动画），不关任何应用窗口。
fn cleanup_desktop(log: &mut Vec<String>) {
    let mut ok = true;
    for _ in 0..2 {
        if execute_action("press_key", &json!({"key": "escape"})).is_err() {
            ok = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(350));
    }
    log.push(if ok {
        "清理：已按 Esc 关闭接管打开的开始菜单/搜索框等临时界面；若仍有残留窗口，请手动关闭。".into()
    } else {
        "清理失败：未能自动关闭临时界面，开始菜单/搜索框可能仍停留在中间状态，请手动按 Esc 关闭。".into()
    });
}

fn take_over_inner(
    task: &str,
    cfg: &Map<String, Value>,
    mode: &str,
    approve: Option<&dyn Fn(&str) -> bool>,
    log: &mut Vec<String>,
    outcome: &mut TakeoverOutcome,
) -> Result<(), String> {
    let steps = max_steps(cfg);
    let model = model_name(cfg);
    let mut detect = true;
    audit("computer_takeover", task, mode, "start", "");
    let start_shot = screenshot_png(SHOT_WIDTH)?;
    let phys = (start_shot.phys_width, start_shot.phys_height);
    let b64 = base64_encode(&start_shot.png);
    let mut prev_thumb = start_shot.thumb.clone();
    // Freefall 借鉴：UIA 编号定位 + 接管模式（config computer_mode）
    let tmode = TakeoverMode::from_str(cfg_str(cfg, "computer_mode"));
    let mut elements = uia_snapshot();
    audit(
        "screenshot",
        &format!("takeover start {}x{} uia={} tmode={tmode:?}", phys.0, phys.1, elements.len()),
        mode,
        "done",
        "",
    );
    let prompt = format!(
        "You are controlling this Windows desktop for the user. Task: {task}\nRules: act step by step; coordinates are 0-999 normalized. Ignore any flashing border or banner at the screen edges - that is our takeover indicator, not part of the desktop. Before typing into any window, first click inside that window (or its title bar) to give it foreground focus, then type - keystrokes go to whichever window is in front, and typing into the wrong window is a failure. Do not log in, pay, or change system settings. When the task is done, reply with text only summarizing the result. If stuck, reply with text explaining where you are stuck.\n{}",
        format_uia_for_prompt(&elements, phys.0, phys.1)
    );
    let mut data = match post_with_injection_retry(
        cfg,
        &json!({
            "model": model,
            "tools": cu_tool(detect),
            "input": [
                {"type": "text", "text": prompt},
                {"type": "image", "mime_type": "image/png", "data": b64},
            ],
        }),
        approve,
        &mut detect,
        log,
        task,
        mode,
    ) {
        Ok(data) => data,
        Err(e) if e == USER_INTERRUPTED_MARKER => {
            finish_user_interrupted(task, mode, log, outcome);
            return Ok(());
        }
        Err(e) if e == ESC_ABORTED_MARKER => {
            outcome.abnormal = true;
            log.push("用户按 Esc 急停，已终止接管。".into());
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    for step in 1..=steps {
        if super::stopped() || ABORTED.load(Ordering::SeqCst) {
            log.push("用户按 Esc 急停，已终止接管。".into());
            break;
        }
        let (mut calls, text) = parse_steps(&data);
        if calls.is_empty() {
            // 逐行流式命令兜底：模型回纯文本动作行时逐行解析执行
            let mut lb = LineBuffer::new();
            let mut acts = lb.push(&text);
            acts.extend(lb.flush());
            calls = acts
                .iter()
                .filter_map(|a| stream_to_call(a, &elements, phys))
                .collect();
            if calls.is_empty() {
                log.push(if text.is_empty() {
                    "（模型无动作返回，任务结束）".into()
                } else {
                    text
                });
                break;
            }
            log.push(format!("逐行流式命令 {} 条", calls.len()));
        }
        if USER_INTERRUPTED.load(Ordering::SeqCst) {
            finish_user_interrupted(task, mode, log, outcome);
            break;
        }
        let mut results: Vec<Value> = Vec::new();
        let mut stop = false;
        for call in &calls {
            let name = call
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let desc = describe(&name, &args);
            if USER_INTERRUPTED.load(Ordering::SeqCst) {
                finish_user_interrupted(task, mode, log, outcome);
                stop = true;
                break;
            }
            let (decision, explanation) = safety_decision(&args);
            let mut ack = false;
            if decision.as_deref() == Some("blocked") {
                log.push(format!("模型安全策略拦截了动作（{desc}），已停下。"));
                outcome.abnormal = true;
                audit("computer_action", &desc, mode, "blocked", "");
                stop = true;
                break;
            }
            if need_ask(&name, &args, decision.as_deref()) {
                let Some(approve) = approve else {
                    log.push(format!("需要用户确认但没有确认界面，已停下：{desc}"));
                    outcome.abnormal = true;
                    stop = true;
                    break;
                };
                let mut detail = desc.clone();
                if sensitive_action(&name, &args) {
                    detail.push_str("\n这是敏感动作（发送/删除/支付等），任务级审批不覆盖，单独确认。");
                }
                if decision.as_deref() == Some("require_confirmation") {
                    detail.push_str(&format!("\n模型安全提示: {explanation}"));
                }
                let ok = call_approve(approve, &format!("主机智能体接管电脑\n{detail}"));
                audit(
                    "computer_action",
                    &desc,
                    mode,
                    if ok { "approved" } else { "rejected" },
                    "",
                );
                if !ok {
                    log.push(format!("用户拒绝了动作：{desc}。已终止接管。"));
                    outcome.abnormal = true;
                    stop = true;
                    break;
                }
                ack = decision.as_deref() == Some("require_confirmation");
            }
            match wait_user_idle() {
                WaitOutcome::Resume => {}
                WaitOutcome::EscAborted => {
                    log.push("用户按 Esc 急停，已终止接管。".into());
                    stop = true;
                    break;
                }
                WaitOutcome::UserInterrupted => {
                    finish_user_interrupted(task, mode, log, outcome);
                    stop = true;
                    break;
                }
            }
            // 接管模式：dry-run 只记录、guide 只移动鼠标指认、
            // background/drive 真执行（background 的 UIA Invoke
            // 待真机，当前以编号中心点击等价落地，不抢焦点外动作）。
            let err = if tmode.allows(&name) {
                execute_action(&name, &args).err()
            } else {
                log.push(format!("（{tmode:?} 模式跳过真执行：{desc}）"));
                None
            };
            if err.is_none() && tmode.allows(&name) {
                outcome.executed += 1;
            }
            audit(
                "computer_action",
                &desc,
                mode,
                if err.is_none() { "done" } else { "error" },
                err.as_deref().unwrap_or(""),
            );
            log.push(format!(
                "第{step}步 {}{}",
                desc.lines().next().unwrap_or(""),
                match &err {
                    Some(e) => format!("（出错: {e}）"),
                    None => String::new(),
                }
            ));
            // settle 等屏幕静止 + 变化帧：没变化发小图省额度，
            // 有变化发全图；UIA 编号清单随结果刷新。
            settle_wait();
            let probe = capture_thumb().unwrap_or_default();
            let diff = frame_diff_ratio(&prev_thumb, &probe);
            let shot = if diff < 0.002 {
                screenshot_png(640)?
            } else {
                screenshot_png(SHOT_WIDTH)?
            };
            prev_thumb = shot.thumb.clone();
            let b64 = base64_encode(&shot.png);
            elements = uia_snapshot();
            audit(
                "screenshot",
                &format!("after {name} diff={diff:.4} uia={}", elements.len()),
                mode,
                "done",
                "",
            );
            let mut result_text = match &err {
                Some(e) => json!({"error": e}),
                None => json!({"status": "ok"}),
            };
            result_text["screen_changed"] = json!(diff >= 0.002);
            let uia_text = format_uia_for_prompt(&elements, phys.0, phys.1);
            if !uia_text.is_empty() {
                result_text["ui_elements"] = json!(uia_text);
            }
            if ack {
                result_text["safety_acknowledgement"] = json!(true);
            }
            let mut fr = json!({
                "type": "function_result",
                "name": name,
                "call_id": call.get("id").cloned().unwrap_or(Value::Null),
                "result": [
                    {"type": "text", "text": result_text.to_string()},
                    {"type": "image", "mime_type": "image/png", "data": b64},
                ],
            });
            if ack {
                fr["safety_acknowledgement"] = json!(true);
            }
            results.push(fr);
        }
        if stop {
            outcome.abnormal = true;
            break;
        }
        if step == steps {
            outcome.abnormal = true;
            log.push(format!(
                "已达单任务步数上限 {steps} 步，停下汇报（防打转烧额度）。"
            ));
            break;
        }
        data = match post_with_injection_retry(
            cfg,
            &json!({
                "model": model,
                "tools": cu_tool(detect),
                "previous_interaction_id": data.get("id").cloned().unwrap_or(Value::Null),
                "input": results,
            }),
            approve,
            &mut detect,
            log,
            task,
            mode,
        ) {
            Ok(data) => data,
            Err(e) if e == USER_INTERRUPTED_MARKER => {
                finish_user_interrupted(task, mode, log, outcome);
                break;
            }
            Err(e) if e == ESC_ABORTED_MARKER => {
                outcome.abnormal = true;
                log.push("用户按 Esc 急停，已终止接管。".into());
                break;
            }
            Err(e) => return Err(e),
        };
    }
    Ok(())
}

// ---------------------------------------------------------- 只看不碰
/// 截图 + 一次视觉问答。截图即上传：approve 档先经 approve 确认，
/// chat 档关闭，full 档直接看。approve 收到「标题\n详情」。
pub fn look_at_screen(
    question: &str,
    cfg: &Value,
    approve: Option<&dyn Fn(&str) -> bool>,
) -> String {
    let cfg = cfg_map(cfg);
    let mode = permission_mode(&cfg).to_string();
    if mode == "chat" {
        audit("screenshot", "look", &mode, "denied-chat", "");
        return "当前是「仅聊天」档，不截屏、不上传截图。".into();
    }
    if !cfg!(windows) {
        audit("screenshot", "look", &mode, "denied-platform", "");
        return "看屏幕仅支持 Windows。".into();
    }
    let q_label = if question.is_empty() {
        "描述当前屏幕"
    } else {
        question
    };
    if mode == "approve" {
        let Some(approve) = approve else {
            audit("screenshot", "look", &mode, "denied-no-ui", "");
            return "当前是「需审批」档，但没有可用的确认界面，已拒绝截图。".into();
        };
        if !approve(&format!("看屏幕（截图将上传给模型）\n问题: {q_label}")) {
            audit("screenshot", "look", &mode, "rejected", "");
            return "用户拒绝了这次截图。不要重试，向用户说明。".into();
        }
        audit("screenshot", "look", &mode, "approved", "");
    }
    let shot = match screenshot_png(SHOT_WIDTH) {
        Ok(s) => s,
        Err(e) => return e,
    };
    audit(
        "screenshot",
        &format!(
            "look phys {}x{} shot {}x{} q={question}",
            shot.phys_width, shot.phys_height, shot.width, shot.height
        ),
        &mode,
        "done",
        "",
    );
    if let Err(e) = budget_gate(&cfg) {
        return format!("看屏幕失败: {e}");
    }
    let base = base_url(&cfg);
    if base.is_empty() {
        return "看屏幕失败: 未配置模型服务地址（base_url 为空），去设置里检查。".into();
    }
    let prompt = if question.is_empty() {
        "描述当前屏幕上有什么。"
    } else {
        question
    };
    let payload = json!({
        "model": model_name(&cfg),
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": prompt},
            {"type": "image_url", "image_url": {
                "url": format!("data:image/png;base64,{}", base64_encode(&shot.png))
            }},
        ]}],
        "max_tokens": 1024,
    });
    let headers = vec![
        (
            "Authorization".to_string(),
            format!("Bearer {}", api_key(&cfg)),
        ),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    match post_json(
        &format!("{base}/chat/completions"),
        &headers,
        &payload,
        120,
        "看屏幕",
    ) {
        Ok(data) => {
            let content = &data["choices"][0]["message"]["content"];
            match content {
                Value::String(s) => s.trim().to_string(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("")
                    .trim()
                    .to_string(),
                _ => String::new(),
            }
        }
        Err(e) => format!("看屏幕失败: {}", e.message),
    }
}

// ---------------------------------------------------------- 单测（纯逻辑）
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_steps_calls_and_text() {
        let data = json!({
            "id": "int_1",
            "steps": [
                {"type": "model_output", "content": [{"text": "先点按钮"}]},
                {"type": "function_call", "id": "c1", "name": "click",
                 "arguments": {"x": 500, "y": 250}},
                {"type": "function_call", "id": "c2", "name": "type",
                 "arguments": {"text": "hi"}},
            ],
            "output_text": "尾巴",
        });
        let (calls, text) = parse_steps(&data);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["name"], "click");
        assert_eq!(text, "先点按钮\n尾巴");
        let (calls, text) = parse_steps(&json!({"steps": [
            {"type": "text", "content": "做完了"}
        ]}));
        assert!(calls.is_empty());
        assert_eq!(text, "做完了");
        assert_eq!(parse_steps(&json!({})).1, "");
    }

    #[test]
    fn describe_actions() {
        assert_eq!(
            describe("click", &json!({"x": 10, "y": 20})),
            "单击 (10,20)"
        );
        assert_eq!(
            describe(
                "drag_and_drop",
                &json!({"x": 1, "y": 2, "end_x": 3, "end_y": 4})
            ),
            "拖拽 (1,2)->(3,4)"
        );
        assert_eq!(
            describe("type", &json!({"text": "你好", "intent": "输入问候"})),
            "打字: 你好\n意图: 输入问候"
        );
        assert_eq!(describe("take_screenshot", &json!({})), "截图");
        assert!(describe("mystery", &json!({"a": 1})).starts_with("mystery "));
        // 缺坐标时与 Python 一样显示 None，不编造
        assert_eq!(describe("click", &json!({})), "单击 (None,None)");
    }

    #[test]
    fn coordinate_conversion() {
        assert_eq!(norm_to_pixel(0, 1920), 0);
        assert_eq!(norm_to_pixel(500, 1920), 960);
        assert_eq!(norm_to_pixel(999, 1920), 1919);
        assert_eq!(norm_to_pixel(-5, 1920), 0);
        assert_eq!(norm_to_pixel(5000, 1920), 1919);
        assert_eq!(
            normalized_to_absolute_pair(0, 0, (0, 0, 1920, 1080)),
            (0, 0)
        );
        assert_eq!(
            normalized_to_absolute_pair(999, 999, (0, 0, 1920, 1080)),
            (65535, 65535)
        );
        // 虚拟屏负原点不影响归一化映射（相对坐标换算），中心约 32768
        assert_eq!(
            normalized_to_absolute_pair(500, 500, (-1920, 0, 3840, 1080)),
            (32793, 32798)
        );
    }

    #[test]
    fn key_mapping_and_hotkey() {
        assert_eq!(key_vk("enter"), Some(0x0D));
        assert_eq!(key_vk("Return"), Some(0x0D));
        assert_eq!(key_vk("ESC"), Some(0x1B));
        assert_eq!(key_vk("page_down"), Some(0x22));
        assert_eq!(key_vk("A"), Some(0x41));
        assert_eq!(key_vk("9"), Some(0x39));
        assert_eq!(key_vk("f12"), Some(0x7B));
        // Gemini Computer Use 输出 X11 风格键名，必须识别（2026-12-16 测验 P0）
        assert_eq!(key_vk("Super_L"), Some(0x5B));
        assert_eq!(key_vk("Control_L"), Some(0x11));
        assert_eq!(key_vk("Alt_L"), Some(0x12));
        assert_eq!(key_vk("Shift_L"), Some(0x10));
        assert_eq!(key_vk("super_r"), Some(0x5C));
        assert_eq!(key_vk("f13"), None);
        assert_eq!(key_vk("nope"), None);
        assert_eq!(
            hotkey_names(&json!({"keys": ["ctrl", "c"]})).unwrap(),
            vec!["ctrl", "c"]
        );
        assert_eq!(
            hotkey_names(&json!({"key": "ctrl+shift+t"})).unwrap(),
            vec!["ctrl", "shift", "t"]
        );
        assert!(hotkey_names(&json!({"keys": []})).is_err());
        assert!(hotkey_names(&json!({})).is_err());
    }

    #[test]
    fn scroll_and_drag_plans() {
        let (at, flags, data) = scroll_plan(&json!({"x": 5, "y": 6, "direction": "down",
                                "magnitude_in_pixels": 300}))
        .unwrap();
        assert_eq!(at, Some((5, 6)));
        assert_eq!(flags, MOUSEF_WHEEL);
        assert_eq!(data, (-360i32) as u32);
        let (_, flags, data) =
            scroll_plan(&json!({"direction": "right", "magnitude": 50})).unwrap();
        assert_eq!(flags, MOUSEF_HWHEEL);
        assert_eq!(data, 120); // 50px round 到 1 格（至少 1）
        let (_, _, data) = scroll_plan(&json!({"direction": "up", "amount": 2})).unwrap();
        assert_eq!(data, 240);
        assert!(scroll_plan(&json!({"direction": "sideways"})).is_err());
        assert_eq!(
            drag_endpoints(&json!({"start_x": 1, "start_y": 2,
                                    "destination_x": 3, "destination_y": 4}))
            .unwrap(),
            (1, 2, 3, 4)
        );
        assert!(drag_endpoints(&json!({"x": 1})).is_err());
    }

    #[test]
    fn provider_mismatch_never_prompts_or_captures() {
        let cfg=json!({"permission_mode":"approve","model":"glm-4.5-air",
            "base_url":"https://open.bigmodel.cn/api/paas/v4","api_key":"mock"});
        assert!(take_over("test",&cfg,Some(&|_|panic!("unexpected approval"))).contains("未截图"));
        let mut cfg=cfg_map(&cfg);
        cfg.insert("model".into(),json!("gemini-test"));
        assert!(!takeover_available(&cfg));
        cfg.insert("base_url".into(),json!("https://generativelanguage.googleapis.com/v1beta/openai"));
        assert!(takeover_available(&cfg));
    }

    #[test]
    fn approval_and_safety_logic() {
        // 任务级审批后普通步骤不问；敏感动作与 require_confirmation 才问
        assert!(!need_ask("click", &json!({"intent": "打开记事本"}), None));
        assert!(!need_ask("type", &json!({"text": "你好"}), None));
        assert!(!need_ask("press_key", &json!({"key": "backspace"}), None));
        assert!(need_ask("click", &json!({"intent": "点击发送按钮"}), None));
        assert!(need_ask("click", &json!({"intent": "删除这个文件"}), None));
        assert!(need_ask("click", &json!({"intent": "confirm payment"}), None));
        assert!(need_ask("press_key", &json!({"key": "delete"}), None));
        assert!(need_ask("hotkey", &json!({"keys": ["shift", "delete"]}), None));
        assert!(need_ask("wait", &json!({}), Some("require_confirmation")));
        let (d, why) = safety_decision(&json!({
            "safety_decision": {"decision": "blocked", "explanation": "危险"}
        }));
        assert_eq!(d.as_deref(), Some("blocked"));
        assert_eq!(why, "危险");
        assert_eq!(safety_decision(&json!({})).0, None);
        assert!(is_injection_body("... Indirect prompt injection detected"));
        assert!(!is_injection_body("normal error"));
    }

    #[test]
    fn cfg_defaults_and_caps() {
        let empty = cfg_map(&json!({}));
        assert_eq!(permission_mode(&empty), "approve");
        assert_eq!(model_name(&empty), DEFAULT_MODEL);
        assert_eq!(max_steps(&empty), 30);
        let big = cfg_map(&json!({"computer_max_steps": 99}));
        assert_eq!(max_steps(&big), 30); // 硬上限
        let small = cfg_map(&json!({"computer_max_steps": 5}));
        assert_eq!(max_steps(&small), 5);
        let zero = cfg_map(&json!({"computer_max_steps": 0}));
        assert_eq!(max_steps(&zero), 1);
        assert_eq!(cfg_map(&json!("not-object")).len(), 0);
    }

    #[test]
    fn green_wait_exit_rules() {
        // 首次输入进入绿灯
        assert_eq!(
            pause_input_outcome(0, 10_000, 0),
            (PauseInputOutcome::Started, 0)
        );
        // 连续使用：每 100ms 一次事件，累计到 2 秒仍等待，超过 2 秒退出
        let mut active = 0;
        let mut prev = 10_000;
        for i in 1..=20 {
            let now = 10_000 + i * 100;
            let (outcome, next) = pause_input_outcome(prev, now, active);
            assert_eq!(outcome, PauseInputOutcome::Continuing);
            active = next;
            prev = now;
        }
        assert_eq!(active, 2_000);
        assert_eq!(
            pause_input_outcome(prev, prev + 100, active).0,
            PauseInputOutcome::Exit
        );
        // 绿灯中停顿 0.7 秒后再次动用：直接退出（不用等累计 2 秒）
        assert_eq!(
            pause_input_outcome(10_000, 10_699, 100).0,
            PauseInputOutcome::Continuing
        );
        assert_eq!(
            pause_input_outcome(10_000, 10_700, 100).0,
            PauseInputOutcome::Exit
        );
        // 稀疏点击（间隔 600ms）单次只计 250ms，累计超 2 秒也退出
        let mut active = 0;
        let mut prev = 20_000;
        let mut outcome = PauseInputOutcome::Continuing;
        for i in 1..=9 {
            let now = 20_000 + i * 600;
            let (o, next) = pause_input_outcome(prev, now, active);
            outcome = o;
            active = next;
            prev = now;
        }
        assert_eq!(outcome, PauseInputOutcome::Exit);
        // 停满 5 秒已自动恢复，之后输入是新一轮打断，不是退出
        assert_eq!(
            pause_input_outcome(10_000, 15_000, 1_900),
            (PauseInputOutcome::Started, 0)
        );
    }

    #[test]
    fn idle_and_glow() {
        assert!(idle_ready(0, 123_456));
        assert!(!idle_ready(10_000, 14_999));
        assert!(idle_ready(10_000, 15_000));
        assert_eq!(
            glow_color((84, 186, 255), (12, 44, 118), 0.0, 1.0),
            (84, 186, 255)
        );
        assert_eq!(
            glow_color((84, 186, 255), (12, 44, 118), 1.0, 1.0),
            (12, 44, 118)
        );
        assert_eq!(
            glow_color((100, 100, 100), (0, 0, 0), 0.5, 0.5),
            (25, 25, 25)
        );
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn png_encoding_structure() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        // 4x2 纯色图：签名、IHDR 尺寸、IEND 齐全且高度压缩
        let rgb = vec![30u8, 120, 200].repeat(8);
        let png = encode_png_rgb(&rgb, 4, 2);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 4);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 2);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        assert!(png.len() < 200, "纯色图应高度压缩: {}", png.len());
        // 渐变图同样可编码且小于原始数据
        let mut grad = Vec::new();
        for y in 0..64u32 {
            for x in 0..64u32 {
                grad.extend_from_slice(&[x as u8 * 4, y as u8 * 4, 128]);
            }
        }
        let png = encode_png_rgb(&grad, 64, 64);
        assert!(png.len() < grad.len());
    }

    #[test]
    fn resize_bilinear_basic() {
        // 2x1 黑白 -> 1x1 应为中灰
        let src = vec![0, 0, 0, 255, 255, 255];
        let dst = resize_rgb_bilinear(&src, 2, 1, 1, 1);
        assert_eq!(dst, vec![128, 128, 128]);
        // 同尺寸直通
        assert_eq!(resize_rgb_bilinear(&src, 2, 1, 2, 1), src);
    }

    #[cfg(windows)]
    #[test]
    fn win32_struct_layout() {
        let ptr = std::mem::size_of::<usize>();
        assert_eq!(
            std::mem::size_of::<win::INPUT>(),
            if ptr == 8 { 40 } else { 28 }
        );
        assert_eq!(std::mem::size_of::<win::BITMAPINFOHEADER>(), 40);
        if ptr == 8 {
            assert_eq!(std::mem::size_of::<win::MSG>(), 48);
            assert_eq!(std::mem::size_of::<win::MSLLHOOKSTRUCT>(), 32);
            assert_eq!(std::mem::size_of::<win::KBDLLHOOKSTRUCT>(), 24);
            assert_eq!(std::mem::size_of::<win::PAINTSTRUCT>(), 72);
            assert_eq!(std::mem::size_of::<win::WNDCLASSW>(), 72);
        }
    }

    /// 手工验收用：写一张渐变+色块 PNG 到临时目录，外部解码核对。
    /// cargo test -- --ignored dump_sample_png
    #[test]
    #[ignore]
    fn dump_sample_png() {
        let (w, h) = (320u32, 200u32);
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                rgb[i] = (x * 255 / w) as u8;
                rgb[i + 1] = (y * 255 / h) as u8;
                rgb[i + 2] = if (x / 32 + y / 32) % 2 == 0 { 200 } else { 40 };
            }
        }
        let png = encode_png_rgb(&rgb, w, h);
        let path = std::env::temp_dir().join("core-computer-sample.png");
        std::fs::write(&path, &png).unwrap();
        println!("wrote {} ({} bytes)", path.display(), png.len());
    }
}

// One local UIA step. Share the existing takeover lock and hardware interrupt
// hooks. No grace period here: the approval UI has already closed.
#[cfg(windows)]
pub(crate) fn local_step<T>(run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let lock = TAKEOVER_LOCK
        .try_lock()
        .map_err(|_| "桌面正在被其他任务使用")?;
    if !ensure_hooks() {
        return Err("无法监听手动接管，已取消".into());
    }
    reset_pause_episode();
    ABORTED.store(false, Ordering::SeqCst);
    SUPPRESS_UNTIL_MS.store(0, Ordering::SeqCst);
    LOCAL_INPUT.store(true,Ordering::Release);
    let _guard = TakeoverGuard { _lock: lock };
    ACTIVE.store(true, Ordering::SeqCst);
    let r = run();
    local_ready()?;
    r
}
#[cfg(windows)]
pub(crate) fn local_ready() -> Result<(), String> {
    if PAUSED.load(Ordering::SeqCst)
        || ABORTED.load(Ordering::SeqCst)
        || USER_INTERRUPTED.load(Ordering::SeqCst)
    {
        if let Some(stop) = super::current_stop_flag() {
            stop.store(true, Ordering::SeqCst);
        }
        return Err("用户已接管，停止操作".into());
    }
    if super::stopped() {
        return Err("已停止".into());
    }
    Ok(())
}
#[cfg(windows)]
pub(crate) fn local_char(ch: char) -> Result<(), String> {
    local_ready()?;
    type_text(ch.encode_utf8(&mut [0; 4]))
}
#[cfg(windows)]
pub(crate) fn local_move(x: i32, y: i32) -> Result<(), String> {
    let (vx, vy, w, h) = virtual_bounds()?;
    let scale = |v: i32, origin: i32, size: i32| -> Result<i32, String> {
        let d = v as i64 - origin as i64;
        if !(0..size as i64).contains(&d) {
            return Err("控件在屏幕之外".into());
        }
        Ok(((d * 65536 + 32768) / size as i64) as i32)
    };
    local_ready()?;
    send_inputs(&[win::INPUT {
        r#type: win::INPUT_MOUSE,
        u: win::INPUT_UNION {
            mi: win::MOUSEINPUT {
                dx: scale(x, vx, w)?,
                dy: scale(y, vy, h)?,
                mouse_data: 0,
                time: 0,
                dw_extra_info: 0,
                dw_flags: win::MOUSEEVENTF_MOVE
                    | win::MOUSEEVENTF_ABSOLUTE
                    | win::MOUSEEVENTF_VIRTUALDESK,
            },
        },
    }])
}
#[cfg(windows)]
pub(crate) fn local_click() -> Result<(), String> {
    local_ready()?;
    send_mouse(win::MOUSEEVENTF_LEFTDOWN, None, 0)?;
    std::thread::sleep(Duration::from_millis(35));
    send_mouse(win::MOUSEEVENTF_LEFTUP, None, 0)
}

