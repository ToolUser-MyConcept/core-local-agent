//! Rust 核心服务：127.0.0.1 随机端口 + 令牌，标准库 TcpListener。
//! 门控端点：POST /decide、GET /approval/pending、POST /approval/decide、
//! POST /audit、POST /scheduler/acquire、POST /scheduler/release、
//! GET /scheduler/stats、GET /health，及第三阶段执行层
//! POST /exec/command、/exec/file/write|read|list|search、
//! /exec/screenshot、/exec/input（门控在执行引擎内先行）。
//! 换脑子第一阶段起同端口还承载脑子接口（/state /chat /events /job
//! /settings /api-key /candidates /voice/* 等，与旧 Python 服务同面），
//! 前端 service_info 与 gate_info 指向同一服务。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use super::brain::store::Paths;
use super::brain::BrainService;
use super::exec::ExecEngine;
use super::gate::{DecideRequest, Gate};
use super::scheduler::Scheduler;

pub struct CoreServer {
    pub port: u16,
    pub token: String,
    pub brain: Arc<BrainService>,
}

/// 脑子接口（请求体上限与旧 Python 服务一致 64KB）。
fn is_brain_route(route: &str) -> bool {
    matches!(
        route,
        "/state"
            | "/history"
            | "/events"
            | "/job"
            | "/candidates"
            | "/chat"
            | "/chat/cancel"
            | "/approve"
            | "/settings"
            | "/api-key"
            | "/candidates/decide"
            | "/activity/delete"
            | "/suggestions"
            | "/voice/start"
            | "/voice/stop"
            | "/voice/preview"
            | "/internal/voice/event"
    )
}

const MAX_BODY: usize = 256 * 1024;
/// 执行层写文件 content 上限 200000 字符，JSON 转义后可达数 MB。
const MAX_EXEC_BODY: usize = 4 * 1024 * 1024;

