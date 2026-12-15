//! Core v2 壳（第一阶段）：Tauri 窗口 + 全局快捷键 + Python 服务生命周期。
//!
//! 架构：React 界面 ──localhost HTTP(随机端口+令牌)──> Python 服务
//! (code/agent/service.py) ──> 现有模型/MCP/记忆/语音/权限逻辑。
//! 选 HTTP 而非 Tauri command 逐个转发：Python 服务可独立启动与测试，
//! 审批阻塞/事件轮询语义天然契合，Rust 层不复制业务接口。
//! 第二阶段权限与调度迁入 Rust 时，接口面不变、只换实现。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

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
    info: Mutex<Option<ServiceInfo>>,
    child: Mutex<Option<Child>>,
}

fn repo_root() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(home) = std::env::var("CORE_HOME") {
        candidates.push(PathBuf::from(home));
    }
    // 开发期：src-tauri 的上一级即仓库根
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(d) = dir {
                candidates.push(d.clone());
                dir = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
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

/// 拉起 Python 服务，读其就绪行拿到随机端口；令牌由本壳生成注入。
fn spawn_service() -> Result<(ServiceInfo, Child), String> {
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
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动 Python 服务失败: {e}"))?;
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
        .map_err(|_| "Python 服务 20 秒未就绪".to_string())?;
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

/// 给 Python 服务发一个简单 POST（语音开关等壳侧动作）。
fn service_post(info: &ServiceInfo, path: &str) {
    if let Ok(mut stream) =
        TcpStream::connect(("127.0.0.1", info.port))
    {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\nContent-Length: 2\r\n\
             X-Core-Token: {}\r\nConnection: close\r\n\r\n{{}}",
            info.token
        );
        let _ = stream.write_all(req.as_bytes());
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
    }
}

fn toggle_window(app: &AppHandle, label: &str) {
    if let Some(win) = app.get_webview_window(label) {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
        } else {
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

fn toggle_voice(app: &AppHandle) {
    let state = app.state::<ShellState>();
    let info = state.info.lock().unwrap().clone();
    let voice_visible = app
        .get_webview_window("voice")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    if voice_visible {
        if let Some(info) = &info {
            service_post(info, "/voice/stop");
        }
        if let Some(w) = app.get_webview_window("voice") {
            let _ = w.hide();
        }
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.show();
            let _ = w.set_focus();
        }
    } else {
        if let Some(info) = &info {
            service_post(info, "/voice/start");
        }
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
        if let Some(w) = app.get_webview_window("voice") {
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
}

#[tauri::command]
fn service_info(state: State<ShellState>) -> Result<ServiceInfo, String> {
    state
        .info
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Python 服务未就绪".to_string())
}

#[tauri::command]
fn show_window(app: AppHandle, label: String) {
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
fn quit_app(app: AppHandle, state: State<ShellState>) {
    if let Some(mut child) = state.child.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    app.exit(0);
}

/// 面板固定右下角（与 v1 一致：宽约 1/4 屏、高 80% 在配置尺寸上近似）。
fn dock_panel(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if let (Ok(Some(monitor)), Ok(size)) =
            (win.current_monitor(), win.outer_size())
        {
            let screen = monitor.size();
            let margin = 16i32;
            let x = screen.width as i32 - size.width as i32 - margin;
            let y = screen.height as i32 - size.height as i32 - margin;
            let _ = win.set_position(tauri::PhysicalPosition::new(
                x.max(0),
                y.max(0),
            ));
        }
    }
}

pub fn run() {
    let summon = Shortcut::new(
        Some(Modifiers::CONTROL | Modifiers::ALT),
        Code::Space,
    );
    let voice = Shortcut::new(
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
                    if shortcut == &summon {
                        // 语音窗开着时 Ctrl+Alt+空格 = 退出语音（v1 规格），
                        // 否则唤醒/收起面板
                        let voice_visible = app
                            .get_webview_window("voice")
                            .and_then(|w| w.is_visible().ok())
                            .unwrap_or(false);
                        if voice_visible {
                            toggle_voice(app);
                        } else {
                            toggle_window(app, "main");
                        }
                    } else if shortcut == &voice {
                        toggle_voice(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            service_info,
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
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            match spawn_service() {
                Ok((info, child)) => {
                    let state = handle.state::<ShellState>();
                    *state.info.lock().unwrap() = Some(info);
                    *state.child.lock().unwrap() = Some(child);
                }
                Err(e) => eprintln!("[core] {e}"),
            }
            let summon = Shortcut::new(
                Some(Modifiers::CONTROL | Modifiers::ALT),
                Code::Space,
            );
            let voice = Shortcut::new(
                Some(Modifiers::CONTROL | Modifiers::ALT),
                Code::KeyV,
            );
            // Ctrl+Alt+Space 唤醒/收起；Ctrl+Alt+V 语音进出
            // （Ctrl+Alt+空格与唤醒键同键，语音窗内由同一键退出见前端说明）
            let _ = handle.global_shortcut().register(summon);
            let _ = handle.global_shortcut().register(voice);
            dock_panel(&handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Core");
    app.run(|app, event| {
        if let tauri::RunEvent::Exit = event {
            let state = app.state::<ShellState>();
            if let Some(mut child) = state.child.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            };
        }
    });
}
