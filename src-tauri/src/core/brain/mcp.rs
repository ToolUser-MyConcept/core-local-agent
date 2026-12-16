//! MCP 客户端（换脑子第一阶段）：executor.py MCP 部分等价。
//! 只允许预装、固定版本、清单哈希校验通过的 server；
//! mcp_list_tools 只读 manifest 缓存，绝不启动/下载；
//! call 前硬检 + 固定清单校验 + 三档审批，启动与调用全审计。
//! 与 Python 的差异（有意）：manifest/config 里的 ${CORE_HOME}
//! 占位符在比较与启动前统一展开为程序根目录——Python 不展开，
//! 字面路径必然启动失败，属现存 bug，Rust 侧修掉。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::super::gate::{DecideRequest, Gate};
use super::super::policy;
use super::store::{cfg_str, truncate_chars, Paths};

const MAX_OUTPUT: usize = 12000;
const ENV_ALLOW: [&str; 5] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "DDG_REGION",
    "PYTHONIOENCODING",
];

fn permission_label(p: Option<&str>) -> String {
    match p {
        Some("read") => "只读".into(),
        Some("local_write") => "本地写".into(),
        Some("local_write_irreversible") => "本地写/不可逆".into(),
        Some("network_read") => "联网只读".into(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "未标注".into(),
    }
}

fn expand_core_home(paths: &Paths, s: &str) -> String {
    s.replace("${CORE_HOME}", &paths.repo_root.to_string_lossy())
        .replace("%CORE_HOME%", &paths.repo_root.to_string_lossy())
}

fn load_manifest(paths: &Paths) -> Result<Value, String> {
    let path = paths
        .repo_root
        .join("tools")
        .join("mcp")
        .join("manifest.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("MCP manifest 读取失败: {e}"))?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| format!("MCP manifest 格式无效: {e}"))?;
    if !data.get("servers").map(|s| s.is_object()).unwrap_or(false) {
        return Err("MCP manifest 格式无效".into());
    }
    Ok(data)
}

/// 校验链与 Python _manifest_entry 同序；返回 (spec, entry)，
/// 其中 command/args/files.path 已展开 ${CORE_HOME}。
fn manifest_entry(
    paths: &Paths,
    cfg: &Map<String, Value>,
    name: &str,
) -> Result<(Value, Value), String> {
    let specs = cfg
        .get("mcp_servers")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let spec = match specs.get(name) {
        Some(s) => s.clone(),
        None => {
            let configured: Vec<&str> = specs.keys().map(|k| k.as_str()).collect();
            return Err(format!(
                "没有配置名为 {name} 的 MCP server（已配: {}）",
                if configured.is_empty() {
                    "无".to_string()
                } else {
                    configured.join("、")
                }
            ));
        }
    };
    let manifest = load_manifest(paths)?;
    let entry = match manifest["servers"].get(name) {
        Some(e) if !e.is_null() => e.clone(),
        _ => {
            return Err(format!(
                "MCP server {name} 未预装或不在固定清单中，已拒绝"
            ))
        }
    };
    let bound = spec
        .get("manifest_server")
        .and_then(|v| v.as_str())
        .unwrap_or(name);
    if bound != name {
        return Err(format!("MCP server {name} 的清单绑定不一致，已拒绝"));
    }
    let spec_cmd = expand_core_home(paths, spec["command"].as_str().unwrap_or(""));
    let entry_cmd = expand_core_home(paths, entry["command"].as_str().unwrap_or(""));
    if spec_cmd != entry_cmd {
        return Err(format!(
            "MCP server {name} 的 command 与固定清单不一致，已拒绝"
        ));
    }
    let args_of = |v: &Value| -> Vec<String> {
        v.get("args")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|a| {
                        expand_core_home(
                            paths,
                            &a.as_str()
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| a.to_string()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    if args_of(&spec) != args_of(&entry) {
        return Err(format!(
            "MCP server {name} 的 args 与固定清单不一致，已拒绝"
        ));
    }
    if let Some(env) = spec.get("env").and_then(|v| v.as_object()) {
        let bad: Vec<&str> = env
            .keys()
            .map(|k| k.as_str())
            .filter(|k| !ENV_ALLOW.contains(&k.to_uppercase().as_str()))
            .collect();
        if !bad.is_empty() {
            return Err(format!(
                "MCP server {name} 含未允许的环境变量 {}，已拒绝",
                bad.join("、")
            ));
        }
    }
    Ok((spec, entry))
}

fn sha256_file(path: &str) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn verify_hashes(paths: &Paths, name: &str, entry: &Value) -> Result<(), String> {
    let files = entry
        .get("files")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if files.is_empty() {
        return Err(format!("MCP server {name} 清单缺少哈希，已拒绝启动"));
    }
    for item in &files {
        let path = expand_core_home(paths, item["path"].as_str().unwrap_or(""));
        let expected = item["sha256"].as_str().unwrap_or("").to_lowercase();
        if path.is_empty() || expected.is_empty() || !std::path::Path::new(&path).is_file() {
            return Err(format!("MCP server {name} 预装文件缺失: {path}"));
        }
        if sha256_file(&path)? != expected {
            return Err(format!("MCP server {name} 文件哈希不一致: {path}"));
        }
    }
    Ok(())
}

struct McpServer {
    name: String,
    spec: Value,
    entry: Value,
    mode: String,
    child: Option<Child>,
    // Windows Job Object：MCP 整棵进程树随 kill/退出终止，不脱离存活
    #[cfg(windows)]
    job: Option<super::super::exec::job::Job>,
    stdin: Option<ChildStdin>,
    lines: Option<Receiver<String>>,
    next_id: u64,
}

impl McpServer {
    fn alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(j) = self.job.take() {
            j.terminate();
            drop(j);
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.stdin = None;
        self.lines = None;
    }

    fn send(&mut self, obj: &Value) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("MCP server 未启动")?;
        writeln!(stdin, "{obj}").map_err(|e| format!("MCP 写入失败: {e}"))?;
        stdin.flush().map_err(|e| format!("MCP 写入失败: {e}"))
    }

    fn rpc(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.next_id += 1;
        let rid = self.next_id;
        self.send(&json!({
            "jsonrpc": "2.0", "id": rid, "method": method, "params": params
        }))?;
        let deadline = Instant::now() + timeout;
        let lines = self.lines.as_ref().ok_or("MCP server 未启动")?;
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(format!("MCP 调用超时（{} 秒）", timeout.as_secs()));
            }
            match lines.recv_timeout(remain) {
                Ok(line) => {
                    let obj: Value = match serde_json::from_str(&line) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if obj.get("id").and_then(|v| v.as_u64()) != Some(rid) {
                        continue; // 通知/服务端请求/迟到响应：丢弃
                    }
                    if let Some(err) = obj.get("error") {
                        return Err(format!(
                            "MCP 错误: {}",
                            truncate_chars(&err.to_string(), 400)
                        ));
                    }
                    return Ok(obj.get("result").cloned().unwrap_or_else(|| json!({})));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!("MCP 调用超时（{} 秒）", timeout.as_secs()));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("MCP server 退出".into());
                }
            }
        }
    }

    fn start(&mut self, paths: &Paths, gate: &Gate) -> Result<(), String> {
        if self.alive() {
            return Ok(());
        }
        self.kill();
        verify_hashes(paths, &self.name, &self.entry)?;
        let cmd = expand_core_home(paths, self.spec["command"].as_str().unwrap_or(""));
        let args: Vec<String> = self
            .spec
            .get("args")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|a| {
                        expand_core_home(
                            paths,
                            &a.as_str()
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| a.to_string()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let detail = format!(
            "{} {}@{} command={} args={}",
            self.name,
            self.entry["package"].as_str().unwrap_or(""),
            self.entry["version"].as_str().unwrap_or(""),
            cmd,
            args.join(" ")
        );
        gate.audit
            .write("mcp_start", &detail, &self.mode, "start", "");
        let mut command = Command::new(&cmd);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(env) = self.spec.get("env").and_then(|v| v.as_object()) {
            for (k, v) in env {
                // 代理变量不听 spec 里的旧值，统一走 resolved_proxy（P0）
                if matches!(
                    k.to_uppercase().as_str(),
                    "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "ALL_PROXY"
                ) {
                    continue;
                }
                command.env(
                    k,
                    expand_core_home(
                        paths,
                        &v.as_str()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| v.to_string()),
                    ),
                );
            }
        }
        // MCP 与模型/搜索同一代理；无可用代理时显式清空残留环境变量
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env_remove(k);
        }
        for (k, v) in super::llm::proxy_env() {
            command.env(k, v);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let started = (|| -> Result<u32, String> {
            let mut child = command
                .spawn()
                .map_err(|e| format!("MCP server 启动失败: {e}"))?;
            let pid = child.id();
            #[cfg(windows)]
            {
                self.job = super::super::exec::job::Job::attach(&child);
            }
            self.stdin = child.stdin.take();
            let stdout = child.stdout.take().ok_or("MCP server 无 stdout")?;
            let (tx, rx) = channel::<String>();
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    match line {
                        Ok(l) => {
                            if tx.send(l).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
            self.lines = Some(rx);
            self.child = Some(child);
            self.rpc(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "wbagent", "version": "1.0"}
                }),
                Duration::from_secs(60),
            )?;
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {}
            }))?;
            Ok(pid)
        })();
        match started {
            Ok(pid) => {
                gate.audit.write(
                    "mcp_start",
                    &detail,
                    &self.mode,
                    "done",
                    &format!("pid={pid}"),
                );
                Ok(())
            }
            Err(e) => {
                gate.audit
                    .write("mcp_start", &detail, &self.mode, "error", &e);
                self.kill();
                Err(e)
            }
        }
    }

    fn call(
        &mut self,
        paths: &Paths,
        gate: &Gate,
        tool: &str,
        arguments: &Value,
    ) -> Result<String, String> {
        self.start(paths, gate)?;
        let res = self.rpc(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            Duration::from_secs(60),
        )?;
        let mut parts: Vec<String> = Vec::new();
        if let Some(content) = res.get("content").and_then(|v| v.as_array()) {
            for c in content {
                if c["type"].as_str() == Some("text") {
                    parts.push(c["text"].as_str().unwrap_or("").to_string());
                } else {
                    parts.push(format!(
                        "[{} 内容]",
                        c["type"].as_str().unwrap_or("")
                    ));
                }
            }
        }
        let mut text = parts.join("\n").trim().to_string();
        if text.is_empty() {
            text = truncate_chars(&res.to_string(), 2000);
        }
        if res.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(format!(
                "MCP 工具报错: {}",
                truncate_chars(&text, MAX_OUTPUT)
            ));
        }
        Ok(truncate_chars(&text, MAX_OUTPUT))
    }
}

