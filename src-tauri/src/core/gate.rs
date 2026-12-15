//! 权限门（Rust 核心）：三档判定 + 硬拦截 + 审批注册表。
//! 权限档位由 Rust 直接读 config.json 的 permission_mode 字段
//! （只取该字段，绝不回传/记录其他配置内容），Python 传什么都不算数。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::audit::AuditLog;
use super::policy::{self, Roots};
use super::rules::CHAT_DENIED_TOOLS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Full,
    Approve,
    Chat,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Full => "full",
            Mode::Approve => "approve",
            Mode::Chat => "chat",
        }
    }
    pub fn parse(s: &str) -> Mode {
        match s {
            "full" => Mode::Full,
            "chat" => Mode::Chat,
            _ => Mode::Approve,
        }
    }
}

/// 只读 permission_mode 一个字段；读不到按 approve（最严的可用档）。
pub fn read_mode(config_path: &PathBuf) -> Mode {
    if let Ok(text) = std::fs::read_to_string(config_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(m) = v.get("permission_mode").and_then(|x| x.as_str()) {
                return Mode::parse(m);
            }
        }
    }
    Mode::Approve
}

#[derive(Clone, Deserialize, Default)]
pub struct DecideRequest {
    /// check=只硬检；exec=硬检+档位+审批；approve_only=档位+审批；
    /// tool=聊天档工具门；confirm_always=任何档位都弹窗（系统音量专用）
    pub kind: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub args_text: String,
    #[serde(default)]
    pub tool: String,
    /// read|write|command|mcp|url，check 时指明检查面
    #[serde(default)]
    pub check: String,
    /// confirm_always 弹窗超时秒数（0=用默认审批超时，上限 300）
    #[serde(default)]
    pub timeout_secs: u64,
}

#[derive(Clone, Serialize)]
pub struct Decision {
    pub allowed: bool,
    pub decision: String,
    pub reason: String,
    pub mode: String,
}

struct ApprovalSlot {
    title: String,
    detail: String,
    created: Instant,
    decision: Option<bool>,
}

#[derive(Clone, Serialize)]
pub struct PendingApproval {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub age_secs: u64,
}

pub struct ApprovalRegistry {
    inner: Mutex<HashMap<String, Arc<(Mutex<ApprovalSlot>, Condvar)>>>,
    counter: Mutex<u64>,
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        ApprovalRegistry { inner: Mutex::new(HashMap::new()), counter: Mutex::new(0) }
    }

    fn register(&self, title: &str, detail: &str) -> (String, Arc<(Mutex<ApprovalSlot>, Condvar)>) {
        let mut c = self.counter.lock().unwrap();
        *c += 1;
        let id = format!("ap{}-{}", std::process::id(), *c);
        let slot = Arc::new((
            Mutex::new(ApprovalSlot {
                title: title.chars().take(200).collect(),
                detail: detail.chars().take(2000).collect(),
                created: Instant::now(),
                decision: None,
            }),
            Condvar::new(),
        ));
        self.inner.lock().unwrap().insert(id.clone(), slot.clone());
        (id, slot)
    }

    pub fn pending(&self) -> Vec<PendingApproval> {
        let map = self.inner.lock().unwrap();
        map.iter()
            .filter_map(|(id, slot)| {
                let s = slot.0.lock().unwrap();
                if s.decision.is_some() {
                    return None;
                }
                Some(PendingApproval {
                    id: id.clone(),
                    title: s.title.clone(),
                    detail: s.detail.clone(),
                    age_secs: s.created.elapsed().as_secs(),
                })
            })
            .collect()
    }

    pub fn decide(&self, id: &str, approved: bool) -> bool {
        let slot = self.inner.lock().unwrap().get(id).cloned();
        match slot {
            Some(slot) => {
                let mut s = slot.0.lock().unwrap();
                if s.decision.is_some() {
                    return false;
                }
                s.decision = Some(approved);
                slot.1.notify_all();
                true
            }
            None => false,
        }
    }

    /// 注册并阻塞等待用户决定；超时自动拒绝，绝不默认放行。
    pub fn wait_decision(&self, title: &str, detail: &str, timeout: Duration) -> bool {
        let (id, slot) = self.register(title, detail);
        let deadline = Instant::now() + timeout;
        let mut s = slot.0.lock().unwrap();
        loop {
            if let Some(d) = s.decision {
                drop(s);
                self.inner.lock().unwrap().remove(&id);
                return d;
            }
            let now = Instant::now();
            if now >= deadline {
                drop(s);
                self.inner.lock().unwrap().remove(&id);
                return false;
            }
            let (guard, _) = slot.1.wait_timeout(s, deadline - now).unwrap();
            s = guard;
        }
    }
}

