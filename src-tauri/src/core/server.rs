//! Rust 核心门控服务：127.0.0.1 随机端口 + 令牌，标准库 TcpListener。
//! 端点：POST /decide、GET /approval/pending、POST /approval/decide、
//! POST /audit、POST /scheduler/acquire、POST /scheduler/release、
//! GET /scheduler/stats、GET /health。Python 与前端都经此过安全决策。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use super::gate::{DecideRequest, Gate};
use super::scheduler::Scheduler;

pub struct CoreServer {
    pub port: u16,
    pub token: String,
}

const MAX_BODY: usize = 256 * 1024;

fn respond(stream: &mut TcpStream, code: u16, body: &serde_json::Value) {
    let text = body.to_string();
    let resp = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nAccess-Control-Allow-Origin: http://tauri.localhost\r\n\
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
                _ => {}
            }
        }
    }
    if method == "OPTIONS" {
        return respond(&mut stream, 204, &serde_json::json!({}));
    }
    if given_token != token {
        return respond(&mut stream, 401, &serde_json::json!({"error": "unauthorized"}));
    }
    if content_length > MAX_BODY {
        return respond(&mut stream, 413, &serde_json::json!({"error": "body too large"}));
    }
    let mut buf = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut buf).is_err() {
        return;
    }
    let body: serde_json::Value =
        serde_json::from_slice(&buf).unwrap_or(serde_json::json!({}));
    let route = path.split('?').next().unwrap_or("");
    match (method.as_str(), route) {
        ("GET", "/health") => respond(&mut stream, 200, &serde_json::json!({"ok": true})),
        ("POST", "/decide") => {
            let req: DecideRequest = serde_json::from_value(body).unwrap_or_default();
            let decision = gate.decide(&req);
            respond(&mut stream, 200, &serde_json::to_value(decision).unwrap());
        }
        ("GET", "/approval/pending") => {
            let pending = gate.approvals.pending();
            respond(&mut stream, 200, &serde_json::json!({"pending": pending}));
        }
        ("POST", "/approval/decide") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let approved = body.get("approved").and_then(|v| v.as_bool()).unwrap_or(false);
            let ok = gate.approvals.decide(id, approved);
            respond(&mut stream, if ok { 200 } else { 404 }, &serde_json::json!({"ok": ok}));
        }
        ("POST", "/audit") => {
            let g = |k: &str| body.get(k).and_then(|v| v.as_str()).unwrap_or("");
            gate.audit.write(g("action"), g("detail"), g("mode"), g("decision"), g("result"));
            respond(&mut stream, 200, &serde_json::json!({"ok": true}));
        }
        ("POST", "/scheduler/acquire") => {
            let wait_ms = body.get("wait_ms").and_then(|v| v.as_u64()).unwrap_or(120_000);
            match scheduler.acquire(Duration::from_millis(wait_ms.min(300_000))) {
                Some(lease) => respond(
                    &mut stream, 200, &serde_json::json!({"ok": true, "lease": lease})),
                None => respond(
                    &mut stream, 429, &serde_json::json!({"ok": false, "error": "scheduler busy"})),
            }
        }
        ("POST", "/scheduler/release") => {
            let lease = body.get("lease").and_then(|v| v.as_str()).unwrap_or("");
            let ok = scheduler.release(lease);
            respond(&mut stream, 200, &serde_json::json!({"ok": ok}));
        }
        ("GET", "/scheduler/stats") => {
            respond(&mut stream, 200, &serde_json::to_value(scheduler.stats()).unwrap());
        }
        _ => respond(&mut stream, 404, &serde_json::json!({"error": "not found"})),
    }
}

/// 启动门控服务（后台线程），返回端口与令牌。
pub fn start(gate: Arc<Gate>, scheduler: Arc<Scheduler>, token: String) -> std::io::Result<CoreServer> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let token_clone = token.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if let Ok(stream) = stream {
                let (g, s, t) = (gate.clone(), scheduler.clone(), token_clone.clone());
                std::thread::spawn(move || handle(stream, g, s, t));
            }
        }
    });
    Ok(CoreServer { port, token })
}