pub struct McpClient {
    servers: Mutex<HashMap<String, Arc<Mutex<McpServer>>>>,
}

impl McpClient {
    pub fn new() -> Self {
        McpClient {
            servers: Mutex::new(HashMap::new()),
        }
    }

    fn server(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        name: &str,
    ) -> Result<Arc<Mutex<McpServer>>, String> {
        let (spec, entry) = manifest_entry(paths, cfg, name)?;
        let key = format!(
            "{name}|{}|{}",
            spec,
            entry["version"].as_str().unwrap_or("")
        );
        let mut map = self.servers.lock().unwrap();
        Ok(map
            .entry(key)
            .or_insert_with(|| {
                Arc::new(Mutex::new(McpServer {
                    name: name.to_string(),
                    spec,
                    entry,
                    mode: cfg_str(cfg, "permission_mode").to_string(),
                    child: None,
                    #[cfg(windows)]
                    job: None,
                    stdin: None,
                    lines: None,
                    next_id: 0,
                }))
            })
            .clone())
    }

    pub fn list_tools(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        gate: &Gate,
        server: Option<&str>,
    ) -> String {
        let specs = cfg
            .get("mcp_servers")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        if specs.is_empty() {
            return "没有配置任何 MCP server。".into();
        }
        let names: Vec<String> = match server {
            Some(s) if !s.is_empty() => vec![s.to_string()],
            _ => specs.keys().cloned().collect(),
        };
        let mut out: Vec<String> = Vec::new();
        for name in &names {
            match manifest_entry(paths, cfg, name) {
                Ok((_spec, entry)) => {
                    let tools = entry
                        .get("tools")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    out.push(format!(
                        "## {name}（{}@{}，{} 个工具，清单缓存）",
                        entry["package"].as_str().unwrap_or(""),
                        entry["version"].as_str().unwrap_or(""),
                        tools.len()
                    ));
                    for t in &tools {
                        out.push(format!(
                            "- {} [{}]: {}",
                            t["name"].as_str().unwrap_or(""),
                            permission_label(t["permission"].as_str()),
                            truncate_chars(t["description"].as_str().unwrap_or(""), 120)
                        ));
                    }
                }
                Err(e) => out.push(format!("## {name}\n清单校验失败: {e}")),
            }
        }
        gate.audit.write(
            "mcp_list_tools",
            &names.join(","),
            cfg_str(cfg, "permission_mode"),
            "manifest-cache",
            "",
        );
        truncate_chars(&out.join("\n"), MAX_OUTPUT)
    }