pub struct Gate {
    pub roots: Roots,
    pub config_path: PathBuf,
    pub audit: Arc<AuditLog>,
    pub approvals: Arc<ApprovalRegistry>,
    pub approval_timeout: Duration,
}

impl Gate {
    fn hard_check(&self, req: &DecideRequest) -> Option<String> {
        match req.check.as_str() {
            "command" => policy::hard_deny_command(&req.command)
                .or_else(|| policy::command_protected_reason(&req.command, &self.roots)),
            "write" => policy::protected_write_reason(&req.path, &self.roots),
            "read" => policy::sensitive_read_reason(&req.path, &self.roots),
            "url" => policy::url_block_reason(&req.url),
            "mcp" => policy::args_protected_reason(&req.args_text, &self.roots),
            _ => {
                // exec 未指明检查面时按已有字段全查
                let mut why = None;
                if !req.command.is_empty() {
                    why = policy::hard_deny_command(&req.command)
                        .or_else(|| policy::command_protected_reason(&req.command, &self.roots));
                }
                if why.is_none() && !req.path.is_empty() {
                    why = policy::protected_write_reason(&req.path, &self.roots);
                }
                if why.is_none() && !req.args_text.is_empty() {
                    why = policy::args_protected_reason(&req.args_text, &self.roots);
                }
                why
            }
        }
    }

