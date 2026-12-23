//! 模型调用层（换脑子第一阶段）：llm.py + apiswitch.py 的 Rust 等价。
//! Anthropic / OpenAI / OpenAI 兼容（Gemini、DeepSeek、智谱等）三协议；
//! 预算熔断与 429 分类重试与 Python 版一致；系统代理自动跟随
//! （环境变量优先，其次 Windows 注册表 Internet Settings）。

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::store::{self, Paths};

const RETRY_DELAYS: [u64; 3] = [2, 5, 10];

#[derive(Debug, Clone)]
pub struct LlmError {
    pub message: String,
    pub status: Option<u16>,
    pub detail: String,
    pub retryable: bool,
    pub kind: String,
    pub retry_after: Option<f64>,
    pub next_retry_at: Option<f64>,
}

impl LlmError {
    pub fn friendly(&self) -> String {
        if matches!(self.status, Some(500 | 502 | 503 | 504)) {
            return "模型正忙，稍后再试。".into();
        }
        let base = match self.kind.as_str() {
            "daily_quota" | "daily_budget" => {
                Some("今天的模型额度已用完，已停止自动重试。")
            }
            "background_budget" => {
                return "后台任务已达到今日预算上限，已让出额度给你的主动任务。".into()
            }
            "minute_rate_limit" | "minute_budget" | "cooldown" => {
                Some("模型请求太频繁，已暂停自动重试。")
            }
            _ if self.status == Some(429) => Some("模型额度受限，已停止自动重试。"),
            _ => None,
        };
        if let Some(base) = base {
            let mut s = base.to_string();
            if let Some(at) = self.next_retry_at {
                s.push_str(&format!(
                    "下次可重试时间约 {}。",
                    store::fmt_local(at, "%m-%d %H:%M:%S")
                ));
            }
            return s;
        }
        match self.status {
            Some(408) | None => "网络不太顺，稍后再试。".into(),
            Some(401 | 403) => "API key 或权限有问题，去设置里检查一下。".into(),
            Some(400) => {
                "请求没被模型服务接受，是我这边的格式问题，已记录原因，稍后再试。".into()
            }
            Some(code) => format!("模型服务出错（HTTP {code}），稍后再试。"),
        }
    }
}

fn parse_retry_after(headers: &[(String, String)], body: &str) -> Option<f64> {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("retry-after") {
            if let Ok(n) = v.trim().parse::<f64>() {
                return Some(n.max(0.0));
            }
        }
    }
    let re = regex::Regex::new(
        r"(?i)retry(?:Delay|_delay)[^0-9]{0,30}([0-9]+(?:\.[0-9]+)?)\s*s?",
    )
    .unwrap();
    re.captures(body)
        .and_then(|c| c[1].parse::<f64>().ok())
}

/// (kind, retry_after, retryable)，与 Python _classify_429 一致。
pub fn classify_429(body: &str, headers: &[(String, String)]) -> (String, Option<f64>, bool) {
    let low = body.to_lowercase();
    let retry_after = parse_retry_after(headers, body);
    let explicit_daily = [
        "perday",
        "per day",
        "daily",
        "requestsperday",
        "generatecontentrequestsperday",
        "per_day",
        "day limit",
    ]
    .iter()
    .any(|x| low.contains(x));
    let explicit_minute = [
        "perminute",
        "per minute",
        "per_minute",
        "requestsperminute",
        "generatecontentrequestsperminute",
        "rpm",
        "minute limit",
    ]
    .iter()
    .any(|x| low.contains(x));
    if explicit_daily && !explicit_minute {
        return ("daily_quota".into(), retry_after, false);
    }
    if explicit_minute {
        return ("minute_rate_limit".into(), retry_after, true);
    }
    if let Some(ra) = retry_after {
        if ra <= 120.0 {
            return ("minute_rate_limit".into(), retry_after, true);
        }
        if ra > 3600.0 {
            return ("daily_quota".into(), retry_after, false);
        }
    }
    ("quota_unknown".into(), retry_after, false)
}

// ---------------------------------------------------------------- 代理
fn env_proxy() -> Option<String> {
    for k in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

#[cfg(windows)]
fn registry_proxy() -> Option<String> {
    // 只读 Internet Settings 的 ProxyEnable/ProxyServer（与 Python apiswitch 同口径）
    use std::os::windows::process::CommandExt as _;
    let out = std::process::Command::new("reg.exe")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "/v",
            "ProxyEnable",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !text.contains("0x1") {
        return None;
    }
    let out = std::process::Command::new("reg.exe")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "/v",
            "ProxyServer",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let server = text
        .lines()
        .find(|l| l.contains("ProxyServer"))
        .and_then(|l| l.split_whitespace().last())
        .unwrap_or("")
        .to_string();
    if server.is_empty() {
        return None;
    }
    let server = if server.contains('=') {
        let parts: Vec<(&str, &str)> = server
            .split(';')
            .filter_map(|s| s.split_once('='))
            .collect();
        parts
            .iter()
            .find(|(k, _)| *k == "https")
            .or_else(|| parts.iter().find(|(k, _)| *k == "http"))
            .map(|(_, v)| v.to_string())
            .unwrap_or(server)
    } else {
        server
    };
    Some(if server.contains("://") {
        server
    } else {
        format!("http://{server}")
    })
}
#[cfg(not(windows))]
fn registry_proxy() -> Option<String> {
    None
}

/// 本地代理端口是否活着：host 是 localhost/127.0.0.1 时 TCP 探活，
/// 失效（如环境变量残留旧端口 62310）视为不可用。远程代理不探活。
fn proxy_alive(proxy: &str) -> bool {
    let rest = proxy.split("://").nth(1).unwrap_or(proxy);
    let hostport = rest.split('/').next().unwrap_or("");
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.trim_matches(['[', ']']), p.parse::<u16>().unwrap_or(0)),
        None => (hostport, 0),
    };
    if port == 0 {
        return false;
    }
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    let addr = format!("127.0.0.1:{port}");
    match addr.to_socket_addrs().ok().and_then(|mut a| a.next()) {
        Some(sa) => TcpStream::connect_timeout(&sa, Duration::from_millis(300)).is_ok(),
        None => false,
    }
}

/// 统一代理解析（P0 代理统一）：环境变量优先，但本地端口失效时
/// 自动落到 Windows 注册表系统代理；两者都失效则直连。
/// 模型/搜索/抓取/MCP 共用同一结果，60 秒缓存（代理软件换端口可自愈）。
/// 不改用户系统环境变量。
pub fn resolved_proxy() -> Option<String> {
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock() {
        if let Some((at, ref v)) = *guard {
            if at.elapsed() < Duration::from_secs(60) {
                return v.clone();
            }
        }
    }
    let picked = env_proxy()
        .filter(|p| proxy_alive(p))
        .or_else(|| registry_proxy().filter(|p| proxy_alive(p)));
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), picked.clone()));
    }
    picked
}