fn respond_origin(
    stream: &mut TcpStream,
    code: u16,
    body: &serde_json::Value,
    origin: &str,
) {
    let text = body.to_string();
    let resp = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nAccess-Control-Allow-Origin: {origin}\r\n\
         Access-Control-Allow-Headers: Content-Type, X-Core-Token\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn handle(
    mut stream: TcpStream,
    gate: Arc<Gate>,
    scheduler: Arc<Scheduler>,
    exec: Arc<ExecEngine>,
    brain: Arc<BrainService>,
    token: String,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(320)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let (method, path) = (parts[0].to_string(), parts[1].to_string());
    let mut content_length = 0usize;
    let mut given_token = String::new();
    let mut origin = "http://tauri.localhost".to_string();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return,
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_lowercase().as_str() {
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "x-core-token" => given_token = v.trim().to_string(),
                "origin" => {
                    let o = v.trim();
                    if matches!(
                        o,
                        "http://tauri.localhost"
                            | "http://localhost:5173"
                            | "http://127.0.0.1:5173"
                    ) {
                        origin = o.to_string();
                    }
                }
                _ => {}
            }
        }
    }
    if method == "OPTIONS" {
        return respond_origin(&mut stream, 204, &serde_json::json!({}), &origin);
    }
    if given_token != token {
        return respond_origin(&mut stream, 401, &serde_json::json!({"error": "unauthorized"}), &origin);
    }
    let route_peek = path.split('?').next().unwrap_or("");
    let body_cap = if route_peek.starts_with("/exec/") {
        MAX_EXEC_BODY
    } else if is_brain_route(route_peek) {
        64 * 1024
    } else {
        MAX_BODY
    };
    if content_length > body_cap {
        let code = if is_brain_route(route_peek) { 400 } else { 413 };
        return respond_origin(&mut stream, code, &serde_json::json!({"error": "body too large"}), &origin);
    }
    let mut buf = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut buf).is_err() {
        return;
    }
    let body: serde_json::Value = if buf.is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&buf) {
            Ok(v) => v,
            Err(e) => {
                if is_brain_route(route_peek) {
                    return respond_origin(
                        &mut stream,
                        400,
                        &serde_json::json!({"error": e.to_string()}),
                        &origin,
                    );
                }
                serde_json::json!({})
            }
        }
    };
    let (route, query) = match path.split_once('?') {
        Some((r, q)) => (r, q),
        None => (path.as_str(), ""),
    };
    if is_brain_route(route) {
        if let Some((code, out)) = brain.handle(&method, route, query, &body) {
            return respond_origin(&mut stream, code, &out, &origin);
        }
    }
    if method == "POST" && route.starts_with("/exec/") {
        let (code, out) = exec.handle(route, &body);
        return respond_origin(&mut stream, code, &out, &origin);
    }
    match (method.as_str(), route) {
        ("GET", "/health") => respond_origin(&mut stream, 200, &serde_json::json!({"ok": true}), &origin),
        ("POST", "/decide") => {
            let req: DecideRequest = serde_json::from_value(body).unwrap_or_default();
            let decision = gate.decide(&req);
            respond_origin(&mut stream, 200, &serde_json::to_value(decision).unwrap(), &origin);
        }
        ("GET", "/approval/pending") => {
            let pending = gate.approvals.pending();
            respond_origin(&mut stream, 200, &serde_json::json!({"pending": pending}), &origin);
        }
        ("POST", "/approval/decide") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let approved = body.get("approved").and_then(|v| v.as_bool()).unwrap_or(false);
            let remember = body.get("remember").and_then(|v| v.as_bool()).unwrap_or(false);
            let ok = gate.approvals.decide_scoped(id, approved, remember, body["taskOnly"].as_bool().unwrap_or(false));
            respond_origin(&mut stream, if ok { 200 } else { 404 }, &serde_json::json!({"ok": ok}), &origin);
        }
        ("POST", "/audit") => {
            let g = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or("");
            gate.audit.write(g("action"), g("detail"), g("mode"), g("decision"), g("result"));
            respond_origin(&mut stream, 200, &serde_json::json!({"ok": true}), &origin);
        }
        ("POST", "/scheduler/acquire") => {
            let wait_ms = body.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(120_000);
            match scheduler.acquire(Duration::from_millis(wait_ms.min(300_000))) {
                Some(lease) => respond_origin(
                    &mut stream, 200, &serde_json::json!({"ok": true, "lease": lease}), &origin),
                None => respond_origin(
                    &mut stream, 429, &serde_json::json!({"ok": false, "error": "scheduler busy"}), &origin),
            }
        }
        ("POST", "/scheduler/release") => {
            let lease = body.get("lease").and_then(|v| v.as_str()).unwrap_or("");
            let ok = scheduler.release(lease);
            respond_origin(&mut stream, 200, &serde_json::json!({"ok": ok}), &origin);
        }
        ("GET", "/scheduler/stats") => {
            respond_origin(&mut stream, 200, &serde_json::to_value(scheduler.stats()).unwrap(), &origin);
        }
        _ => respond_origin(&mut stream, 404, &serde_json::json!({"error": "not found"}), &origin),
    }
}

/// 启动门控服务（后台线程），返回端口与令牌。
pub fn start(gate: Arc<Gate>, scheduler: Arc<Scheduler>, token: String) -> std::io::Result<CoreServer> {
    let exec = Arc::new(ExecEngine::new(gate.clone()));
    let paths = Paths::new(gate.roots.home.clone(), gate.roots.repo_root.clone());
    let brain = BrainService::new(paths, gate.clone(), exec.clone(), scheduler.clone());
    brain.schedule_distill(60);
    super::brain::inventory::start(brain.paths.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let token_clone = token.clone();
    let brain_clone = brain.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if let Ok(stream) = stream {
                let (g, s, e, b, t) = (
                    gate.clone(),
                    scheduler.clone(),
                    exec.clone(),
                    brain_clone.clone(),
                    token_clone.clone(),
                );
                std::thread::spawn(move || handle(stream, g, s, e, b, t));
            }
        }
    });
    Ok(CoreServer { port, token, brain })
}

#[cfg(test)]
mod tests {
    use super::is_brain_route;

    #[test]
    fn voice_preview_is_brain_route() {
        // 2026-12-16 设置试听静默 404 根因：brain.handle 有路由，
        // 但 is_brain_route 白名单漏了 /voice/preview，请求落到 404。
        assert!(is_brain_route("/chat/cancel"));
        assert!(is_brain_route("/voice/preview"));
        assert!(is_brain_route("/voice/start"));
        assert!(is_brain_route("/voice/stop"));
        assert!(!is_brain_route("/voice/unknown"));
    }
}