    pub fn decide(&self, req: &DecideRequest) -> Decision {
        let mode = read_mode(&self.config_path);
        let action = if req.action.is_empty() { req.kind.clone() } else { req.action.clone() };
        let detail = if req.detail.is_empty() {
            if !req.command.is_empty() { req.command.clone() }
            else if !req.path.is_empty() { req.path.clone() }
            else { req.url.clone() }
        } else {
            req.detail.clone()
        };
        let deny = |decision: &str, reason: String| -> Decision {
            self.audit.write(&action, &detail, mode.as_str(), decision, "");
            Decision {
                allowed: false,
                decision: decision.into(),
                reason,
                mode: mode.as_str().into(),
            }
        };
        // 1) 硬拦截：任何档位
        if req.kind == "check" || req.kind == "exec" {
            if let Some(why) = self.hard_check(req) {
                return deny(&format!("hard-denied:{why}"),
                            format!("硬拦截：{why}。这类操作任何档位都不执行。"));
            }
            if req.kind == "check" {
                return Decision {
                    allowed: true,
                    decision: "check-ok".into(),
                    reason: String::new(),
                    mode: mode.as_str().into(),
                };
            }
        }
        // 2) 聊天档工具门
        if req.kind == "tool" {
            if mode == Mode::Chat && CHAT_DENIED_TOOLS.contains(&req.tool.as_str()) {
                return deny("denied-chat",
                            "当前是「仅聊天」档，该工具已关闭（不截图、不联网、不写记忆、不执行）。".into());
            }
            return Decision {
                allowed: true,
                decision: "tool-ok".into(),
                reason: String::new(),
                mode: mode.as_str().into(),
            };
        }
        // 2.5) 无条件确认：任何档位（含完全权限）都弹窗，拒绝/超时不动。
        // 系统音量调整专用（用户 2026-12-15 规则：先弹请求窗经他同意）。
        if req.kind == "confirm_always" {
            let title = if req.title.is_empty() { action.clone() } else { req.title.clone() };
            let timeout = if req.timeout_secs == 0 {
                self.approval_timeout
            } else {
                Duration::from_secs(req.timeout_secs.min(300))
            };
            let ok = self.approvals.wait_decision(&title, &detail, timeout);
            self.audit.write(
                &action, &detail, mode.as_str(),
                if ok { "approved" } else { "rejected" }, "",
            );
            return Decision {
                allowed: ok,
                decision: if ok { "approved".into() } else { "rejected".into() },
                reason: if ok {
                    String::new()
                } else {
                    "用户拒绝或超时未同意，保持原样，不要重试。".into()
                },
                mode: mode.as_str().into(),
            };
        }
        // 3) 三档
        match mode {
            Mode::Chat => deny(
                "denied-chat",
                "当前是「仅聊天」档，不允许执行任务。让用户在设置里改权限档位。".into(),
            ),
            Mode::Full => {
                self.audit.write(&action, &detail, mode.as_str(), "allowed-full", "");
                Decision {
                    allowed: true,
                    decision: "allowed-full".into(),
                    reason: String::new(),
                    mode: mode.as_str().into(),
                }
            }
            Mode::Approve => {
                let title = if req.title.is_empty() { action.clone() } else { req.title.clone() };
                let ok = self.approvals.wait_decision(&title, &detail, self.approval_timeout);
                self.audit.write(
                    &action, &detail, mode.as_str(),
                    if ok { "approved" } else { "rejected" }, "",
                );
                Decision {
                    allowed: ok,
                    decision: if ok { "approved".into() } else { "rejected".into() },
                    reason: if ok {
                        String::new()
                    } else {
                        "用户拒绝了这次操作。不要重试同一操作，换个办法或向用户说明。".into()
                    },
                    mode: mode.as_str().into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gate_with_mode(mode: &str) -> (Gate, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-gate-test-{}-{}-{}", std::process::id(), mode, seq));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".wbagent")).unwrap();
        let cfg = dir.join(".wbagent").join("config.json");
        std::fs::write(&cfg, format!("{{\"permission_mode\":\"{mode}\"}}")).unwrap();
        let roots = Roots::new(dir.clone(), PathBuf::from("D:/core-v2"));
        let audit = Arc::new(AuditLog::new(dir.join(".wbagent")));
        (
            Gate {
                roots,
                config_path: cfg,
                audit,
                approvals: Arc::new(ApprovalRegistry::new()),
                approval_timeout: Duration::from_millis(300),
            },
            dir,
        )
    }
    fn exec_cmd(cmd: &str) -> DecideRequest {
        DecideRequest {
            kind: "exec".into(),
            action: "run_command".into(),
            title: "运行命令".into(),
            command: cmd.into(),
            check: "command".into(),
            ..Default::default()
        }
    }
    #[test]
    fn full_mode_still_hard_denies() {
        let (gate, dir) = gate_with_mode("full");
        assert!(!gate.decide(&exec_cmd("reg add HKCU\\X")).allowed);
        assert!(gate.decide(&exec_cmd("Get-ChildItem D:\\桌面")).allowed);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn chat_mode_denies_exec_and_tools() {
        let (gate, dir) = gate_with_mode("chat");
        assert!(!gate.decide(&exec_cmd("Get-Date")).allowed);
        let req = DecideRequest {
            kind: "tool".into(), tool: "web_fetch".into(), ..Default::default()
        };
        assert!(!gate.decide(&req).allowed);
        let req2 = DecideRequest {
            kind: "tool".into(), tool: "read_file".into(), ..Default::default()
        };
        assert!(gate.decide(&req2).allowed);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn approve_timeout_denies_and_user_decide_allows() {
        let (gate, dir) = gate_with_mode("approve");
        // 无人审批 -> 超时拒绝
        assert!(!gate.decide(&exec_cmd("Get-Date")).allowed);
        // 有人批准 -> 放行
        let approvals = gate.approvals.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..50 {
                let pending = approvals.pending();
                if let Some(p) = pending.first() {
                    assert!(approvals.decide(&p.id, true));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no pending approval seen");
        });
        assert!(gate.decide(&exec_cmd("Get-Date")).allowed);
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn confirm_always_pops_even_in_full_mode() {
        // 系统音量规则：完全权限档也必须弹窗，超时拒绝、同意才放行
        let (gate, dir) = gate_with_mode("full");
        let req = DecideRequest {
            kind: "confirm_always".into(),
            action: "adjust_system_volume".into(),
            title: "请求调整系统音量".into(),
            detail: "扬声器：解除静音".into(),
            ..Default::default()
        };
        assert!(!gate.decide(&req).allowed);
        let approvals = gate.approvals.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..50 {
                let pending = approvals.pending();
                if let Some(p) = pending.first() {
                    assert_eq!(p.title, "请求调整系统音量");
                    assert!(approvals.decide(&p.id, true));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no pending approval seen");
        });
        assert!(gate.decide(&req).allowed);
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn check_write_system_and_own_source() {
        let (gate, dir) = gate_with_mode("full");
        for path in ["C:\\Windows\\x.dll", "D:\\core-v2\\code\\agent\\ui.py",
                     "D:\\wbagent\\code\\agent\\ui.py"] {
            let req = DecideRequest {
                kind: "check".into(), check: "write".into(),
                path: path.into(), ..Default::default()
            };
            assert!(!gate.decide(&req).allowed, "{path}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