/// 给子进程（MCP）用的统一代理环境：与模型/搜索同一解析结果。
pub fn proxy_env() -> Vec<(String, String)> {
    let no_proxy = {
        let cur = std::env::var("NO_PROXY")
            .or_else(|_| std::env::var("no_proxy"))
            .unwrap_or_default();
        let mut parts: Vec<String> = cur
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        for h in ["localhost", "127.0.0.1", "::1"] {
            if !parts.iter().any(|x| x == h) {
                parts.push(h.to_string());
            }
        }
        parts.join(",")
    };
    match resolved_proxy() {
        Some(p) => vec![
            ("HTTP_PROXY".into(), p.clone()),
            ("HTTPS_PROXY".into(), p.clone()),
            ("http_proxy".into(), p.clone()),
            ("https_proxy".into(), p),
            ("NO_PROXY".into(), no_proxy.clone()),
            ("no_proxy".into(), no_proxy),
        ],
        None => vec![
            ("NO_PROXY".into(), no_proxy.clone()),
            ("no_proxy".into(), no_proxy),
        ],
    }
}

fn no_proxy_match(host: &str) -> bool {
    if host == "localhost" || host == "127.0.0.1" || host == "::1" {
        return true;
    }
    for k in ["NO_PROXY", "no_proxy"] {
        if let Ok(v) = std::env::var(k) {
            for pat in v.split(',') {
                let pat = pat.trim().trim_start_matches('.').to_lowercase();
                if !pat.is_empty()
                    && (host == pat || host.ends_with(&format!(".{pat}")))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or("")
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or("")
        .to_lowercase()
}

/// use_proxy: None=跟随系统（模型调用）；Some(false)=直连；Some(true)=强制代理。
fn http_agent_redirects(
    use_proxy: Option<bool>,
    timeout_secs: u64,
    redirects: usize,
) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .redirects(redirects as u32)
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs.max(5)));
    let want = use_proxy.unwrap_or(true);
    if want {
        if let Some(proxy) = resolved_proxy() {
            if let Ok(p) = ureq::Proxy::new(&proxy) {
                builder = builder.proxy(p);
            }
        }
    }
    builder.build()
}

fn agent_for_redirects(
    url: &str,
    use_proxy: Option<bool>,
    timeout_secs: u64,
    redirects: usize,
) -> ureq::Agent {
    if no_proxy_match(&host_of(url)) {
        http_agent_redirects(Some(false), timeout_secs, redirects)
    } else {
        http_agent_redirects(use_proxy, timeout_secs, redirects)
    }
}

pub struct HttpResult {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub charset: String,
}

/// 通用 HTTP 请求（模型/搜索/抓取/key 验证共用）。
/// max_bytes 边读边限；返回 Err(人话) 仅限网络层失败，HTTP 错误码走 Ok。
pub fn http_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    use_proxy: Option<bool>,
    max_bytes: usize,
) -> Result<HttpResult, String> {
    http_request_inner(method, url, headers, body, timeout_secs, use_proxy, max_bytes, 5)
}

/// 不自动跟随重定向：web_fetch 逐跳复检 SSRF 用。
pub fn http_request_no_redirect(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    use_proxy: Option<bool>,
    max_bytes: usize,
) -> Result<HttpResult, String> {
    http_request_inner(method, url, headers, body, timeout_secs, use_proxy, max_bytes, 0)
}

fn http_request_inner(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    use_proxy: Option<bool>,
    max_bytes: usize,
    redirects: usize,
) -> Result<HttpResult, String> {
    let agent = agent_for_redirects(url, use_proxy, timeout_secs, redirects);
    let mut req = agent.request(method, url);
    req = req.set(
        "User-Agent",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
    );
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = match body {
        Some(data) => req.send_bytes(data),
        None => req.call(),
    };
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(e.to_string()),
    };
    let status = resp.status();
    let headers: Vec<(String, String)> = resp
        .headers_names()
        .iter()
        .filter_map(|n| resp.header(n).map(|v| (n.clone(), v.to_string())))
        .collect();
    let charset = resp
        .header("content-type")
        .and_then(|ct| {
            ct.split(';')
                .find_map(|p| p.trim().strip_prefix("charset="))
                .map(|c| c.trim().to_lowercase())
        })
        .unwrap_or_else(|| "utf-8".into());
    let mut buf = Vec::new();
    let mut reader = resp.into_reader();
    let mut chunk = [0u8; 65536];
    loop {
        if buf.len() > max_bytes {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(max_bytes + 1 - buf.len().min(max_bytes + 1));
                buf.extend_from_slice(&chunk[..take]);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    buf.truncate(max_bytes);
    Ok(HttpResult {
        status,
        headers,
        body: buf,
        charset,
    })
}

/// HTTP 错误状态 -> LlmError（post_json 与流式共用同一分类口径）。
fn err_from_status(status: u16, headers: &[(String, String)], raw: &[u8]) -> LlmError {
    let body = store::truncate_chars(&String::from_utf8_lossy(raw), 4000);
    if status == 429 {
        let (kind, retry_after, retryable) = classify_429(&body, headers);
        LlmError {
            message: "HTTP 429".into(),
            status: Some(429),
            detail: body,
            retryable,
            kind,
            retry_after,
            next_retry_at: None,
        }
    } else {
        LlmError {
            message: format!("HTTP {status}"),
            status: Some(status),
            detail: body,
            retryable: matches!(status, 408 | 425 | 500 | 502 | 503 | 504),
            kind: if matches!(status, 401 | 403) {
                "permission".into()
            } else {
                String::new()
            },
            retry_after: None,
            next_retry_at: None,
        }
    }
}

fn post_json(
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
) -> Result<Value, LlmError> {
    let data = serde_json::to_vec(payload).unwrap_or_default();
    match http_request("POST", url, headers, Some(&data), 180, None, 8 * 1024 * 1024) {
        Ok(res) if res.status < 400 => {
            serde_json::from_slice(&res.body).map_err(|e| LlmError {
                message: format!("响应解析失败: {e}"),
                status: Some(res.status),
                detail: String::new(),
                retryable: false,
                kind: String::new(),
                retry_after: None,
                next_retry_at: None,
            })
        }
        Ok(res) => Err(err_from_status(res.status, &res.headers, &res.body)),
        Err(e) => Err(LlmError {
            message: format!("网络错误: {e}"),
            status: None,
            detail: e,
            retryable: true,
            kind: String::new(),
            retry_after: None,
            next_retry_at: None,
        }),
    }
}

fn log_llm(paths: &Paths, msg: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(&paths.agent_dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.agent_dir.join("llm.log"))
    {
        let _ = writeln!(
            f,
            "{} {}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"),
            msg
        );
    }
}

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

pub struct LlmReply {
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub assistant: Value,
}

pub struct Llm {
    pub provider: String,
    key: String,
    pub model: String,
    base: String,
    pub max_tokens: i64,
    pub think: String,
    anthropic: bool,
}

