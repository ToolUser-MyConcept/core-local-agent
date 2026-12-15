//! Core v2 壳：Tauri 窗口 + 全局快捷键 + Rust 核心/脑子 + Python 语音桥。
//!
//! 架构（换脑子第一阶段后）：React 界面 ──localhost HTTP(随机端口+令牌)──>
//! Rust 核心服务（门控/执行/脑子同端口）：模型/对话/工具/记忆/MCP/
//! 搜索/换 key 全在 Rust；Python 服务只留语音与接管桥，语音转写
//! 委托回 Rust 脑子问答。接口面与旧 Python 服务一致，前端零改动。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod core;
use core::audit::AuditLog;
use core::brain::{BrainService, VoiceBridge};
use core::gate::{ApprovalRegistry, Gate, PendingApproval};
use core::policy::Roots;
use core::scheduler::Scheduler;
use core::watchdog::{WatchAction, Watchdog};

use rand::distributions::Alphanumeric;
use rand::Rng;
use serde::Serialize;
use tauri::{AppHandle, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{
    Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
};

#[derive(Clone, Serialize)]
struct ServiceInfo {
    port: u16,
    token: String,
}

#[derive(Default)]
struct ShellState {
    /// 前端 service_info：Rust 脑子/门控服务（同端口）
    info: Mutex<Option<ServiceInfo>>,
    /// Python 语音/接管桥服务
    voice: Mutex<Option<ServiceInfo>>,
    brain: Mutex<Option<Arc<BrainService>>>,
    child: Mutex<Option<Child>>,
    gate: Mutex<Option<ServiceInfo>>,
    approvals: Mutex<Option<Arc<ApprovalRegistry>>>,
    exiting: AtomicBool,
    /// 已挂起（TrySuspend）的 WebView 窗口 label 集
    suspended: Mutex<HashSet<String>>,
    /// 各窗口开始隐藏的时刻（空闲回收宽限计时）
    hidden_since: Mutex<HashMap<String, Instant>>,
}

fn repo_root() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(home) = std::env::var("CORE_HOME") {
        candidates.push(PathBuf::from(home));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(d) = dir {
                // NSIS 安装版：资源在 exe 同级 resources/ 下（第三阶段）
                candidates.push(d.join("resources"));
                candidates.push(d.clone());
                dir = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
    // 开发期兜底：src-tauri 的上一级即仓库根。必须排在 exe 同级之后，
    // 否则安装版在有源码树的机器上会误用源码目录的数据（soul/记忆/模型）。
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    candidates.into_iter().find(|root| {
        root.join("code").join("agent").join("service.py").is_file()
    })
}

fn python_exe() -> String {
    if let Ok(p) = std::env::var("CORE_PYTHON") {
        return p;
    }
    if cfg!(windows) {
        // pythonw 无黑框；找不到时回退 python
        "pythonw".to_string()
    } else {
        "python3".to_string()
    }
}

/// 拉起 Python 语音/接管桥服务，读其就绪行拿到随机端口；令牌由本壳生成注入。
/// CORE_BRAIN_URL/TOKEN 指向 Rust 脑子：语音转写委托脑子问答、状态回推。
fn spawn_service(gate: Option<&ServiceInfo>) -> Result<(ServiceInfo, Child), String> {
    let root = repo_root().ok_or("找不到 code/agent/service.py（设 CORE_HOME）")?;
    let token: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    let mut cmd = Command::new(python_exe());
    cmd.arg(root.join("code").join("agent").join("service.py"))
        .arg("--port")
        .arg("0")
        .env("CORE_SERVICE_TOKEN", &token)
        .env("CORE_HOME", &root)
        .env(
            "CORE_GATE_URL",
            gate.map(|g| format!("http://127.0.0.1:{}", g.port))
                .unwrap_or_default(),
        )
        .env(
            "CORE_GATE_TOKEN",
            gate.map(|g| g.token.clone()).unwrap_or_default(),
        )
        .env(
            "CORE_BRAIN_URL",
            gate.map(|g| format!("http://127.0.0.1:{}", g.port))
                .unwrap_or_default(),
        )
        .env(
            "CORE_BRAIN_TOKEN",
            gate.map(|g| g.token.clone()).unwrap_or_default(),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动 Python 语音桥失败: {e}"))?;
    let stdout = child.stdout.take().ok_or("服务无 stdout")?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        if let Some(Ok(line)) = lines.next() {
            let _ = tx.send(line);
        }
        // 继续排空，避免服务写 stdout 时阻塞
        for _ in lines {}
    });
    let line = rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|_| "Python 语音桥 20 秒未就绪".to_string())?;
    let json = line
        .strip_prefix("CORE_SERVICE_READY ")
        .ok_or_else(|| format!("服务就绪行异常: {line}"))?;
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("就绪行解析失败: {e}"))?;
    let port = value["port"]
        .as_u64()
        .ok_or("就绪行缺 port")? as u16;
    Ok((ServiceInfo { port, token }, child))
}