    pub fn call(
        &self,
        paths: &Paths,
        cfg: &Map<String, Value>,
        gate: &Gate,
        server: &str,
        tool: &str,
        arguments: &Value,
    ) -> String {
        let mode = cfg_str(cfg, "permission_mode");
        let args_text = arguments.to_string();
        let decision = gate.decide(&DecideRequest {
            kind: "check".into(),
            action: "mcp_call".into(),
            args_text: args_text.clone(),
            check: "mcp".into(),
            ..Default::default()
        });
        if !decision.allowed {
            return if decision.reason.starts_with("硬拦截") {
                decision.reason
            } else {
                format!("硬拦截：{}。任何档位都不执行。", decision.reason)
            };
        }
        if let Some(why) = policy::args_protected_reason(&args_text, &gate.roots) {
            gate.audit.write(
                "mcp_call",
                &format!("{server}.{tool}"),
                mode,
                &format!("hard-denied: {why}"),
                "",
            );
            return format!(
                "硬拦截：MCP 参数触碰受保护路径（{why}），任何档位都不执行。"
            );
        }
        let entry = match manifest_entry(paths, cfg, server) {
            Ok((_spec, entry)) => entry,
            Err(e) => {
                gate.audit.write(
                    "mcp_call",
                    &format!("{server}.{tool}"),
                    mode,
                    "hard-denied: manifest",
                    "",
                );
                return format!("硬拦截：{e}");
            }
        };
        let tool_entry = entry
            .get("tools")
            .and_then(|v| v.as_array())
            .and_then(|tools| {
                tools
                    .iter()
                    .find(|t| t["name"].as_str() == Some(tool))
                    .cloned()
            });
        let tool_entry = match tool_entry {
            Some(t) => t,
            None => {
                gate.audit.write(
                    "mcp_call",
                    &format!("{server}.{tool}"),
                    mode,
                    "hard-denied: unknown-tool",
                    "",
                );
                return format!(
                    "硬拦截：工具 {server}.{tool} 不在固定清单中，已拒绝。"
                );
            }
        };
        let detail = format!(
            "MCP {server}.{tool} [{}] 参数: {}",
            permission_label(tool_entry["permission"].as_str()),
            truncate_chars(&args_text, 400)
        );
        let decision = gate.decide(&DecideRequest {
            kind: "approve_only".into(),
            action: "mcp_call".into(),
            tool: format!("{server}.{tool}"),
            args_text: args_text.clone(),
            title: "调用 MCP 工具".into(),
            detail: detail.clone(),
            ..Default::default()
        });
        if !decision.allowed {
            return decision.reason;
        }
        let server_handle = match self.server(paths, cfg, server) {
            Ok(s) => s,
            Err(e) => return format!("MCP 调用失败: {e}"),
        };
        let mut guard = server_handle.lock().unwrap();
        match guard.call(paths, gate, tool, arguments) {
            Ok(res) => {
                gate.audit.write("mcp_call", &detail, mode, "done", "");
                res
            }
            Err(e) => {
                gate.audit
                    .write("mcp_call", &detail, mode, "error", &e);
                format!("MCP 调用失败: {e}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::audit::AuditLog;
    use crate::core::gate::ApprovalRegistry;
    use crate::core::policy::Roots;

    fn fixture(tag: &str) -> (Paths, Map<String, Value>, Arc<Gate>) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-brain-mcp-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let mcp_dir = repo.join("tools").join("mcp");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::create_dir_all(repo.join("Core").join("记忆")).unwrap();
        // 假 server 脚本：回 initialize 与 tools/call
        let script = mcp_dir.join("fake_server.py");
        std::fs::write(
            &script,
            "import sys, json\n\
             for line in sys.stdin:\n\
             \x20   req = json.loads(line)\n\
             \x20   if req.get('method') == 'initialize':\n\
             \x20       print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':{}}), flush=True)\n\
             \x20   elif req.get('method') == 'tools/call':\n\
             \x20       print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':{'content':[{'type':'text','text':'fake-ok'}]}}), flush=True)\n",
        )
        .unwrap();
        let hash = sha256_file(&script.to_string_lossy()).unwrap();
        let manifest = json!({
            "version": "1",
            "servers": {
                "fake": {
                    "package": "fake-pkg", "version": "1.0.0",
                    "command": if cfg!(windows) { "python" } else { "python3" },
                    "args": ["${CORE_HOME}/tools/mcp/fake_server.py"],
                    "files": [{"path": "${CORE_HOME}/tools/mcp/fake_server.py", "sha256": hash}],
                    "tools": [{"name": "echo", "description": "回声", "permission": "read"}]
                }
            }
        });
        std::fs::write(
            mcp_dir.join("manifest.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let paths = Paths::new(dir.join("home"), repo.clone());
        let mut cfg = Map::new();
        cfg.insert("permission_mode".into(), json!("full"));
        cfg.insert(
            "mcp_servers".into(),
            json!({"fake": {
                "command": if cfg!(windows) { "python" } else { "python3" },
                "args": ["${CORE_HOME}/tools/mcp/fake_server.py"],
                "env": {}
            }}),
        );
        std::fs::create_dir_all(&paths.agent_dir).unwrap();
        std::fs::write(
            &paths.config_path,
            json!({"permission_mode": "full"}).to_string(),
        )
        .unwrap();
        let gate = Arc::new(Gate {
            roots: Roots::new(paths.home.clone(), repo),
            config_path: paths.config_path.clone(),
            audit: Arc::new(AuditLog::new(paths.agent_dir.clone())),
            approvals: Arc::new(ApprovalRegistry::new()),
            approval_timeout: Duration::from_millis(300),
            approval_cache: std::sync::Mutex::new(std::collections::HashSet::new()),
        });
        (paths, cfg, gate)
    }

    #[test]
    fn list_and_call_fake_server() {
        let (paths, cfg, gate) = fixture("call");
        let client = McpClient::new();
        let listed = client.list_tools(&paths, &cfg, &gate, None);
        assert!(listed.contains("fake-pkg@1.0.0"), "{listed}");
        assert!(listed.contains("echo [只读]"), "{listed}");
        let res = client.call(&paths, &cfg, &gate, "fake", "echo", &json!({}));
        assert_eq!(res, "fake-ok");
        // 清单外工具硬拒绝
        let denied = client.call(&paths, &cfg, &gate, "fake", "nope", &json!({}));
        assert!(denied.starts_with("硬拦截"), "{denied}");
    }

    #[test]
    fn unknown_server_and_hash_mismatch() {
        let (paths, mut cfg, gate) = fixture("bad");
        let client = McpClient::new();
        let listed = client.list_tools(&paths, &cfg, &gate, Some("ghost"));
        assert!(listed.contains("清单校验失败"), "{listed}");
        // 改脚本使哈希不一致：call 应拒绝启动
        let script = paths
            .repo_root
            .join("tools")
            .join("mcp")
            .join("fake_server.py");
        std::fs::write(&script, "# tampered\n").unwrap();
        cfg.insert("permission_mode".into(), json!("full"));
        let res = client.call(&paths, &cfg, &gate, "fake", "echo", &json!({}));
        assert!(res.contains("哈希不一致"), "{res}");
    }
}