impl Llm {
    pub fn from_cfg(cfg: &Map<String, Value>) -> Self {
        let provider = store::cfg_str(cfg, "provider").to_string();
        // 测试钩子：仅显式 CORE_BRAIN_TEST_MODE=1 时允许 mock 端点覆盖，
        // 真机验收不烧真额度；日常运行不设此变量即无此路径。
        let test_mode = std::env::var("CORE_BRAIN_TEST_MODE").as_deref() == Ok("1");
        let base = if test_mode {
            std::env::var("CORE_BRAIN_BASE_URL_OVERRIDE")
                .unwrap_or_else(|_| store::cfg_str(cfg, "base_url").to_string())
        } else {
            store::cfg_str(cfg, "base_url").to_string()
        };
        let key = if test_mode {
            std::env::var("CORE_BRAIN_API_KEY_OVERRIDE")
                .unwrap_or_else(|_| store::cfg_str(cfg, "api_key").to_string())
        } else {
            store::cfg_str(cfg, "api_key").to_string()
        };
        Llm {
            anthropic: provider == "anthropic",
            provider,
            key,
            model: store::cfg_str(cfg, "model").to_string(),
            base: base.trim_end_matches('/').to_string(),
            max_tokens: store::cfg_i64(cfg, "max_tokens", 4096),
            think: {
                let t = store::cfg_str(cfg, "think_level");
                if t.is_empty() { "off".into() } else { t.into() }
            },
        }
    }

    pub fn complete(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
        purpose: &str,
        on_retry: &dyn Fn(u32, f64),
    ) -> Result<LlmReply, LlmError> {
        self.complete_inner(paths, cfg, system, messages, tools, purpose, on_retry, None)
    }

    /// 流式版：文本增量经 on_text 逐段回调（语音分句播报用），
    /// 预算/429/重试口径与 complete 一致；已回调出文本后出错不再
    /// 重试（防已念出口的内容重复念）。Anthropic 暂无流式实现，
    /// 整段文本一次性回调，行为等价旧路径。
    pub fn complete_streaming(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
        purpose: &str,
        on_retry: &dyn Fn(u32, f64),
        on_text: &dyn Fn(&str),
    ) -> Result<LlmReply, LlmError> {
        self.complete_inner(
            paths, cfg, system, messages, tools, purpose, on_retry, Some(on_text),
        )
    }

    fn complete_inner(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
        purpose: &str,
        on_retry: &dyn Fn(u32, f64),
        on_text: Option<&dyn Fn(&str)>,
    ) -> Result<LlmReply, LlmError> {
        let emitted = std::cell::Cell::new(false);
        let tracking = |t: &str| {
            if !t.is_empty() {
                emitted.set(true);
            }
            if let Some(cb) = on_text {
                cb(t);
            }
        };
        let mut attempt: u32 = 0;
        let mut rate_retries: u32 = 0;
        let mut waited = 0.0;
        // Sleep before dispatch. No tool call or message is replayed.

        loop {
            if super::super::stopped() {
                return Err(LlmError {message:"已停止。".into(),status:None,detail:String::new(),
                    retryable:false,kind:"cancelled".into(),retry_after:None,next_retry_at:None});
            }
            let (allowed, reason, snap) =
                store::budget_check_and_record(paths, cfg, purpose);
            if !allowed {
                if purpose=="user" && !emitted.get() && (reason=="minute_budget"
                    || (reason=="cooldown" && snap["cooldown_kind"]=="minute_budget")) {
                    if let Some(at)=snap["next_retry_at"].as_f64() {
                        let delay=(at-store::now_ts()).max(0.)+0.15;
                        if delay<=61. && waited+delay<=125. {
                            waited+=delay;
                            on_retry(0,delay);
                            let until=Instant::now()+Duration::from_secs_f64(delay);
                            while Instant::now()<until && !super::super::stopped(){
                                std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
                            }
                            continue;
                        }
                    }
                }
                return Err(LlmError {
                    message: "本地请求预算熔断".into(),
                    status: Some(429),
                    detail: reason.clone(),
                    retryable: false,
                    kind: reason,
                    retry_after: None,
                    next_retry_at: snap
                        .get("next_retry_at")
                        .and_then(|v| v.as_f64()),
                });
            }
            let result = if self.anthropic {
                let r = self.anthropic(system, messages, tools);
                if let (Ok(reply), Some(_)) = (&r, on_text) {
                    if !reply.text.is_empty() {
                        tracking(&reply.text);
                    }
                }
                r
            } else if on_text.is_some() {
                self.openai_stream(system, messages, tools, &tracking)
            } else {
                self.openai(system, messages, tools)
            };
            match result {
                Ok(r) => return Ok(r),
                Err(mut e) => {
                    if emitted.get() {
                        // 已有文本念出口，重试会重复念，直接报错
                        return Err(e);
                    }
                    log_llm(
                        paths,
                        &format!(
                            "complete failed status={:?} kind={} retryable={} attempt={} detail={}",
                            e.status,
                            e.kind,
                            e.retryable,
                            attempt,
                            store::truncate_chars(&e.detail, 600)
                        ),
                    );
                    let delay: f64;
                    if e.status == Some(429) {
                        if e.kind == "daily_quota" {
                            let cooldown = e.retry_after.unwrap_or(3600.0);
                            e.next_retry_at =
                                Some(store::budget_set_cooldown(paths, cooldown, &e.kind));
                            return Err(e);
                        }
                        if e.kind != "minute_rate_limit" || rate_retries >= 2 {
                            let cooldown = e.retry_after.unwrap_or(300.0).min(3600.0);
                            let kind = if e.kind.is_empty() {
                                "quota_unknown"
                            } else {
                                &e.kind
                            };
                            e.next_retry_at =
                                Some(store::budget_set_cooldown(paths, cooldown, kind));
                            return Err(e);
                        }
                        let d = e.retry_after.unwrap_or(60.0);
                        if d > 120.0 {
                            e.next_retry_at =
                                Some(store::budget_set_cooldown(paths, d, &e.kind));
                            return Err(e);
                        }
                        delay = d.clamp(1.0, 120.0);
                        rate_retries += 1;
                        attempt += 1;
                    } else {
                        if !e.retryable || attempt as usize >= RETRY_DELAYS.len() {
                            return Err(e);
                        }
                        delay = RETRY_DELAYS[attempt as usize] as f64;
                        attempt += 1;
                    }
                    on_retry(attempt, delay);
                    let until=Instant::now()+Duration::from_secs_f64(delay);
                    while Instant::now()<until && !super::super::stopped(){
                        std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
                    }
                }
            }
        }
    }