/// 给 Rust 脑子服务发一个简单 POST（语音开关经脑子代理到 Python 桥）。
/// body 带 source=hotkey：语音启停来源落 voice.log，误触发可追溯。
fn service_post(info: &ServiceInfo, path: &str) {
    if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", info.port)) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let body = "{\"source\":\"hotkey\"}";
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             X-Core-Token: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
            info.token
        );
        let _ = stream.write_all(req.as_bytes());
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
    }
}

/// 快捷键状态机（用户 2026-12-15 定，严格按状态）：
/// 未唤醒: Space→面板, V→语音；面板: V→语音, Space→未唤醒；
/// 语音: V→未唤醒, Space→面板。Ctrl+Alt+C 已移除，避免第三入口破坏状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UiState {
    Hidden,
    Panel,
    Voice,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ShortcutKey {
    Space,
    V,
}

fn next_state(state: UiState, key: ShortcutKey) -> UiState {
    match (state, key) {
        (UiState::Hidden, ShortcutKey::Space) => UiState::Panel,
        (UiState::Hidden, ShortcutKey::V) => UiState::Voice,
        (UiState::Panel, ShortcutKey::V) => UiState::Voice,
        (UiState::Panel, ShortcutKey::Space) => UiState::Hidden,
        (UiState::Voice, ShortcutKey::V) => UiState::Hidden,
        (UiState::Voice, ShortcutKey::Space) => UiState::Panel,
    }
}

fn window_visible(app: &AppHandle, label: &str) -> bool {
    app.get_webview_window(label)
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

fn current_ui_state(app: &AppHandle) -> UiState {
    if window_visible(app, "voice") {
        UiState::Voice
    } else if window_visible(app, "main") {
        UiState::Panel
    } else {
        UiState::Hidden
    }
}

/// WebView2 空闲回收（用户 2026-12-15 批准第一条）：窗口隐藏满宽限期后
/// TrySuspend 挂起渲染进程 + MemoryUsageTargetLevel=Low，唤醒显示前
/// Resume + Normal。页面状态保留在挂起的渲染进程里，聊天/设置不丢；
/// 代价是唤醒时渲染进程恢复的短暂延迟。审批窗由看守线程恢复后弹出。
const RECLAIM_GRACE: Duration = Duration::from_secs(8);
const WEBVIEW_LABELS: [&str; 4] = ["main", "settings", "voice", "approval"];

fn reclaim_log(msg: &str) {
    let path = home_dir().join(".wbagent").join("webview_reclaim.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%H:%M:%S%.3f"));
    }
}