    fn anthropic(
        &self,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<LlmReply, LlmError> {
        let mut payload = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "messages": messages,
        });
        if !matches!(self.think.as_str(), "off" | "") {
            let budget = match self.think.as_str() {
                "minimal" => 1024,
                "low" => 2048,
                "medium" | "on" => 8192,
                "high" => 16384,
                _ => 8192,
            };
            payload["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
            payload["max_tokens"] = json!(self.max_tokens.max(budget + 1024));
        }
        if let Some(tools) = tools {
            payload["tools"] = Value::Array(
                tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t["name"],
                            "description": t["description"],
                            "input_schema": t["schema"],
                        })
                    })
                    .collect(),
            );
        }
        let headers = vec![
            ("x-api-key".into(), self.key.clone()),
            ("anthropic-version".into(), "2023-06-01".into()),
            ("content-type".into(), "application/json".into()),
        ];
        let data = post_json(&format!("{}/v1/messages", self.base), &headers, &payload)?;
        let blocks = data
            .get("content")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let text: String = blocks
            .iter()
            .filter(|b| b["type"].as_str() == Some("text"))
            .filter_map(|b| b["text"].as_str())
            .collect();
        let calls = blocks
            .iter()
            .filter(|b| b["type"].as_str() == Some("tool_use"))
            .map(|b| ToolCall {
                id: b["id"].as_str().unwrap_or("").to_string(),
                name: b["name"].as_str().unwrap_or("").to_string(),
                input: b.get("input").cloned().unwrap_or_else(|| json!({})),
            })
            .collect();
        Ok(LlmReply {
            text,
            calls,
            assistant: json!({"role": "assistant", "content": blocks}),
        })
    }

    /// 部分模型对 max_tokens 有硬上限，超了整请求 400
    /// （2026-12-17 实证：glm-4v-flash 限 [1,1024]，默认 4096
    /// 被智谱拒，语音/聊天全断）。按模型钳制，不改用户配置。
    fn effective_max_tokens(&self) -> i64 {
        let m = self.model.to_lowercase();
        if self.provider == "deepseek" || self.base.contains("api.deepseek.com") {
            // 官方：max_tokens 取值 [1, 384K]，思考 token 计入其中；
            // 思考开时默认 64K。配置默认 4096 会让思考把额度吃光、
            // 正文为空，思考开时抬到至少 8192。
            let floor = if matches!(self.think.as_str(), "off" | "") {
                1
            } else {
                8192
            };
            return self.max_tokens.clamp(floor, 384_000);
        }
        if self.base.contains("moonshot.cn") || self.base.contains("moonshot.ai") {
            // Kimi k2.6 官方：max_tokens 默认 32768，思考开时建议
            // >=16000（思考 token 计入额度，太小正文为空）。
            let floor = if matches!(self.think.as_str(), "off" | "") { 1 } else { 16000 };
            return self.max_tokens.clamp(floor, 98_304);
        }
        if self.base.contains("dashscope.aliyuncs.com") {
            // 千问 qwen3.7-plus 官方示例 max_tokens=65536；思考
            // 默认开，思考开时抬到至少 8192 防正文被思考吃光。
            let floor = if matches!(self.think.as_str(), "off" | "") { 1 } else { 8192 };
            return self.max_tokens.clamp(floor, 65_536);
        }
        let cap = if m.starts_with("glm-4v") { 1024 } else { i64::MAX };
        self.max_tokens.clamp(1, cap)
    }

    fn openai_payload(
        &self,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Value {
        let mut msgs = vec![json!({"role": "system", "content": system})];
        msgs.extend(messages.iter().cloned());
        let mut payload = json!({
            "model": self.model,
            "messages": msgs,
            "max_tokens": self.effective_max_tokens(),
        });
        if self.provider == "deepseek" || self.base.contains("api.deepseek.com") {
            // 官方：thinking 默认开，{type: enabled|disabled} 控制；
            // reasoning_effort 只认 low/high/max（none=关思考）。
            // Core 档位 off/low/medium/high 映射过去，不直发 medium。
            let effort = match self.think.as_str() {
                "off" | "" => None,
                "minimal" | "low" => Some("low"),
                "high" => Some("max"),
                _ => Some("high"), // medium / on
            };
            payload["thinking"] = json!({
                "type": if effort.is_none() { "disabled" } else { "enabled" }
            });
            if let Some(e) = effort {
                payload["reasoning_effort"] = json!(e);
            }
        } else if self.base.contains("moonshot.cn") || self.base.contains("moonshot.ai") {
            // Kimi k2.6 官方：thinking{type:enabled|disabled}，
            // 不认 reasoning_effort；采样参数固定，不发 temperature。
            let on = !matches!(self.think.as_str(), "off" | "");
            payload["thinking"] = json!({"type": if on { "enabled" } else { "disabled" }});
        } else if self.base.contains("dashscope.aliyuncs.com") {
            // 千问官方：enable_thinking 顶层布尔（默认开，须显式
            // 设置）+ thinking_budget 限思考长度；不发 reasoning_effort。
            let on = !matches!(self.think.as_str(), "off" | "");
            payload["enable_thinking"] = json!(on);
            if on {
                let budget = match self.think.as_str() {
                    "minimal" | "low" => 2048,
                    "high" => 32768,
                    _ => 8192,
                };
                payload["thinking_budget"] = json!(budget);
            }
        } else if !matches!(self.think.as_str(), "off" | "" | "on")
            && !self.base.contains("bigmodel.cn")
        {
            payload["reasoning_effort"] = json!(self.think);
        }
        if let Some(tools) = tools {
            payload["tools"] = Value::Array(
                tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t["name"],
                                "description": t["description"],
                                "parameters": t["schema"],
                            }
                        })
                    })
                    .collect(),
            );
        }
        payload
    }

    /// Gemini OpenAI 兼容端点要求回放的 functionCall 带
    /// extra_content.google.thought_signature，缺失直接 400
    /// （2026-12-16 实证：语音流式重建 assistant 时丢了它，
    /// 工具链第一步后全断，用户听到「模型拒绝」）。
    /// 优先保留服务端给的真签名；没有时填官方文档的占位签名
    /// skip_thought_signature_validator，避免整轮报废。
    fn ensure_thought_signature(&self, assistant: &mut Value) {
        if !self.base.contains("generativelanguage") {
            return;
        }
        if let Some(tcs) = assistant
            .get_mut("tool_calls")
            .and_then(|v| v.as_array_mut())
        {
            for tc in tcs.iter_mut() {
                let has = tc
                    .pointer("/extra_content/google/thought_signature")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if !has {
                    tc["extra_content"] = json!({
                        "google": {"thought_signature": "skip_thought_signature_validator"}
                    });
                }
            }
        }
    }

    fn openai(
        &self,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<LlmReply, LlmError> {
        let payload = self.openai_payload(system, messages, tools);
        let headers = vec![
            ("Authorization".into(), format!("Bearer {}", self.key)),
            ("content-type".into(), "application/json".into()),
        ];
        let data = post_json(
            &format!("{}/chat/completions", self.base),
            &headers,
            &payload,
        )?;
        let mut m = data
            .get("choices")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("message"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.ensure_thought_signature(&mut m);
        let text = m["content"].as_str().unwrap_or("").to_string();
        let mut calls = Vec::new();
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                let f = tc.get("function").cloned().unwrap_or_else(|| json!({}));
                let args = f["arguments"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or_else(|| json!({}));
                calls.push(ToolCall {
                    id: tc["id"].as_str().unwrap_or("").to_string(),
                    name: f["name"].as_str().unwrap_or("").to_string(),
                    input: args,
                });
            }
        }
        Ok(LlmReply {
            text,
            calls,
            assistant: m,
        })
    }

    /// OpenAI 兼容 SSE 流式：delta.content 逐段回调 on_text，
    /// delta.tool_calls 按 index 累积 id/name/arguments。
    /// 服务端不认 stream 直接报错时由上层按普通错误处理（不静默降级，
    /// 防预算双扣）；Gemini 兼容端点支持 stream。
    fn openai_stream(
        &self,
        system: &str,
        messages: &[Value],
        tools: Option<&[Value]>,
        on_text: &dyn Fn(&str),
    ) -> Result<LlmReply, LlmError> {
        let mut payload = self.openai_payload(system, messages, tools);
        payload["stream"] = json!(true);
        let url = format!("{}/chat/completions", self.base);
        let agent = agent_for_redirects(&url, None, 180, 5);
        let data = serde_json::to_vec(&payload).unwrap_or_default();
        let resp = agent
            .post(&url)
            .set(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
            )
            .set("Authorization", &format!("Bearer {}", self.key))
            .set("content-type", "application/json")
            .set("accept", "text/event-stream")
            .send_bytes(&data);
        let resp = match resp {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => {
                return Err(LlmError {
                    message: format!("网络错误: {e}"),
                    status: None,
                    detail: e.to_string(),
                    retryable: true,
                    kind: String::new(),
                    retry_after: None,
                    next_retry_at: None,
                })
            }
        };
        let status = resp.status();
        if status >= 400 {
            let headers: Vec<(String, String)> = resp
                .headers_names()
                .iter()
                .filter_map(|n| resp.header(n).map(|v| (n.clone(), v.to_string())))
                .collect();
            let mut raw = Vec::new();
            let _ = resp.into_reader().take(64 * 1024).read_to_end(&mut raw);
            return Err(err_from_status(status, &headers, &raw));
        }
        let mut text = String::new();
        // DeepSeek 思考模式：delta.reasoning_content 先于正文到达，
        // 带 tools 的后续请求必须原样回放，丢了直接 400。
        let mut reasoning = String::new();
        // index -> (id, name, arguments, extra_content)
        // extra_content 含 Gemini thought_signature，回放时必须原样带回
        let mut calls_acc: std::collections::BTreeMap<
            usize,
            (String, String, String, Option<Value>),
        > = std::collections::BTreeMap::new();
        let reader = BufReader::new(resp.into_reader());
        for line in reader.lines() {
            let line = line.map_err(|e| LlmError {
                message: format!("网络错误: {e}"),
                status: None,
                detail: e.to_string(),
                retryable: true,
                kind: String::new(),
                retry_after: None,
                next_retry_at: None,
            })?;
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(err) = v.get("error") {
                let msg = err["message"].as_str().unwrap_or("流式响应错误").to_string();
                return Err(LlmError {
                    message: msg.clone(),
                    status: Some(status),
                    detail: msg,
                    retryable: false,
                    kind: String::new(),
                    retry_after: None,
                    next_retry_at: None,
                });
            }
            let Some(delta) = v
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("delta"))
            else {
                continue;
            };
            // content 可能是字符串或分段数组（兼容端点两种都见过）
            let piece: String = match &delta["content"] {
                Value::String(t) => t.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
                _ => String::new(),
            };
            if let Some(r) = delta["reasoning_content"].as_str() {
                reasoning.push_str(r);
            }
            if !piece.is_empty() {
                text.push_str(&piece);
                on_text(&piece);
            }
            if let Some(tcs) = delta["tool_calls"].as_array() {
                for tc in tcs {
                    let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                    let entry = calls_acc.entry(idx).or_default();
                    if let Some(id) = tc["id"].as_str() {
                        if !id.is_empty() {
                            entry.0 = id.to_string();
                        }
                    }
                    if let Some(name) = tc["function"]["name"].as_str() {
                        if !name.is_empty() {
                            entry.1 = name.to_string();
                        }
                    }
                    if let Some(args) = tc["function"]["arguments"].as_str() {
                        entry.2.push_str(args);
                    }
                    if let Some(extra) = tc.get("extra_content") {
                        if !extra.is_null() {
                            entry.3 = Some(extra.clone());
                        }
                    }
                }
            }
        }
        let mut calls = Vec::new();
        let mut assistant_calls = Vec::new();
        for (_, (id, name, args, extra)) in calls_acc {
            if name.is_empty() {
                continue;
            }
            let input = serde_json::from_str::<Value>(&args).unwrap_or_else(|_| json!({}));
            let mut ac = json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": args},
            });
            if let Some(extra) = extra {
                ac["extra_content"] = extra;
            }
            assistant_calls.push(ac);
            calls.push(ToolCall { id, name, input });
        }
        let mut assistant = json!({"role": "assistant", "content": text});
        if !reasoning.is_empty() {
            assistant["reasoning_content"] = json!(reasoning);
        }
        if !assistant_calls.is_empty() {
            assistant["tool_calls"] = Value::Array(assistant_calls);
        }
        self.ensure_thought_signature(&mut assistant);
        Ok(LlmReply {
            text,
            calls,
            assistant,
        })
    }

    pub fn append_tool_results(
        &self,
        messages: &mut Vec<Value>,
        assistant: Value,
        calls: &[ToolCall],
        results: &[String],
    ) {
        messages.push(assistant);
        if self.anthropic {
            let content: Vec<Value> = calls
                .iter()
                .zip(results)
                .map(|(c, r)| {
                    json!({"type": "tool_result", "tool_use_id": c.id, "content": r})
                })
                .collect();
            messages.push(json!({"role": "user", "content": content}));
        } else {
            for (c, r) in calls.iter().zip(results) {
                messages.push(json!({
                    "role": "tool", "tool_call_id": c.id, "content": r
                }));
            }
        }
    }
}

// ---------------------------------------------------------------- apiswitch
pub struct Provider {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub base_url: &'static str,
    pub model: &'static str,
}

pub const PROVIDERS: &[Provider] = &[
    Provider { id: "gemini", label: "Gemini（谷歌）", provider: "compatible", base_url: "https://generativelanguage.googleapis.com/v1beta/openai", model: "gemini-3.5-flash-lite" },
    Provider { id: "deepseek", label: "DeepSeek", provider: "deepseek", base_url: "https://api.deepseek.com", model: "deepseek-flash" },
    Provider { id: "agnes-cn", label: "Agnes（中国站）", provider: "compatible", base_url: "https://api.agnes-ai.cn/v1", model: "agnes-3.0-flash" },
    Provider { id: "agnes-intl", label: "Agnes（国际站）", provider: "compatible", base_url: "https://apihub.agnes-ai.com/v1", model: "agnes-3.0-flash" },
    Provider { id: "zhipu", label: "智谱 GLM", provider: "compatible", base_url: "https://open.bigmodel.cn/api/paas/v4", model: "glm-4v-flash" },
    Provider { id: "kimi", label: "Kimi（月之暗面）", provider: "compatible", base_url: "https://api.moonshot.cn/v1", model: "kimi-k2.6" },
    Provider { id: "qwen", label: "通义千问", provider: "compatible", base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1", model: "qwen3.7-plus" },
    Provider { id: "openai", label: "OpenAI", provider: "openai", base_url: "https://api.openai.com/v1", model: "gpt-4o-mini" },
    Provider { id: "anthropic", label: "Anthropic Claude", provider: "anthropic", base_url: "https://api.anthropic.com", model: "claude-sonnet-4-5" },
];

const AMBIGUOUS: [&str; 6] = ["deepseek", "agnes-cn", "agnes-intl", "kimi", "qwen", "openai"];

pub fn provider_by_id(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.id == id)
}