#[cfg(windows)]
fn webview_set_suspended(app: &AppHandle, label: &str, suspend: bool) {
    let Some(win) = app.get_webview_window(label) else { return };
    let label_owned = label.to_string();
    let _ = win.with_webview(move |platform| {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, ICoreWebView2_3,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use webview2_com::TrySuspendCompletedHandler;
        use windows_core::Interface;
        unsafe {
            let controller = platform.controller();
            // TrySuspend 要求控制器 IsVisible=false（Tauri hide 只藏 HWND 不够）
            if suspend {
                let _ = controller.SetIsVisible(false);
            }
            let Ok(webview) = controller.CoreWebView2() else {
                reclaim_log(&format!("{label_owned} CoreWebView2 失败"));
                return;
            };
            if let Ok(v19) = webview.cast::<ICoreWebView2_19>() {
                let level = if suspend {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = v19.SetMemoryUsageTargetLevel(level);
            }
            if let Ok(v3) = webview.cast::<ICoreWebView2_3>() {
                if suspend {
                    let handler = TrySuspendCompletedHandler::create(Box::new(
                        |_hr, ok| {
                            reclaim_log(&format!("suspend done ok={}", ok));
                            Ok(())
                        },
                    ));
                    match v3.TrySuspend(&handler) {
                        Ok(()) => reclaim_log(&format!("{label_owned} TrySuspend 已发")),
                        Err(e) => reclaim_log(&format!("{label_owned} TrySuspend 失败 {e}")),
                    }
                } else {
                    let _ = controller.SetIsVisible(true);
                    match v3.Resume() {
                        Ok(()) => reclaim_log(&format!("{label_owned} Resume")),
                        Err(e) => reclaim_log(&format!("{label_owned} Resume 失败 {e}")),
                    }
                }
            }
        }
    });
}
#[cfg(not(windows))]
fn webview_set_suspended(_app: &AppHandle, _label: &str, _suspend: bool) {}

/// 显示前恢复（若已挂起）：热键唤醒/审批弹出/show_window 共用。
fn resume_webview(app: &AppHandle, label: &str) {
    let state = app.state::<ShellState>();
    state.hidden_since.lock().unwrap().remove(label);
    if state.suspended.lock().unwrap().remove(label) {
        webview_set_suspended(app, label, false);
    }
}

/// 空闲回收看守：隐藏满宽限期的窗口挂起；可见却挂起的立即恢复（兜底）。
fn spawn_webview_reclaimer(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let state = app.state::<ShellState>();
        if state.exiting.load(Ordering::SeqCst) {
            return;
        }
        for label in WEBVIEW_LABELS {
            if app.get_webview_window(label).is_none() {
                continue;
            }
            if window_visible(&app, label) {
                resume_webview(&app, label);
            } else if !state.suspended.lock().unwrap().contains(label) {
                let mut since = state.hidden_since.lock().unwrap();
                let start = *since.entry(label.to_string()).or_insert_with(Instant::now);
                if start.elapsed() >= RECLAIM_GRACE {
                    since.remove(label);
                    drop(since);
                    state.suspended.lock().unwrap().insert(label.to_string());
                    webview_set_suspended(&app, label, true);
                }
            }
        }
    });
}

fn apply_ui_state(app: &AppHandle, from: UiState, to: UiState) {
    let state = app.state::<ShellState>();
    let info = state.info.lock().unwrap().clone();
    if from == UiState::Voice && to != UiState::Voice {
        if let Some(info) = &info {
            service_post(info, "/voice/stop");
        }
    }
    if to == UiState::Voice && from != UiState::Voice {
        if let Some(info) = &info {
            service_post(info, "/voice/start");
        }
    }
    match to {
        UiState::Hidden => {
            if let Some(w) = app.get_webview_window("voice") {
                let _ = w.hide();
            }
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.hide();
            }
        }
        UiState::Panel => {
            if let Some(w) = app.get_webview_window("voice") {
                let _ = w.hide();
            }
            resume_webview(app, "main");
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }
        UiState::Voice => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.hide();
            }
            if let Some(w) = app.get_webview_window("settings") {
                let _ = w.hide();
            }
            resume_webview(app, "voice");
            if let Some(w) = app.get_webview_window("voice") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }
    }
}

fn hotkey_log(msg: &str) {
    let path = home_dir().join(".wbagent").join("hotkey.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%H:%M:%S%.3f"));
    }
}

fn shortcut_pair() -> (Shortcut, Shortcut) {
    (
        Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Space),
        Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyV),
    )
}