pub fn detect_key(key: &str) -> (Option<String>, Vec<String>) {
    let k = key.trim();
    if k.starts_with("AIza") {
        return (Some("gemini".into()), vec!["gemini".into()]);
    }
    if k.starts_with("sk-ant-") {
        return (Some("anthropic".into()), vec!["anthropic".into()]);
    }
    if k.starts_with("sk-proj-") || k.starts_with("sk-svcacct-") {
        return (Some("openai".into()), vec!["openai".into()]);
    }
    let zhipu = regex::Regex::new(r"^[0-9a-fA-F]{32}\.[A-Za-z0-9_\-]+$").unwrap();
    if zhipu.is_match(k) {
        return (Some("zhipu".into()), vec!["zhipu".into()]);
    }
    if k.starts_with("sk-") {
        return (None, AMBIGUOUS.iter().map(|s| s.to_string()).collect());
    }
    (
        None,
        PROVIDERS.iter().map(|p| p.id.to_string()).collect(),
    )
}

pub fn current_label(cfg: &Map<String, Value>) -> (String, String) {
    let base = store::cfg_str(cfg, "base_url").to_lowercase();
    let model = store::cfg_str(cfg, "model").to_string();
    for p in PROVIDERS {
        if !base.is_empty()
            && base.trim_end_matches('/') == p.base_url.to_lowercase().trim_end_matches('/')
        {
            return (p.label.to_string(), model);
        }
    }
    if base.contains("generativelanguage") {
        return ("Gemini（谷歌）".into(), model);
    }
    let provider = store::cfg_str(cfg, "provider");
    (
        if provider.is_empty() { "未知".into() } else { provider.into() },
        model,
    )
}

fn pick_model(ids: &[String], preferred: &str) -> String {
    if ids.iter().any(|i| i == preferred) {
        return preferred.to_string();
    }
    // 首选不在列表时的同族回退（都须识图+工具，官方确认）：
    // Kimi 别被通用打分选成贵的 k3，千问别选纯文本旧 plus。
    const FALLBACKS: [&str; 6] = [
        "kimi-k2.6", "kimi-k2.7-code", "qwen3.7-plus", "qwen3.7-flash",
        "qwen3-vl-plus", "glm-4v-flash",
    ];
    if let Some(v) = FALLBACKS.iter().find(|f| ids.iter().any(|i| i == *f)) {
        return v.to_string();
    }
    // 接管要识图：首选不在列表时优先同族视觉 flash（如 glm-4v-flash），
    // 不要被通用打分选成纯文本 air/pro。
    if let Some(v) = ids.iter().find(|i| {
        let low = i.to_lowercase();
        low.contains("-4v-") || low.contains("vision")
    }) {
        return v.clone();
    }
    const SKIP: [&str; 10] = [
        "image", "video", "audio", "embed", "tts", "whisper", "dall", "sora",
        "moderation", "rerank",
    ];
    const PREFER: [&str; 7] = ["flash", "mini", "lite", "turbo", "chat", "plus", "air"];
    let mut cand: Vec<&String> = ids
        .iter()
        .filter(|i| {
            let low = i.to_lowercase();
            !SKIP.iter().any(|w| low.contains(w)) && !low.contains("voice")
        })
        .collect();
    if cand.is_empty() {
        return preferred.to_string();
    }
    cand.sort_by_key(|i| {
        let low = i.to_lowercase();
        let mut s = 0i64;
        for w in PREFER {
            if low.contains(w) {
                s -= 2;
            }
        }
        if low.contains("reasoner") || low.contains("thinking") || low.contains("pro") {
            s += 3;
        }
        (s, i.len())
    });
    cand[0].clone()
}