/// 热键注册看守：启动时旧实例未退干净会抢注冲突
/// （ERROR_HOTKEY_ALREADY_REGISTERED），此前错误被吞、无重试，
/// 热键整段失效关不掉面板（2026-12-15 用户反馈，外部探测证实
/// 两热键均未被本进程注册）。改为持续自愈：未注册就重试，
/// 失败只记一次日志，恢复时再记。
fn spawn_shortcut_guard(app: AppHandle) {
    std::thread::spawn(move || {
        let (space_key, v_key) = shortcut_pair();
        let mut fail_logged = false;
        loop {
            if app.state::<ShellState>().exiting.load(Ordering::SeqCst) {
                return;
            }
            let gs = app.global_shortcut();
            let mut all_registered = true;
            for (name, key) in [("space", space_key), ("v", v_key)] {
                if !gs.is_registered(key) {
                    all_registered = false;
                    match gs.register(key) {
                        Ok(()) => hotkey_log(&format!("{name} 注册成功")),
                        Err(e) => {
                            if !fail_logged {
                                hotkey_log(&format!("{name} 注册失败（将重试）: {e}"));
                                fail_logged = true;
                            }
                        }
                    }
                }
            }
            if all_registered && fail_logged {
                hotkey_log("热键已全部恢复注册");
                fail_logged = false;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn handle_shortcut_key(app: &AppHandle, key: ShortcutKey) {
    let from = current_ui_state(app);
    let to = next_state(from, key);
    hotkey_log(&format!("{key:?} {from:?} -> {to:?}"));
    apply_ui_state(app, from, to);
}

#[cfg(test)]
mod shortcut_state_tests {
    use super::{next_state, ShortcutKey, UiState};

    #[test]
    fn hidden_space_shows_panel() {
        assert_eq!(next_state(UiState::Hidden, ShortcutKey::Space), UiState::Panel);
    }

    #[test]
    fn hidden_v_shows_voice() {
        assert_eq!(next_state(UiState::Hidden, ShortcutKey::V), UiState::Voice);
    }

    #[test]
    fn panel_v_switches_to_voice() {
        assert_eq!(next_state(UiState::Panel, ShortcutKey::V), UiState::Voice);
    }

    #[test]
    fn panel_space_hides() {
        assert_eq!(next_state(UiState::Panel, ShortcutKey::Space), UiState::Hidden);
    }

    #[test]
    fn voice_v_hides() {
        assert_eq!(next_state(UiState::Voice, ShortcutKey::V), UiState::Hidden);
    }

    #[test]
    fn voice_space_switches_to_panel() {
        assert_eq!(next_state(UiState::Voice, ShortcutKey::Space), UiState::Panel);
    }
}

#[tauri::command]
fn service_info(state: State<ShellState>) -> Result<ServiceInfo, String> {
    state
        .info
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Rust 脑子服务未就绪".to_string())
}

#[tauri::command]
fn gate_info(state: State<ShellState>) -> Result<ServiceInfo, String> {
    state
        .gate
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Rust 核心门控未就绪".to_string())
}

#[tauri::command]
fn approval_pending(state: State<ShellState>) -> Vec<PendingApproval> {
    state
        .approvals
        .lock()
        .unwrap()
        .as_ref()
        .map(|a| a.pending())
        .unwrap_or_default()
}

#[tauri::command]
fn approval_decide(state: State<ShellState>, id: String, approved: bool) -> bool {
    state
        .approvals
        .lock()
        .unwrap()
        .as_ref()
        .map(|a| a.decide(&id, approved))
        .unwrap_or(false)
}

#[tauri::command]
fn show_window(app: AppHandle, label: String) {
    resume_webview(&app, &label);
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

#[tauri::command]
fn hide_self(window: tauri::Window) {
    let _ = window.hide();
}

#[tauri::command]
fn autostart_status() -> bool {
    core::autostart::autostart_enabled()
}

#[tauri::command]
fn autostart_set(on: bool) -> Result<bool, String> {
    core::autostart::set_autostart(on)
}

#[tauri::command]
fn quit_app(app: AppHandle, state: State<ShellState>) {
    state.exiting.store(true, Ordering::SeqCst);
    if let Some(mut child) = state.child.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    app.exit(0);
}

/// global-shortcut 插件在 Windows 上建的 global_hotkey_app 消息窗
/// 本应隐藏，实测会以 1280x735 黑矩形显形（2026-12-15 用户截图）。
/// 启动后找到本进程该类窗口并隐藏，热键消息循环不受影响。
#[cfg(windows)]
fn hide_global_hotkey_window() {
    use std::os::raw::{c_int, c_void};
    type Hwnd = *mut c_void;
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> c_int, l: isize) -> c_int;
        fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
        fn GetClassNameW(h: Hwnd, buf: *mut u16, max: c_int) -> c_int;
        fn ShowWindow(h: Hwnd, cmd: c_int) -> c_int;
    }
    extern "system" fn cb(h: Hwnd, _l: isize) -> c_int {
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == std::process::id() {
                let mut buf = [0u16; 128];
                let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as c_int);
                if n > 0 {
                    let class = String::from_utf16_lossy(&buf[..n as usize]);
                    if class == "global_hotkey_app" {
                        ShowWindow(h, 0); // SW_HIDE
                    }
                }
            }
        }
        1
    }
    unsafe { EnumWindows(cb, 0) };
}
#[cfg(not(windows))]
fn hide_global_hotkey_window() {}

/// 语音圆窗位置记忆：拖动松开后位置落盘，重启恢复（~/.wbagent/voice_window_position.json）。
fn voice_pos_path() -> PathBuf {
    home_dir().join(".wbagent").join("voice_window_position.json")
}

fn save_voice_position(pos: tauri::PhysicalPosition<i32>) {
    let path = voice_pos_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(
        path,
        serde_json::json!({"x": pos.x, "y": pos.y}).to_string(),
    );
}

fn restore_voice_position(app: &AppHandle) {
    let Ok(text) = std::fs::read_to_string(voice_pos_path()) else { return };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    let (Some(x), Some(y)) = (v["x"].as_i64(), v["y"].as_i64()) else { return };
    let Some(win) = app.get_webview_window("voice") else { return };
    // 保存位置须与任一显示器相交，否则（换屏/拔屏）不恢复，避免窗丢到屏外
    let size = win.outer_size().unwrap_or(tauri::PhysicalSize::new(156, 156));
    let on_screen = win
        .available_monitors()
        .map(|mons| {
            mons.iter().any(|m| {
                let mp = m.position();
                let ms = m.size();
                x < (mp.x as i64 + ms.width as i64)
                    && x + size.width as i64 > mp.x as i64
                    && y < (mp.y as i64 + ms.height as i64)
                    && y + size.height as i64 > mp.y as i64
            })
        })
        .unwrap_or(false);
    if on_screen {
        let _ = win.set_position(tauri::PhysicalPosition::new(x as i32, y as i32));
    }
}

/// 面板固定右下角：宽 420 逻辑像素，高占主屏幕高度 80%，对话流占剩余空间。
fn dock_panel(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(Some(monitor)) = win.current_monitor() {
            let scale = monitor.scale_factor();
            let screen = monitor.size();
            let logical_h = screen.height as f64 / scale;
            let height = (logical_h * 0.8).round();
            let _ = win.set_size(tauri::LogicalSize::new(420.0, height));
            let margin = (16.0 * scale) as i32;
            let phys_w = (420.0 * scale).round() as i32;
            let phys_h = (height * scale).round() as i32;
            let x = screen.width as i32 - phys_w - margin;
            let y = screen.height as i32 - phys_h - margin;
            let _ = win.set_position(tauri::PhysicalPosition::new(
                x.max(0),
                y.max(0),
            ));
        }
    }
}


fn home_dir() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// 启动 Rust 核心门控服务：权限/硬拦截/审批/调度/审计。
fn start_core_gate() -> Option<(ServiceInfo, Arc<ApprovalRegistry>, Arc<BrainService>)> {
    let root = repo_root()?;
    let home = home_dir();
    let roots = Roots::new(home.clone(), root);
    let agent_dir = home.join(".wbagent");
    let approvals = Arc::new(ApprovalRegistry::new());
    let gate = Arc::new(Gate {
        config_path: agent_dir.join("config.json"),
        audit: Arc::new(AuditLog::new(agent_dir)),
        approvals: approvals.clone(),
        approval_timeout: Duration::from_secs(300),
        roots,
    });
    let scheduler = Arc::new(Scheduler::new(2, Duration::from_secs(900)));
    let token: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    match core::server::start(gate, scheduler, token) {
        Ok(server) => {
            // 仅当显式设置 CORE_GATE_INFO_FILE 时写门控信息（真机验证用）
            if let Ok(path) = std::env::var("CORE_GATE_INFO_FILE") {
                let _ = std::fs::write(
                    path,
                    serde_json::json!({"port": server.port, "token": server.token})
                        .to_string(),
                );
            }
            Some((
                ServiceInfo { port: server.port, token: server.token },
                approvals,
                server.brain,
            ))
        }
        Err(e) => {
            eprintln!("[core] 门控服务启动失败: {e}");
            None
        }
    }
}

/// 看门狗线程：盯 Python 语音桥子进程与心跳文件，崩溃/假死自动拉起，
/// 用户主动退出（exiting 标记或 user_exit.flag）不拉起。
fn spawn_watchdog(app: AppHandle, gate_info: Option<ServiceInfo>) {
    std::thread::spawn(move || {
        let mut wd = Watchdog::new();
        wd.note_launched(Instant::now());
        let heartbeat = home_dir().join(".wbagent").join("service_heartbeat.json");
        // 注意：不用 v1 的 user_exit.flag——那是旧版退出标记，
        // v2 主动退出走 exiting 原子标记，避免停 v1 时误挡看门狗。
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let state = app.state::<ShellState>();
            if state.exiting.load(Ordering::SeqCst) {
                return;
            }
            let (alive, _) = {
                let mut child_guard = state.child.lock().unwrap();
                match child_guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(_)) => (false, ()),
                        Ok(None) => (true, ()),
                        Err(_) => (false, ()),
                    },
                    None => (false, ()),
                }
            };
            let heartbeat_age = std::fs::metadata(&heartbeat)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            let user_exit = false;
            match wd.tick(Instant::now(), alive, heartbeat_age, user_exit) {
                WatchAction::None | WatchAction::Backoff => {}
                action => {
                    if action == WatchAction::KillAndRelaunch {
                        if let Some(mut child) =
                            state.child.lock().unwrap().take()
                        {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                    }
                    eprintln!("[core] 看门狗拉起 Python 语音桥: {action:?}");
                    match spawn_service(gate_info.as_ref()) {
                        Ok((info, child)) => {
                            if let Some(brain) =
                                state.brain.lock().unwrap().as_ref()
                            {
                                brain.set_voice_bridge(Some(VoiceBridge {
                                    port: info.port,
                                    token: info.token.clone(),
                                }));
                            }
                            *state.voice.lock().unwrap() = Some(info);
                            *state.child.lock().unwrap() = Some(child);
                            wd.note_launched(Instant::now());
                        }
                        Err(e) => eprintln!("[core] 看门狗拉起失败: {e}"),
                    }
                }
            }
        }
    });
}