fn switch_request(
    method: &str,
    url: &str,
    key: &str,
    provider_id: &str,
    payload: Option<&Value>,
) -> Result<(u16, Value), String> {
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if provider_id == "anthropic" {
        headers.push(("x-api-key".into(), key.to_string()));
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    } else {
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    let body = payload.map(|p| serde_json::to_vec(p).unwrap_or_default());
    let res = http_request(
        method,
        url,
        &headers,
        body.as_deref(),
        15,
        None,
        2 * 1024 * 1024,
    )?;
    let value = serde_json::from_slice(&res.body).unwrap_or_else(|_| json!({}));
    Ok((res.status, value))
}

/// 验证 key：GET /models 优先，404/405 退回 1 token 最小对话。
/// 返回 (ok, 选定模型, 人话错误)。不记录 key。
pub fn verify_key(provider_id: &str, key: &str) -> (bool, String, String) {
    let p = match provider_by_id(provider_id) {
        Some(p) => p,
        None => return (false, String::new(), "未知服务商".into()),
    };
    let base = p.base_url.trim_end_matches('/');
    let models_url = format!(
        "{base}{}",
        if provider_id == "anthropic" { "/v1/models" } else { "/models" }
    );
    match switch_request("GET", &models_url, key, provider_id, None) {
        Ok((status, data)) if status < 400 => {
            let ids: Vec<String> = data
                .get("data")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| d["id"].as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let model = pick_model(&ids, p.model);
            // DeepSeek/Kimi/千问/Agnes 切换冒烟：/models 通不代表对话通
            // （余额不足 402、模型无权限、两站 key 混用都只在对话时爆）。
            // 关思考发 1 token 最小对话，通了才允许切换，免得切完全断。
            if matches!(provider_id, "deepseek" | "kimi" | "qwen" | "agnes-cn" | "agnes-intl") {
                // 各家关思考字段不同：DeepSeek/Kimi 用 thinking 对象，
                // 千问用 enable_thinking 布尔，Agnes 不发思考字段。
                let mut smoke = json!({
                    "model": model, "max_tokens": 1,
                    "messages": [{"role": "user", "content": "hi"}]
                });
                if provider_id == "qwen" {
                    smoke["enable_thinking"] = json!(false);
                } else if matches!(provider_id, "deepseek" | "kimi") {
                    smoke["thinking"] = json!({"type": "disabled"});
                }
                match switch_request(
                    "POST",
                    &format!("{base}/chat/completions"),
                    key,
                    provider_id,
                    Some(&smoke),
                ) {
                    Ok((s, _)) if s < 400 => {}
                    Ok((402, _)) => {
                        return (
                            false,
                            String::new(),
                            format!("{} 余额不足，先充值再切换，配置没有改动。", p.label),
                        );
                    }
                    Ok((s, _)) => {
                        return (
                            false,
                            String::new(),
                            format!("{} 对话冒烟失败（HTTP {s}），配置没有改动。", p.label),
                        );
                    }
                    Err(_) => {
                        return (
                            false,
                            String::new(),
                            format!("连不上 {}（网络或代理问题），配置没有改动。", p.label),
                        );
                    }
                }
            }
            return (true, model, String::new());
        }
        Ok((status, _)) if matches!(status, 400 | 401 | 403) => {
            return (
                false,
                String::new(),
                "key 无效或没有权限，检查有没有复制完整、是不是这家的 key。".into(),
            );
        }
        Ok((status, _)) if !matches!(status, 404 | 405) => {
            return (
                false,
                String::new(),
                format!("验证失败（HTTP {status}），稍后再试。"),
            );
        }
        Ok(_) => {} // 404/405 退回最小对话
        Err(_) => {
            return (
                false,
                String::new(),
                "连不上服务商（网络或代理问题），配置没有改动。".into(),
            );
        }
    }
    let (url, payload) = if provider_id == "anthropic" {
        (
            format!("{base}/v1/messages"),
            json!({"model": p.model, "max_tokens": 1,
                   "messages": [{"role": "user", "content": "hi"}]}),
        )
    } else {
        (
            format!("{base}/chat/completions"),
            json!({"model": p.model, "max_tokens": 1,
                   "messages": [{"role": "user", "content": "hi"}]}),
        )
    };
    match switch_request("POST", &url, key, provider_id, Some(&payload)) {
        Ok((status, _)) if status < 400 => (true, p.model.to_string(), String::new()),
        Ok((status, _)) if matches!(status, 401 | 403) => (
            false,
            String::new(),
            "key 无效或没有权限，检查有没有复制完整、是不是这家的 key。".into(),
        ),
        Ok((status, _)) => (
            false,
            String::new(),
            format!("验证失败（HTTP {status}），稍后再试。"),
        ),
        Err(_) => (
            false,
            String::new(),
            "连不上服务商（网络或代理问题），配置没有改动。".into(),
        ),
    }
}

/// 备份旧配置并写入新配置。返回备份路径。
pub fn apply_key(
    paths: &Paths,
    provider_id: &str,
    key: &str,
    model: &str,
) -> Result<String, String> {
    let p = provider_by_id(provider_id).ok_or("未知服务商")?;
    let mut cfg = store::load_config(paths);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut backup = String::new();
    if paths.config_path.exists() {
        let dst = PathBuf::from(format!(
            "{}.bak-{stamp}",
            paths.config_path.to_string_lossy()
        ));
        std::fs::copy(&paths.config_path, &dst).map_err(|e| e.to_string())?;
        backup = dst.to_string_lossy().to_string();
    }
    cfg.insert("provider".into(), json!(p.provider));
    cfg.insert("base_url".into(), json!(p.base_url));
    cfg.insert(
        "model".into(),
        json!(if model.is_empty() { p.model } else { model }),
    );
    cfg.insert("api_key".into(), json!(key.trim()));
    store::save_config(paths, &cfg)?;
    Ok(backup)
}

use std::path::PathBuf;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_429_daily_minute_unknown() {
        assert_eq!(
            classify_429("quota GenerateRequestsPerDayPerProject", &[]).0,
            "daily_quota"
        );
        let (kind, _, retryable) =
            classify_429("quota GenerateRequestsPerMinutePerProject", &[]);
        assert_eq!(kind, "minute_rate_limit");
        assert!(retryable);
        assert!(!classify_429("RESOURCE_EXHAUSTED", &[]).2);
        assert_eq!(
            classify_429("retryDelay: \"37s\"", &[]).0,
            "minute_rate_limit"
        );
    }

    #[test]
    fn detect_key_formats() {
        assert_eq!(detect_key("AIzaSyExample").0.as_deref(), Some("gemini"));
        assert_eq!(detect_key("sk-ant-api03-x").0.as_deref(), Some("anthropic"));
        assert_eq!(detect_key("sk-proj-x").0.as_deref(), Some("openai"));
        let zhipu = format!("{}.secretpart", "a".repeat(32));
        assert_eq!(detect_key(&zhipu).0.as_deref(), Some("zhipu"));
        assert!(detect_key("sk-ambiguous").0.is_none());
    }

    // TCP can split the headers and body. Closing with unread request data can
    // reset the connection on Windows even after write_all has succeeded.
    fn read_mock_request(stream: &TcpStream) -> (String, Value) {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        loop {
            let before = headers.len();
            assert!(reader.read_line(&mut headers).unwrap() > 0);
            if &headers[before..] == "\r\n" { break; }
        }
        let len = headers.lines().filter_map(|line| line.split_once(':'))
            .find(|(k,_)| k.eq_ignore_ascii_case("content-length"))
            .expect("expected Content-Length").1.trim().parse::<usize>().unwrap();
        assert!(len <= 1_048_576);
        let mut body = vec![0;len];
        reader.read_exact(&mut body).unwrap();
        (headers, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn mock_openai_roundtrip_with_tool_call() {
        // 本地 mock 模型端点：不烧真额度，验请求/工具调用解析
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (req,payload) = read_mock_request(&stream);
            assert_eq!(payload["tools"][0]["function"]["name"],"read_memory");
            assert!(req.contains("/chat/completions"));
            assert!(req.contains("Bearer test-key"));
            let body = json!({
                "choices": [{"message": {
                    "role": "assistant", "content": "",
                    "tool_calls": [{"id": "c1", "type": "function",
                        "function": {"name": "read_memory",
                                     "arguments": "{\"name\":\"MEMORY.md\"}"}}]
                }, "finish_reason": "tool_calls"}]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let mut cfg = Map::new();
        cfg.insert("provider".into(), json!("compatible"));
        cfg.insert("api_key".into(), json!("test-key"));
        cfg.insert("model".into(), json!("mock-model"));
        cfg.insert("base_url".into(), json!(format!("http://127.0.0.1:{port}")));
        cfg.insert("think_level".into(), json!("off"));
        let llm = Llm::from_cfg(&cfg);
        let reply = llm
            .openai(
                "sys",
                &[json!({"role": "user", "content": "hi"})],
                Some(&[json!({"name": "read_memory", "description": "d", "schema": {"type": "object"}})]),
            )
            .unwrap();
        assert_eq!(reply.calls.len(), 1);
        assert_eq!(reply.calls[0].name, "read_memory");
        server.join().unwrap();
    }
    #[test]
    fn proxy_alive_dead_local_port() {
        // 失效本地端口（报告 62310 型）判死；远程不探活；格式坏判死
        assert!(!proxy_alive("http://127.0.0.1:62310"));
        assert!(proxy_alive("http://proxy.example.com:8080"));
        assert!(!proxy_alive("not-a-proxy"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(proxy_alive(&format!("http://127.0.0.1:{port}")));
    }

    #[test]
    fn openai_stream_sse_text_and_tool_calls() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (_,payload) = read_mock_request(&stream);
            assert_eq!(payload["stream"],true);
            let chunks = [
                json!({"choices":[{"delta":{"content":"你好，"}}]}),
                json!({"choices":[{"delta":{"content":"世界。"}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","extra_content":{"google":{"thought_signature":"sig-abc"}},"function":{"name":"read_memory","arguments":"{\"path\":"}}]}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"MEMORY.md\"}"}}]}}]}),
            ];
            let mut body = String::new();
            for c in &chunks {
                body.push_str(&format!("data: {c}\n\n"));
            }
            body.push_str("data: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let llm = Llm {
            provider: "compatible".into(),
            key: "test".into(),
            model: "mock".into(),
            base: format!("http://127.0.0.1:{port}"),
            max_tokens: 128,
            think: "off".into(),
            anthropic: false,
        };
        let pieces = std::sync::Mutex::new(Vec::new());
        let reply = llm
            .openai_stream("sys", &[json!({"role":"user","content":"hi"})], None, &|t| {
                pieces.lock().unwrap().push(t.to_string());
            })
            .unwrap();
        server.join().unwrap();
        assert_eq!(reply.text, "你好，世界。");
        assert_eq!(*pieces.lock().unwrap(), vec!["你好，", "世界。"]);
        assert_eq!(reply.calls.len(), 1);
        assert_eq!(reply.calls[0].name, "read_memory");
        assert_eq!(reply.calls[0].input["path"], "MEMORY.md");
        // Gemini thought_signature 必须原样保留在回放的 assistant 里
        assert_eq!(
            reply.assistant.pointer(
                "/tool_calls/0/extra_content/google/thought_signature"
            ),
            Some(&json!("sig-abc"))
        );
    }

    #[test]
    fn glm4v_max_tokens_clamped() {
        let llm = Llm {
            provider: "compatible".into(),
            key: "test".into(),
            model: "glm-4v-flash".into(),
            base: "https://open.bigmodel.cn/api/paas/v4".into(),
            max_tokens: 4096,
            think: "low".into(),
            anthropic: false,
        };
        let payload = llm.openai_payload("sys", &[json!({"role":"user","content":"hi"})], None);
        assert_eq!(payload["max_tokens"], json!(1024));
        assert!(payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn agnes_presets_split_cn_intl() {
        // 两站 key 不互通，预设必须拆开；2.5 已退役统一 3.0
        let cn = provider_by_id("agnes-cn").unwrap();
        assert_eq!(cn.base_url, "https://api.agnes-ai.cn/v1");
        assert_eq!(cn.model, "agnes-3.0-flash");
        let intl = provider_by_id("agnes-intl").unwrap();
        assert_eq!(intl.base_url, "https://apihub.agnes-ai.com/v1");
        assert_eq!(intl.model, "agnes-3.0-flash");
        assert!(provider_by_id("agnes").is_none());
        // sk- key 无法区分站点，候选须含两个 Agnes
        let (_, cand) = detect_key("sk-test");
        assert!(cand.iter().any(|c| c == "agnes-cn"));
        assert!(cand.iter().any(|c| c == "agnes-intl"));
    }

    #[test]
    fn deepseek_payload_adaptation() {
        let mk = |think: &str, max_tokens: i64| Llm {
            provider: "deepseek".into(),
            key: "test".into(),
            model: "deepseek-flash".into(),
            base: "https://api.deepseek.com".into(),
            max_tokens,
            think: think.into(),
            anthropic: false,
        };
        let msgs = [json!({"role": "user", "content": "hi"})];
        // 思考开：thinking enabled + 档位映射 + max_tokens 抬到 8192
        let p = mk("medium", 4096).openai_payload("sys", &msgs, None);
        assert_eq!(p["thinking"]["type"], "enabled");
        assert_eq!(p["reasoning_effort"], "high");
        assert_eq!(p["max_tokens"], json!(8192));
        assert_eq!(mk("low", 4096).openai_payload("sys", &msgs, None)["reasoning_effort"], "low");
        assert_eq!(mk("high", 4096).openai_payload("sys", &msgs, None)["reasoning_effort"], "max");
        // 思考关：disabled 且不发 reasoning_effort，max_tokens 不抬
        let p = mk("off", 4096).openai_payload("sys", &msgs, None);
        assert_eq!(p["thinking"]["type"], "disabled");
        assert!(p.get("reasoning_effort").is_none());
        assert_eq!(p["max_tokens"], json!(4096));
        // 上限钳制 384K
        assert_eq!(
            mk("off", 999_999).openai_payload("sys", &msgs, None)["max_tokens"],
            json!(384_000)
        );
        // 选模型：官方列表里优先 deepseek-flash，不选 pro
        let ids = vec!["deepseek-v4-pro".to_string(), "deepseek-flash".to_string()];
        assert_eq!(pick_model(&ids, "deepseek-flash"), "deepseek-flash");
        // sk- key 识别为多义，候选含 deepseek（前端下拉选）
        let (detected, options) = detect_key("sk-example");
        assert!(detected.is_none());
        assert!(options.iter().any(|o| o == "deepseek"));
    }

    #[test]
    fn kimi_qwen_payload_adaptation() {
        let msgs = [json!({"role": "user", "content": "hi"})];
        let kimi = |think: &str| Llm {
            provider: "compatible".into(), key: "test".into(),
            model: "kimi-k2.6".into(), base: "https://api.moonshot.cn/v1".into(),
            max_tokens: 4096, think: think.into(), anthropic: false,
        };
        let p = kimi("medium").openai_payload("sys", &msgs, None);
        assert_eq!(p["thinking"]["type"], "enabled");
        assert!(p.get("reasoning_effort").is_none());
        assert_eq!(p["max_tokens"], json!(16000));
        let p = kimi("off").openai_payload("sys", &msgs, None);
        assert_eq!(p["thinking"]["type"], "disabled");
        assert_eq!(p["max_tokens"], json!(4096));

        let qwen = |think: &str| Llm {
            provider: "compatible".into(), key: "test".into(),
            model: "qwen3.7-plus".into(),
            base: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            max_tokens: 4096, think: think.into(), anthropic: false,
        };
        let p = qwen("low").openai_payload("sys", &msgs, None);
        assert_eq!(p["enable_thinking"], json!(true));
        assert_eq!(p["thinking_budget"], json!(2048));
        assert!(p.get("reasoning_effort").is_none());
        assert_eq!(p["max_tokens"], json!(8192));
        let p = qwen("off").openai_payload("sys", &msgs, None);
        assert_eq!(p["enable_thinking"], json!(false));
        assert!(p.get("thinking_budget").is_none());

        // 首选不在列表：回退同族识图模型，不选贵的 k3/旧 plus
        let ids = vec!["kimi-k3".to_string(), "kimi-k2.6".to_string()];
        assert_eq!(pick_model(&ids, "kimi-k2.6"), "kimi-k2.6");
        let ids = vec!["qwen-plus".to_string(), "qwen3.7-flash".to_string()];
        assert_eq!(pick_model(&ids, "qwen3.7-plus"), "qwen3.7-flash");
        // sk- key 多义候选含 kimi/qwen
        let (_, options) = detect_key("sk-example");
        assert!(options.iter().any(|o| o == "kimi"));
        assert!(options.iter().any(|o| o == "qwen"));
    }

    #[test]
    fn gemini_missing_thought_signature_gets_dummy() {
        let llm = Llm {
            provider: "compatible".into(),
            key: "test".into(),
            model: "gemini-3.5-flash-lite".into(),
            base: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            max_tokens: 128,
            think: "off".into(),
            anthropic: false,
        };
        let mut assistant = json!({
            "role": "assistant", "content": "",
            "tool_calls": [{"id": "c1", "type": "function",
                "function": {"name": "run_command", "arguments": "{}"}}]
        });
        llm.ensure_thought_signature(&mut assistant);
        assert_eq!(
            assistant.pointer("/tool_calls/0/extra_content/google/thought_signature"),
            Some(&json!("skip_thought_signature_validator"))
        );
        // 非 Gemini 端点不注入
        let llm2 = Llm {
            base: "https://api.deepseek.com".into(),
            ..Llm {
                provider: "deepseek".into(),
                key: "test".into(),
                model: "deepseek-flash".into(),
                base: String::new(),
                max_tokens: 128,
                think: "off".into(),
                anthropic: false,
            }
        };
        let mut a2 = assistant.clone();
        a2["tool_calls"][0].as_object_mut().unwrap().remove("extra_content");
        llm2.ensure_thought_signature(&mut a2);
        assert!(a2.pointer("/tool_calls/0/extra_content").is_none());
    }

}