/// 审批请求窗看守：有待审批且面板没露面（收起/语音圆窗）时唤出
/// 独立请求窗；审批清零后收起。面板可见时用面板内弹窗，不重复弹。
fn spawn_approval_watcher(app: AppHandle, approvals: Arc<ApprovalRegistry>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(400));
        let pending = !approvals.pending().is_empty();
        let main_visible = window_visible(&app, "main");
        let approval_visible = window_visible(&app, "approval");
        if pending && !main_visible && !approval_visible {
            resume_webview(&app, "approval");
            if let Some(w) = app.get_webview_window("approval") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        } else if !pending && approval_visible {
            if let Some(w) = app.get_webview_window("approval") {
                let _ = w.hide();
            }
        }
    });
}

pub fn run() {
    // 开机自启命令行入口（安装脚本/真机核验用，不起窗口）
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--autostart-status") {
        println!("autostart={}", core::autostart::autostart_enabled());
        return;
    }
    if args.iter().any(|a| a == "--autostart-on" || a == "--autostart-off") {
        let on = args.iter().any(|a| a == "--autostart-on");
        match core::autostart::set_autostart(on) {
            Ok(state) => println!("autostart={state}"),
            Err(e) => eprintln!("autostart error: {e}"),
        }
        return;
    }
    // 状态机：Space 面板侧、V 语音侧（见 next_state）；Ctrl+Alt+C 已移除
    let space_key = Shortcut::new(
        Some(Modifiers::CONTROL | Modifiers::ALT),
        Code::Space,
    );
    let v_key = Shortcut::new(
        Some(Modifiers::CONTROL | Modifiers::ALT),
        Code::KeyV,
    );
    let app = tauri::Builder::default()
        .manage(ShellState::default())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    if shortcut == &space_key {
                        handle_shortcut_key(app, ShortcutKey::Space);
                    } else if shortcut == &v_key {
                        handle_shortcut_key(app, ShortcutKey::V);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            service_info,
            gate_info,
            approval_pending,
            approval_decide,
            autostart_status,
            autostart_set,
            show_window,
            hide_self,
            quit_app
        ])
        .on_window_event(|window, event| {
            // 关窗只收起不退出（常驻），退出走设置页按钮
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
            // 语音圆窗拖动后记住位置
            if window.label() == "voice" {
                if let WindowEvent::Moved(pos) = event {
                    save_voice_position(*pos);
                }
            }
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            // Rust 核心（门控+执行+脑子）先行；前端 service_info 指向它。
            // Python 只作语音/接管桥，经环境变量接入脑子与门控。
            let (gate_info, approvals, brain) = match start_core_gate() {
                Some((gi, ap, br)) => (Some(gi), Some(ap), Some(br)),
                None => (None, None, None),
            };
            if let Some(gi) = &gate_info {
                *handle.state::<ShellState>().gate.lock().unwrap() =
                    Some(gi.clone());
                *handle.state::<ShellState>().info.lock().unwrap() =
                    Some(gi.clone());
            }
            if let Some(ap) = &approvals {
                spawn_approval_watcher(handle.clone(), ap.clone());
            }
            *handle.state::<ShellState>().approvals.lock().unwrap() = approvals;
            *handle.state::<ShellState>().brain.lock().unwrap() = brain;
            match spawn_service(gate_info.as_ref()) {
                Ok((info, child)) => {
                    let state = handle.state::<ShellState>();
                    if let Some(brain) = state.brain.lock().unwrap().as_ref() {
                        brain.set_voice_bridge(Some(VoiceBridge {
                            port: info.port,
                            token: info.token.clone(),
                        }));
                    }
                    *state.voice.lock().unwrap() = Some(info);
                    *state.child.lock().unwrap() = Some(child);
                }
                Err(e) => eprintln!("[core] {e}"),
            }
            spawn_watchdog(handle.clone(), gate_info);
            spawn_webview_reclaimer(handle.clone());
            spawn_shortcut_guard(handle.clone());
            hide_global_hotkey_window();
            std::thread::spawn(|| {
                for _ in 0..5 {
                    std::thread::sleep(Duration::from_millis(600));
                    hide_global_hotkey_window();
                }
            });
            dock_panel(&handle);
            restore_voice_position(&handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Core");
    app.run(|app, event| {
        if let tauri::RunEvent::Exit = event {
            let state = app.state::<ShellState>();
            state.exiting.store(true, Ordering::SeqCst);
            if let Some(mut child) = state.child.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            };
        }
    });
}
