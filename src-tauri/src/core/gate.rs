//! 权限门（Rust 核心）：硬拦截 + 沙箱×审批正交两轴 + 审批注册表 + 批准缓存。
//! 两轴（2026-12-16 借鉴 Codex 架构洁净室重写）：
//! sandbox_mode 管能碰什么（readonly/workspace/unrestricted），
//! approval_policy 管何时问人（always/on_escalation/never）。
//! config 无新字段时按旧 permission_mode 三档等价映射，行为不变：
//! chat=readonly+always（工具门仍按旧档拒绝）、approve=unrestricted+always、
//! full=unrestricted+never。字段由 Rust 直接读 config.json（只取权限相关
//! 字段，绝不回传/记录其他配置内容），调用方传什么都不算数。
//! 批准缓存：用户在弹窗选「本类不再问」后，同类操作本会话内免问；
//! 危险操作（删除/移动/覆写类命令、截图、接管、音量）永不缓存；
//! 设置页可一键撤销，改权限设置或重启自动清空。
//! 放行名单（config hard_allowlist，用户在设置里填具体路径）：
//! 命中敏感/受保护路径时改走强制审批弹窗（永不缓存）；危险删除/
//! 关机/注册表等命令与 Core 自身配置目录永不放行，未命中仍硬拒。

use std::collections::{HashMap, HashSet};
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

/// 沙箱轴：能碰什么。应用层范围判定，不是 OS 隔离（与 P0 审计结论一致）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SandboxMode {
    ReadOnly,
    Workspace,
    Unrestricted,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "readonly",
            SandboxMode::Workspace => "workspace",
            SandboxMode::Unrestricted => "unrestricted",
        }
    }
    pub fn parse(s: &str) -> Option<SandboxMode> {
        match s {
            "readonly" => Some(SandboxMode::ReadOnly),
            "workspace" => Some(SandboxMode::Workspace),
            "unrestricted" => Some(SandboxMode::Unrestricted),
            _ => None,
        }
    }
}

/// 审批轴：何时问人。always=每次问；on_escalation=范围内自动、越界才问；
/// never=不问（越界直接拒绝，不弹窗）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ApprovalPolicy {
    Always,
    OnEscalation,
    Never,
}

impl ApprovalPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalPolicy::Always => "always",
            ApprovalPolicy::OnEscalation => "on_escalation",
            ApprovalPolicy::Never => "never",
        }
    }
    pub fn parse(s: &str) -> Option<ApprovalPolicy> {
        match s {
            "always" => Some(ApprovalPolicy::Always),
            "on_escalation" => Some(ApprovalPolicy::OnEscalation),
            "never" => Some(ApprovalPolicy::Never),
            _ => None,
        }
    }
}

/// 旧三档 -> 两轴等价映射（默认保持现 approve 等价安全）。
pub fn axes_from_mode(mode: Mode) -> (SandboxMode, ApprovalPolicy) {
    match mode {
        Mode::Chat => (SandboxMode::ReadOnly, ApprovalPolicy::Always),
        Mode::Approve => (SandboxMode::Unrestricted, ApprovalPolicy::Always),
        Mode::Full => (SandboxMode::Unrestricted, ApprovalPolicy::Never),
    }
}

/// 两轴 -> 旧三档派生值（工具暴露/聊天门等旧逻辑继续用它）。
pub fn mode_from_axes(sandbox: SandboxMode, approval: ApprovalPolicy) -> Mode {
    if sandbox == SandboxMode::ReadOnly {
        Mode::Chat
    } else if sandbox == SandboxMode::Unrestricted && approval == ApprovalPolicy::Never {
        Mode::Full
    } else {
        Mode::Approve
    }
}

pub struct Axes {
    pub sandbox: SandboxMode,
    pub approval: ApprovalPolicy,
    /// true=config 已有新字段，走正交判定；false=旧配置，走旧三档判定。
    pub explicit: bool,
    pub write_roots: Vec<String>,
}

/// 只读权限相关字段；无新字段时 explicit=false（旧行为原样）。
pub fn read_axes(config_path: &PathBuf, repo_root: &std::path::Path) -> Axes {
    let mut sandbox = None;
    let mut approval = None;
    let mut write_roots: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(config_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
            sandbox = v.get("sandbox_mode").and_then(|x| x.as_str())
                .and_then(SandboxMode::parse);
            approval = v.get("approval_policy").and_then(|x| x.as_str())
                .and_then(ApprovalPolicy::parse);
            if let Some(arr) = v.get("write_roots").and_then(|x| x.as_array()) {
                write_roots = arr.iter()
                    .filter_map(|r| r.as_str().map(|s| s.to_string()))
                    .collect();
            }
        }
    }
    if write_roots.is_empty() {
        write_roots = vec![repo_root.to_string_lossy().to_string()];
    }
    let explicit = sandbox.is_some() || approval.is_some();
    let (ds, da) = axes_from_mode(read_mode(config_path));
    Axes {
        sandbox: sandbox.unwrap_or(ds),
        approval: approval.unwrap_or(da),
        explicit,
        write_roots,
    }
}

/// 只读 permission_mode 一个字段；读不到按 approve（最严的可用档）。
pub fn read_mode(config_path: &PathBuf) -> Mode {
    if let Ok(text) = std::fs::read_to_string(config_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
            if let Some(m) = v.get("permission_mode").and_then(|x| x.as_str()) {
                return Mode::parse(m);
            }
        }
    }
    Mode::Approve
}

/// 放行名单：config hard_allowlist 数组（只读这一字段）。
pub fn read_allowlist(config_path: &PathBuf) -> Vec<String> {
    if let Ok(text) = std::fs::read_to_string(config_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(
            text.trim_start_matches('\u{feff}'),
        ) {
            if let Some(arr) = v.get("hard_allowlist").and_then(|x| x.as_array()) {
                return arr.iter()
                    .filter_map(|r| r.as_str().map(|s| s.to_string()))
                    .take(50)
                    .collect();
            }
        }
    }
    Vec::new()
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

type VoiceOwner = std::sync::Weak<std::sync::atomic::AtomicBool>;
type VoiceNotice = Arc<dyn Fn() + Send + Sync>;

struct ApprovalSlot {
    job_owner: Option<VoiceOwner>,
    voice_owner: Option<VoiceOwner>,
    task_scope: Option<String>,
    task_only: bool,
    title: String,
    detail: String,
    created: Instant,
    decision: Option<bool>,
    /// 用户选「本类不再问」时为 true（仅批准时有意义）。
    remember: bool,
    /// 该审批是否允许缓存（危险操作 false，弹窗不显示记住按钮）。
    cacheable: bool,
}

#[derive(Clone, Serialize)]
pub struct PendingApproval {
    pub voice_once: bool,
    pub task_scope: Option<String>,
    pub id: String,
    pub title: String,
    pub detail: String,
    pub age_secs: u64,
    pub cacheable: bool,
}

// A chat request runs synchronously on one worker. Voice calls on reused
// threads get a fresh scope too. Never store these grants in the session cache.
thread_local! {
    static TASK: std::cell::RefCell<Option<std::collections::HashMap<String,bool>>> =
        const { std::cell::RefCell::new(None) };
}
pub struct TaskApprovals(Option<std::collections::HashMap<String,bool>>);
impl TaskApprovals {
    pub fn begin() -> Self {Self(TASK.with(|s|s.replace(Some(Default::default()))))}
    fn active()->bool { TASK.with(|s|s.borrow().is_some()) }
    fn get(key:&str)->Option<bool> { TASK.with(|s|s.borrow().as_ref()?.get(key).copied()) }
    fn save(key:&str,allow:bool) {
        TASK.with(|s|if let Some(map)=s.borrow_mut().as_mut(){map.insert(key.into(),allow);});
    }
}
impl Drop for TaskApprovals {
    fn drop(&mut self) {TASK.with(|s|s.replace(self.0.take()));}
}

pub struct ApprovalRegistry {
    voice: Mutex<Option<(VoiceOwner,VoiceNotice)>>,
    inner: Mutex<HashMap<String, Arc<(Mutex<ApprovalSlot>, Condvar)>>>,
    counter: Mutex<u64>,
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        ApprovalRegistry { voice:Mutex::new(None), inner: Mutex::new(HashMap::new()), counter: Mutex::new(0) }
    }

    pub(crate) fn listen_for_voice(&self,owner:VoiceOwner,notice:VoiceNotice) {
        *self.voice.lock().unwrap()=Some((owner,notice));
    }

    // Only a final quiet segment that began after this single request was
    // displayed can authorize it. Keep the map locked until the decision.
    pub(crate) fn voice_decide(&self, owner:&Arc<std::sync::atomic::AtomicBool>,
        began:Instant, yes:bool)->bool {
        let map=self.inner.lock().unwrap();
        if map.len()!=1 || owner.load(std::sync::atomic::Ordering::Acquire) {return false}
        let slot=map.values().next().unwrap();
        let mut s=slot.0.lock().unwrap();
        if s.decision.is_some() || !s.voice_owner.as_ref().is_some_and(|o|o.ptr_eq(&Arc::downgrade(owner)))
            || began < s.created + Duration::from_millis(500)
            || began.elapsed()>Duration::from_secs(8) {return false}
        s.decision=Some(yes);
        s.remember=false;
        s.task_only=false;
        slot.1.notify_all();
        true
    }

    fn register(&self, title: &str, detail: &str, cacheable: bool, task_scope: Option<&str>) -> (String, Arc<(Mutex<ApprovalSlot>, Condvar)>) {
        let mut c = self.counter.lock().unwrap();
        *c += 1;
        let id = format!("ap{}-{}", std::process::id(), *c);
        let voice=self.voice.lock().unwrap().clone().filter(|(weak,_)|
            super::current_stop_flag().is_some_and(|flag|weak.ptr_eq(&Arc::downgrade(&flag))));
        let slot = Arc::new((
            Mutex::new(ApprovalSlot {
                job_owner:super::current_stop_flag().as_ref().map(Arc::downgrade),
                voice_owner:voice.as_ref().map(|(owner,_)|owner.clone()),
                task_scope: task_scope.map(str::to_owned),
                task_only:false,
                title: title.chars().take(200).collect(),
                detail: detail.chars().take(2000).collect(),
                created: Instant::now(),
                decision: None,
                remember: false,
                cacheable,
            }),
            Condvar::new(),
        ));
        self.inner.lock().unwrap().insert(id.clone(), slot.clone());
        if let Some((_,notice))=voice {notice();}
        (id, slot)
    }

    pub(crate) fn waiting_for(&self, job:&Arc<std::sync::atomic::AtomicBool>)->bool {
        let owner=Arc::downgrade(job);
        self.inner.lock().unwrap().values().any(|slot| {
            let request=slot.0.lock().unwrap();
            request.decision.is_none() && request.job_owner.as_ref().is_some_and(|w| w.ptr_eq(&owner))
        })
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
                    voice_once:map.len()==1 && s.voice_owner.as_ref().and_then(|w|w.upgrade())
                        .is_some_and(|f|!f.load(std::sync::atomic::Ordering::Acquire)),
                    id: id.clone(),
                    title: s.title.clone(),
                    detail: s.detail.clone(),
                    age_secs: s.created.elapsed().as_secs(),
                    cacheable: s.cacheable,
                    task_scope:s.task_scope.clone(),
                })
            })
            .collect()
    }

    pub fn decide(&self, id: &str, approved: bool) -> bool {
        self.decide_remember(id, approved, false)
    }

    pub fn decide_remember(&self, id: &str, approved: bool, remember: bool) -> bool {
        self.decide_scoped(id,approved,remember,false)
    }

    pub fn decide_scoped(&self,id:&str,approved:bool,remember:bool,task_only:bool)->bool {
        let slot = self.inner.lock().unwrap().get(id).cloned();
        match slot {
            Some(slot) => {
                let mut s = slot.0.lock().unwrap();
                if s.decision.is_some() {
                    return false;
                }
                s.decision = Some(approved);
                // 只有可缓存审批才接受记住；危险操作记住请求直接忽略。
                s.task_only = approved && task_only && s.task_scope.is_some();
                s.remember = approved && remember && !task_only && s.cacheable;
                slot.1.notify_all();
                true
            }
            None => false,
        }
    }

    /// 注册并阻塞等待用户决定；超时自动拒绝，绝不默认放行。
    pub fn wait_screen(&self,title:&str,detail:&str,timeout:Duration)->bool {
        if !TaskApprovals::active(){return self.wait_decision(title,detail,timeout);}
        if super::stopped(){return false;}
        // Only called from the look_at_screen callback, never from desktop input.
        let scope="本任务内允许查看屏幕并向当前模型上传截图，不含鼠标键盘操作";
        if let Some(yes)=TaskApprovals::get(scope){return yes;}
        let (yes,_,task)=self.wait_scoped(title,detail,timeout,false,Some(scope));
        if task || !yes {TaskApprovals::save(scope,yes);}
        yes && !super::stopped()
    }
    pub fn wait_decision(&self, title: &str, detail: &str, timeout: Duration) -> bool {
        self.wait_decision_remember(title, detail, timeout, false).0
    }

    /// 同 wait_decision，另返回用户是否选了「本类不再问」。
    pub fn wait_decision_remember(
        &self, title: &str, detail: &str, timeout: Duration, cacheable: bool,
    ) -> (bool, bool) {
        let (yes,session,_) = self.wait_scoped(title,detail,timeout,cacheable,None);
        (yes,session)
    }

    fn wait_scoped(&self,title:&str,detail:&str,timeout:Duration,cacheable:bool,
        scope:Option<&str>)->(bool,bool,bool) {
        let (id, slot) = self.register(title, detail, cacheable,scope);
        let deadline = Instant::now() + timeout;
        let mut s = slot.0.lock().unwrap();
        loop {
            if super::stopped() {
                drop(s);
                self.inner.lock().unwrap().remove(&id);
                return (false,false,false);
            }
            if let Some(d) = s.decision {
                let remember = s.remember;
                let task_only = s.task_only;
                drop(s);
                self.inner.lock().unwrap().remove(&id);
                return (d, remember,task_only);
            }
            let now = Instant::now();
            if now >= deadline {
                drop(s);
                self.inner.lock().unwrap().remove(&id);
                return (false, false,false);
            }
            let (guard, _) = slot.1.wait_timeout(s, (deadline - now).min(Duration::from_millis(100))).unwrap();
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
    /// 批准缓存（本会话内存，重启即清）：同类操作免问的键集合。
    pub approval_cache: Mutex<HashSet<String>>,
}

impl Gate {
    pub fn cache_list(&self) -> Vec<String> {
        let mut v: Vec<String> =
            self.approval_cache.lock().unwrap().iter().cloned().collect();
        v.sort();
        v
    }
    pub fn cache_clear(&self) -> usize {
        let mut c = self.approval_cache.lock().unwrap();
        let n = c.len();
        c.clear();
        n
    }
    pub fn cache_revoke(&self, key: &str) -> bool {
        self.approval_cache.lock().unwrap().remove(key)
    }
}


/// 路径是否在任一根目录内（归一化比较）。
fn under_any(path: &str, roots: &[String]) -> bool {
    let n = policy::norm(path);
    roots.iter().any(|r| {
        let r = policy::norm(r);
        n == r || n.starts_with(&format!("{r}/"))
    })
}

/// 从命令/参数文本提取绝对盘符路径（应用层范围判定用，宁严勿松：
/// 提不到路径的命令按范围内处理，仍受审批轴与硬拦截约束）。
fn extract_drive_paths(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let c = bytes[i] as char;
        if c.is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && (i == 0 || !(bytes[i - 1] as char).is_ascii_alphanumeric())
        {
            let mut j = i + 2;
            while j < bytes.len() {
                let ch = bytes[j] as char;
                if ch.is_whitespace() || "\"'`;|&<>(){}".contains(ch) {
                    break;
                }
                j += 1;
            }
            out.push(text[i..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

impl Gate {
    /// 本次操作是否在沙箱范围内（两段执行的第一段判定）。
    fn in_scope(&self, req: &DecideRequest, axes: &Axes) -> bool {
        match axes.sandbox {
            SandboxMode::Unrestricted => true,
            SandboxMode::ReadOnly => false,
            SandboxMode::Workspace => {
                if !req.path.is_empty() {
                    if !under_any(&req.path, &axes.write_roots) {
                        return false;
                    }
                    // 多文件补丁：args_text 带全部路径，逐个查
                    if req.action == "apply_patch" {
                        return extract_drive_paths(&req.args_text)
                            .iter()
                            .all(|p| under_any(p, &axes.write_roots));
                    }
                    return true;
                }
                let text = if !req.command.is_empty() {
                    &req.command
                } else {
                    &req.args_text
                };
                if text.is_empty() {
                    // 截图/接管等无路径操作不属于工作区范围
                    return false;
                }
                let mut allowed = axes.write_roots.clone();
                allowed.push(self.roots.home.to_string_lossy().to_string());
                extract_drive_paths(text)
                    .iter()
                    .all(|p| under_any(p, &allowed))
            }
        }
    }

    /// 批准缓存键：同类操作同键。危险/不可归类返回 None（永不缓存）。
    /// 命令只缓存只读类动词（get-*/test-* 等白名单），写文件按父目录，
    /// MCP 按 server.tool；截图/接管/音量/删除类一律不缓存。
    fn cache_key(&self, req: &DecideRequest, action: &str) -> Option<String> {
        match action {
            "run_command" => {
                let cmd = req.command.trim().to_lowercase();
                let verb = cmd
                    .split_whitespace()
                    .next()?
                    .trim_matches(|c| c == '"' || c == '\'' || c == '&' || c == '.')
                    .rsplit(['\\', '/'])
                    .next()?
                    .trim_end_matches(".exe")
                    .to_string();
                const DANGER: [&str; 24] = [
                    "remove-", "move-", "rename-", "set-", "add-", "clear-",
                    "stop-", "start-", "restart-", "new-item", "out-file",
                    "invoke-", "del", "erase", "rmdir", "rd", "rm", "kill",
                    "format", "reg", "shutdown", "iex", "sc", "schtasks",
                ];
                if DANGER.iter().any(|d| verb.starts_with(d))
                    || cmd.contains('>')
                    || cmd.contains("remove-item")
                    || cmd.contains("set-content")
                {
                    return None;
                }
                let readonly_verb = verb.starts_with("get-")
                    || verb.starts_with("test-")
                    || verb.starts_with("measure-")
                    || verb.starts_with("select-")
                    || verb.starts_with("resolve-")
                    || verb.starts_with("convertto-")
                    || verb.starts_with("convertfrom-")
                    || matches!(
                        verb.as_str(),
                        "dir" | "ls" | "cat" | "type" | "echo" | "write-host"
                            | "whoami" | "hostname" | "ipconfig" | "ping"
                            | "where" | "where.exe" | "date"
                    );
                if readonly_verb {
                    Some(format!("只读命令 {verb}"))
                } else {
                    None
                }
            }
            "write_file" | "apply_patch" => {
                if req.path.is_empty() {
                    return None;
                }
                let n = policy::norm(&req.path);
                let parent = n.rsplit_once('/').map(|(p, _)| p.to_string())?;
                if parent.is_empty() {
                    return None;
                }
                Some(format!("写文件到 {parent}"))
            }
            "mcp_call" | "调用 MCP 工具" => {
                if req.tool.is_empty() || req.detail.contains("删除") {
                    return None;
                }
                Some(format!("MCP {}", req.tool))
            }
            _ => None,
        }
    }

    // Only unambiguous, read-only process queries and ordinary workspace
    // text writes are eligible. No shell composition, out-of-root or elevation.
    fn task_scope(&self,req:&DecideRequest,action:&str)->Option<String> {
        if req.kind!="exec" || !TaskApprovals::active(){return None;}
        match action {
            "run_command" if req.check=="command" => {
                static QUERY:std::sync::OnceLock<regex::Regex>=std::sync::OnceLock::new();
                let query=QUERY.get_or_init(||regex::Regex::new(
                    r#"(?i)^(?:tasklist(?:\.exe)?(?: +/fi +"imagename +eq +[a-z0-9_.-]+\.exe")?(?: +/fo +(?:table|list|csv))?|get-process(?: +(?:-name +)?[a-z0-9_.-]+)?(?: +-erroraction +silentlycontinue)?)$"#
                ).unwrap());
                query.is_match(req.command.trim()).then(||"查询本机进程列表和运行状态".into())
            }
            "write_file" if req.check=="write" => {
                let path=std::path::Path::new(&req.path);
                if !path.is_absolute() || path.is_symlink() {return None;}
                let ext=path.extension()?.to_str()?.to_ascii_lowercase();
                if !matches!(ext.as_str(),"txt"|"md"|"csv"|"json"|"tsv"){return None;}
                let parent=path.parent()?.canonicalize().ok()?;
                let axes=read_axes(&self.config_path,&self.roots.repo_root);
                if !axes.write_roots.iter().any(|r|std::path::Path::new(r).canonicalize().is_ok_and(|root|parent.starts_with(root))) {return None;}
                let dir=parent.to_string_lossy();
                Some(format!("在 {} 直接写入或覆盖 TXT、MD、CSV、JSON、TSV 文件（不含子目录）",dir.trim_start_matches(r"\\?\")))
            }
            _=>None
        }
    }

    /// 弹窗审批（含缓存读写）：命中缓存直接放行；批准且选记住则入缓存。
    fn ask_approval(
        &self, req: &DecideRequest, action: &str, detail: &str,
        mode_label: &str, escalation_note: Option<&str>,
    ) -> Decision {
        self.ask_approval_cached(req, action, detail, mode_label, escalation_note, true)
    }

    fn ask_approval_cached(
        &self, req: &DecideRequest, action: &str, detail: &str,
        mode_label: &str, escalation_note: Option<&str>, cache_allowed: bool,
    ) -> Decision {
        let reusable=cache_allowed && escalation_note.is_none();
        let key = if reusable { self.cache_key(req, action) } else { None };
        let scope=if reusable {self.task_scope(req,action)} else {None};
        let task_key=scope.as_ref().map(|s|format!("{mode_label}|{s}"));
        if let Some(yes)=task_key.as_deref().and_then(TaskApprovals::get) {
            let allowed=yes && !super::stopped();
            let label=if allowed {"approved-task"} else {"denied-task"};
            self.audit.write(action,detail,mode_label,label,scope.as_deref().unwrap_or(""));
            return Decision{allowed,decision:label.into(),mode:mode_label.into(),
                reason:if allowed{String::new()}else{"本任务未获授权，停止重试。".into()}};
        }
        if let Some(k) = &key {
            if self.approval_cache.lock().unwrap().contains(k) {
                self.audit.write(action, detail, mode_label, "approved-cached", k);
                return Decision {
                    allowed: true,
                    decision: "approved-cached".into(),
                    reason: String::new(),
                    mode: mode_label.into(),
                };
            }
        }
        let title = if req.title.is_empty() { action.to_string() } else { req.title.clone() };
        let mut shown = detail.to_string();
        if let Some(note) = escalation_note {
            shown.push_str(note);
        }
        if let Some(k) = &key {
            shown.push_str(&format!(
                "\n选「本类不再问」后，本会话内同类操作（{k}）免问，可在设置里撤销。"
            ));
        }
        let (ok, remember, task)=self.approvals.wait_scoped(
            &title,&shown,self.approval_timeout,key.is_some(),scope.as_deref());
        if let Some(k)=&task_key {
            if task || !ok {TaskApprovals::save(k,ok);}
        }
        if super::stopped() {
            self.audit.write(action,detail,mode_label,"cancelled","");
            return Decision{allowed:false,decision:"cancelled".into(),reason:"任务已停止。".into(),mode:mode_label.into()};
        }
        if ok && remember {
            if let Some(k) = &key {
                self.approval_cache.lock().unwrap().insert(k.clone());
            }
        }
        self.audit.write(
            action, detail, mode_label,
            if task {"approved-for-task"} else if ok && remember { "approved-remember" }
            else if ok { "approved" } else { "rejected" },
            key.as_deref().unwrap_or(""),
        );
        Decision {
            allowed: ok,
            decision: if ok { "approved".into() } else { "rejected".into() },
            reason: if ok {
                String::new()
            } else {
                "用户拒绝了这次操作。不要重试同一操作，换个办法或向用户说明。".into()
            },
            mode: mode_label.into(),
        }
    }
}

impl Gate {
    /// 硬检结果：reason=硬拦截原因；eligible=触碰只来自放行名单路径
    /// （可改走审批）；hit=目标命中名单（即使本身不敏感也强制审批）。
    fn hard_outcome(&self, req: &DecideRequest, list: &[String]) -> (Option<String>, bool, bool) {
        let roots = &self.roots;
        // 命令面：危险命令永不放行；受保护触碰剔除名单路径后消失才可放行
        let cmd_outcome = |cmd: &str| -> (Option<String>, bool, bool) {
            if let Some(why) = policy::hard_deny_command(cmd) {
                return (Some(why), false, false);
            }
            let hit = policy::text_hits_allowlist(cmd, list, roots);
            match policy::command_protected_reason(cmd, roots) {
                None => (None, false, hit),
                Some(why) => {
                    let stripped = policy::strip_allowlist_from_text(cmd, list, roots);
                    let eligible = hit
                        && policy::command_protected_reason(&stripped, roots).is_none();
                    (Some(why), eligible, hit)
                }
            }
        };
        let path_outcome = |path: &str, why: Option<String>| -> (Option<String>, bool, bool) {
            let hit = policy::allowlist_hit_path(path, list, roots);
            let eligible = hit && policy::never_allow_reason(path, roots).is_none();
            (why, eligible, hit)
        };
        match req.check.as_str() {
            "command" => cmd_outcome(&req.command),
            "write" => path_outcome(&req.path,
                policy::protected_write_reason(&req.path, roots)),
            "read" => path_outcome(&req.path,
                policy::sensitive_read_reason(&req.path, roots)),
            "url" => (policy::url_block_reason(&req.url), false, false),
            "mcp" => {
                let hit = policy::text_hits_allowlist(&req.args_text, list, roots);
                match policy::args_protected_reason(&req.args_text, roots) {
                    None => (None, false, hit),
                    Some(why) => {
                        let stripped =
                            policy::strip_allowlist_from_text(&req.args_text, list, roots);
                        let eligible = hit && policy::args_protected_reason(
                            &format!("Set-Content {stripped}"), roots).is_none();
                        (Some(why), eligible, hit)
                    }
                }
            }
            "patch" => {
                // args_text 每行一个目标路径，逐个查；任一受保护且未放行即硬拒
                let mut first_why = None;
                let mut all_eligible = true;
                let mut hit = false;
                for p in req.args_text.lines().filter(|l| !l.trim().is_empty()) {
                    let (why, eligible, h) = path_outcome(p.trim(),
                        policy::protected_write_reason(p.trim(), roots));
                    hit = hit || h;
                    if why.is_some() {
                        if first_why.is_none() { first_why = why; }
                        if !eligible { all_eligible = false; }
                    }
                }
                (first_why, all_eligible, hit)
            }
            _ => {
                // exec 未指明检查面时按已有字段全查，全部可放行才算可放行
                let mut reason = None;
                let mut eligible = true;
                let mut hit = false;
                let mut merge = |o: (Option<String>, bool, bool),
                                 reason: &mut Option<String>,
                                 eligible: &mut bool, hit: &mut bool| {
                    *hit = *hit || o.2;
                    if o.0.is_some() {
                        if reason.is_none() { *reason = o.0; }
                        if !o.1 { *eligible = false; }
                    }
                };
                if !req.command.is_empty() {
                    merge(cmd_outcome(&req.command), &mut reason, &mut eligible, &mut hit);
                }
                if !req.path.is_empty() {
                    merge(path_outcome(&req.path,
                        policy::protected_write_reason(&req.path, roots)),
                        &mut reason, &mut eligible, &mut hit);
                }
                if !req.args_text.is_empty() {
                    let o = {
                        let h = policy::text_hits_allowlist(&req.args_text, list, roots);
                        match policy::args_protected_reason(&req.args_text, roots) {
                            None => (None, false, h),
                            Some(why) => {
                                let stripped = policy::strip_allowlist_from_text(
                                    &req.args_text, list, roots);
                                let e = h && policy::args_protected_reason(
                                    &format!("Set-Content {stripped}"), roots).is_none();
                                (Some(why), e, h)
                            }
                        }
                    };
                    merge(o, &mut reason, &mut eligible, &mut hit);
                }
                (reason, eligible, hit)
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
        // 1) 硬拦截：任何档位。放行名单命中且触碰只来自名单路径时
        // 改走强制审批（永不缓存）；危险命令与 Core 配置目录永不放行。
        if req.kind == "check" || req.kind == "exec" {
            let list = read_allowlist(&self.config_path);
            let (why, eligible, hit) = self.hard_outcome(req, &list);
            if let Some(why) = &why {
                if !eligible {
                    return deny(&format!("hard-denied:{why}"),
                        format!("硬拦截：{why}。未在放行名单内，这类操作不执行；                                 如需放行，让用户在设置「放行名单」里填具体路径。"));
                }
            }
            if hit {
                // 只读档/仅聊天档不执行类操作，放行名单不突破这一层
                if req.kind == "exec" {
                    let axes = read_axes(&self.config_path, &self.roots.repo_root);
                    if mode == Mode::Chat
                        || (axes.explicit && axes.sandbox == SandboxMode::ReadOnly)
                    {
                        return deny("denied-chat",
                            "当前是只读/仅聊天档，不允许执行任务，放行名单也不突破。".into());
                    }
                }
                let note = match &why {
                    Some(w) => format!(
                        "\n注意：命中放行名单（原硬拦截：{w}）。批准仅本次有效，不缓存。"),
                    None => "\n注意：目标在放行名单内，本次仍需你批准，不缓存。".into(),
                };
                return self.ask_approval_cached(
                    req, &action, &detail,
                    &format!("{}/allowlist", mode.as_str()),
                    Some(&note), false,
                );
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
            if super::stopped() {
                self.audit.write(&action,&detail,mode.as_str(),"cancelled","");
                return Decision{allowed:false,decision:"cancelled".into(),reason:"任务已停止。".into(),mode:mode.as_str().into()};
            }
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
        // 3) 正交两轴（config 有新字段）/ 旧三档（无新字段，等价行为）
        let axes = read_axes(&self.config_path, &self.roots.repo_root);
        if axes.explicit {
            let label = format!("{}/{}", axes.sandbox.as_str(), axes.approval.as_str());
            let inside = self.in_scope(req, &axes);
            // 两段执行第一段：范围内 + 非 always -> 直接放行
            if inside && axes.approval != ApprovalPolicy::Always {
                self.audit.write(&action, &detail, &label, "allowed-in-scope", "");
                return Decision {
                    allowed: true,
                    decision: "allowed-in-scope".into(),
                    reason: String::new(),
                    mode: label,
                };
            }
            // 越界 + never -> 不弹窗直接拒绝（沙箱是硬边界）
            if !inside && axes.approval == ApprovalPolicy::Never {
                self.audit.write(&action, &detail, &label, "denied-out-of-scope", "");
                return Decision {
                    allowed: false,
                    decision: "denied-out-of-scope".into(),
                    reason: format!(
                        "超出沙箱范围（{}），且审批策略为不询问，已拒绝。                         让用户在设置里放宽沙箱范围或改审批策略。",
                        axes.sandbox.as_str()
                    ),
                    mode: label,
                };
            }
            // always，或越界提权（第二段）：弹窗，含批准缓存
            let note = if !inside {
                Some(format!(
                    "\n注意：超出沙箱范围（{}），批准即本次越界放行。",
                    axes.sandbox.as_str()
                ))
            } else {
                None
            };
            return self.ask_approval(req, &action, &detail, &label, note.as_deref());
        }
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
                self.ask_approval(req, &action, &detail, mode.as_str(), None)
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
            approval_cache: std::sync::Mutex::new(std::collections::HashSet::new()),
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
    fn gate_with_cfg(cfg_json: &str) -> (Gate, PathBuf) {
        static SEQ2: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-gate-axes-{}-{}", std::process::id(), seq));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".wbagent")).unwrap();
        let cfg = dir.join(".wbagent").join("config.json");
        std::fs::write(&cfg, cfg_json).unwrap();
        let roots = Roots::new(dir.clone(), PathBuf::from("D:/core-v2"));
        let audit = Arc::new(AuditLog::new(dir.join(".wbagent")));
        (Gate {
            roots, config_path: cfg, audit,
            approvals: Arc::new(ApprovalRegistry::new()),
            approval_timeout: Duration::from_millis(300),
            approval_cache: Mutex::new(HashSet::new()),
        }, dir)
    }

    #[test]
    fn axes_legacy_equivalence() {
        assert_eq!(axes_from_mode(Mode::Approve),
                   (SandboxMode::Unrestricted, ApprovalPolicy::Always));
        assert_eq!(axes_from_mode(Mode::Full),
                   (SandboxMode::Unrestricted, ApprovalPolicy::Never));
        assert_eq!(axes_from_mode(Mode::Chat),
                   (SandboxMode::ReadOnly, ApprovalPolicy::Always));
        assert_eq!(mode_from_axes(SandboxMode::Unrestricted, ApprovalPolicy::Always),
                   Mode::Approve);
        assert_eq!(mode_from_axes(SandboxMode::Workspace, ApprovalPolicy::Never),
                   Mode::Approve);
    }

    #[test]
    fn task_grants_expire_and_do_not_cross_workers() {
        let approvals=Arc::new(ApprovalRegistry::new());
        let one=approvals.clone();
        let response=std::thread::spawn(move||{
            let until=Instant::now()+Duration::from_secs(2);
            while Instant::now()<until {
                if let Some(request)=one.pending().first() {
                    assert!(request.task_scope.as_deref().unwrap().contains("截图"));
                    assert!(!request.cacheable);
                    assert!(one.decide_scoped(&request.id,true,false,true));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("missing approval");
        });
        {
            let _task=TaskApprovals::begin();
            assert!(approvals.wait_screen("look","first",Duration::from_secs(3)));
            response.join().unwrap();
            assert!(approvals.wait_screen("look","second",Duration::ZERO));
            assert!(!approvals.wait_decision("sensitive","unrelated",Duration::ZERO));
            let other=approvals.clone();
            assert!(!std::thread::spawn(move||{
                let _task=TaskApprovals::begin();
                other.wait_screen("look","concurrent",Duration::ZERO)
            }).join().unwrap());
            assert!(approvals.wait_screen("look","third",Duration::ZERO));
        }
        let _new=TaskApprovals::begin();
        assert!(!approvals.wait_screen("look","next",Duration::ZERO));
    }

    #[test]
    fn bounded_process_queries_exclude_shell_and_elevation() {
        let (gate,_dir)=gate_with_mode("approve");
        let task=|cmd:&str| gate.task_scope(&exec_cmd(cmd),"run_command");
        assert!(task("Get-Process").is_none());
        let _task=TaskApprovals::begin();
        let first=task("Get-Process -Name Weixin").unwrap();
        assert_eq!(task(r#"tasklist /fi "imagename eq Weixin.exe" /fo table"#).unwrap(),first);
        for raw in ["Start-Process x", "Get-Process; Write-Output 'other'", "Add-Type test",
            "tasklist > file","Get-Process | Stop-Process","Get-Process\nGet-Process","Get-Process $(hostname)","python test.py"] {
            assert_eq!(task(raw),None,"{raw}");
        }
    }

    #[test]
    fn only_explicit_task_approval_reuses_process_query() {
        for (approve,task_only,expected) in [(true,true,"approved-task"),(true,false,"rejected"),(false,true,"denied-task")] {
            let (mut gate,_dir)=gate_with_mode("approve");
            gate.approval_timeout=Duration::from_secs(2);
            let _task=TaskApprovals::begin();
            let registry=gate.approvals.clone();
            let response=std::thread::spawn(move||{
                for _ in 0..300 {
                    if let Some(p)=registry.pending().first() {
                        assert!(p.task_scope.is_some());
                        assert!(registry.decide_scoped(&p.id,approve,false,task_only));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("missing query request");
            });
            assert_eq!(gate.decide(&exec_cmd("Get-Process")).allowed,approve);
            response.join().unwrap();
            gate.approval_timeout=Duration::ZERO;
            assert_eq!(gate.decide(&exec_cmd("tasklist")).decision,expected);
            assert!(gate.cache_list().is_empty());
            assert!(!gate.decide(&exec_cmd("Write-Output test")).allowed);
        }
    }

    #[test]
    fn task_text_grant_bounds() {
        let (gate,dir)=gate_with_mode("approve");
        let _scope=TaskApprovals::begin();
        let root=dir.join("project");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(&gate.config_path,serde_json::json!({"permission_mode":"approve","write_roots":[root]}).to_string()).unwrap();
        let key=|path:PathBuf|gate.task_scope(&DecideRequest{
            kind:"exec".into(),check:"write".into(),action:"write_file".into(),
            path:path.display().to_string(),..Default::default()},"write_file");
        let txt=key(root.join("a.txt"));
        assert!(txt.is_some());
        assert_eq!(txt,key(root.join("b.md")));
        assert_ne!(txt,key(root.join("sub").join("c.json")));
        assert!(key(root.join("x.ps1")).is_none());
        assert!(key(dir.join("outside.txt")).is_none());
    }

    #[test]
    fn workspace_scope_two_stage() {
        // workspace + on_escalation：范围内自动，越界弹窗，never 越界直拒
        let (gate, dir) = gate_with_cfg(
            "{\"sandbox_mode\":\"workspace\",\"approval_policy\":\"on_escalation\"}");
        let inside = DecideRequest {
            kind: "exec".into(), action: "write_file".into(),
            path: "D:\\core-v2\\note.txt".into(), check: "write".into(),
            ..Default::default()
        };
        let d = gate.decide(&inside);
        assert!(d.allowed && d.decision == "allowed-in-scope", "{:?}", d.decision);
        // 越界无人审批 -> 超时拒绝（弹窗过）
        let outside = DecideRequest {
            path: "D:\\桌面\\note.txt".into(), ..inside.clone()
        };
        assert!(!gate.decide(&outside).allowed);
        let _ = std::fs::remove_dir_all(dir);

        let (gate, dir) = gate_with_cfg(
            "{\"sandbox_mode\":\"workspace\",\"approval_policy\":\"never\"}");
        assert!(gate.decide(&inside).allowed);
        let d = gate.decide(&outside);
        assert!(!d.allowed && d.decision == "denied-out-of-scope");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn gate_with_config(cfg_json: &str) -> (Gate, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1000);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "core-gate-allow-{}-{}", std::process::id(), seq));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".wbagent")).unwrap();
        let cfg = dir.join(".wbagent").join("config.json");
        std::fs::write(&cfg, cfg_json).unwrap();
        let roots = Roots::new(dir.clone(), PathBuf::from("D:/core-v2"));
        let audit = Arc::new(AuditLog::new(dir.join(".wbagent")));
        (Gate {
            roots, config_path: cfg, audit,
            approvals: Arc::new(ApprovalRegistry::new()),
            approval_timeout: Duration::from_millis(2000),
            approval_cache: Mutex::new(HashSet::new()),
        }, dir)
    }
    fn approve_next(gate: &Gate) -> std::thread::JoinHandle<()> {
        let approvals = gate.approvals.clone();
        std::thread::spawn(move || {
            for _ in 0..200 {
                if let Some(p) = approvals.pending().first() {
                    assert!(!p.cacheable, "放行审批不可缓存");
                    assert!(approvals.decide_remember(&p.id, true, true));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no pending approval");
        })
    }
    #[test]
    fn allowlist_write_and_read_ask_approval_even_full() {
        // Codex config 类路径：名单命中 -> 弹窗，批准放行且不入缓存
        let (gate, dir) = gate_with_config(
            "{\"permission_mode\":\"full\",\"hard_allowlist\":[\"C:\\\\Users\\\\tester\\\\.codex\\\\config.toml\",\"D:\\\\proj\\\\.env\"]}");
        let write = DecideRequest {
            kind: "exec".into(), action: "write_file".into(),
            title: "写文件".into(),
            path: "C:\\Users\\tester\\.codex\\config.toml".into(),
            check: "write".into(), ..Default::default()
        };
        let t = approve_next(&gate);
        assert!(gate.decide(&write).allowed);
        t.join().unwrap();
        assert!(gate.cache_list().is_empty());
        let read = DecideRequest {
            kind: "check".into(), action: "read_file".into(),
            path: "D:\\proj\\.env".into(),
            check: "read".into(), ..Default::default()
        };
        let t = approve_next(&gate);
        assert!(gate.decide(&read).allowed);
        t.join().unwrap();
        // 未命中敏感路径仍硬拒（不弹窗）
        let other = DecideRequest {
            kind: "check".into(), action: "read_file".into(),
            path: "D:\\other\\.env".into(),
            check: "read".into(), ..Default::default()
        };
        assert!(!gate.decide(&other).allowed);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn allowlist_never_overrides_never_layer() {
        // 名单手写 .wbagent 也无效；危险命令带名单路径仍硬拒
        let (gate, dir) = gate_with_config(
            "{\"permission_mode\":\"full\",\"hard_allowlist\":[\"C:\\\\Users\\\\tester\\\\.wbagent\\\\config.json\",\"C:\\\\Users\\\\tester\\\\.codex\\\\config.toml\"]}");
        let read = DecideRequest {
            kind: "check".into(), action: "read_file".into(),
            path: format!("{}\\.wbagent\\config.json", dir.to_string_lossy()),
            check: "read".into(), ..Default::default()
        };
        assert!(!gate.decide(&read).allowed);
        assert!(!gate.decide(&exec_cmd(
            "shutdown /s /t 0; Get-Content C:\\Users\\tester\\.codex\\config.toml")).allowed);
        assert!(!gate.decide(&exec_cmd(
            "Remove-Item C:\\Windows -Recurse -Force")).allowed);
        // 命令只触碰名单内受保护路径（.ssh）-> 弹窗批准放行
        let (gate2, dir2) = gate_with_config(
            "{\"permission_mode\":\"full\",\"hard_allowlist\":[\"C:\\\\Users\\\\tester\\\\.ssh\\\\config\"]}");
        let t = approve_next(&gate2);
        assert!(gate2.decide(&exec_cmd(
            "Set-Content C:\\Users\\tester\\.ssh\\config 'x'")).allowed);
        t.join().unwrap();
        // 同命令再带一个未放行受保护路径 -> 硬拒
        assert!(!gate2.decide(&exec_cmd(
            "Set-Content C:\\Users\\tester\\.ssh\\config 'x'; Set-Content C:\\Users\\tester\\.ssh\\id_rsa 'y'")).allowed);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }
    #[test]
    fn approval_cache_remember_revoke_and_danger() {
        let (gate, dir) = gate_with_cfg("{\"permission_mode\":\"approve\"}");
        // 危险命令不可缓存
        assert!(gate.cache_key(&exec_cmd("Remove-Item D:\\tmp\\x"), "run_command").is_none());
        assert!(gate.cache_key(&exec_cmd("Get-ChildItem D:\\桌面"), "run_command").is_some());
        assert!(gate.cache_key(&exec_cmd("python -c pass"), "run_command").is_none());
        // 批准并记住 -> 第二次免问；撤销 -> 恢复弹窗（超时拒绝）
        let approvals = gate.approvals.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..50 {
                if let Some(p) = approvals.pending().first() {
                    assert!(p.cacheable);
                    assert!(approvals.decide_remember(&p.id, true, true));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no pending");
        });
        assert!(gate.decide(&exec_cmd("Get-ChildItem D:\\桌面")).allowed);
        t.join().unwrap();
        let d = gate.decide(&exec_cmd("Get-ChildItem D:\\文档"));
        assert!(d.allowed && d.decision == "approved-cached");
        assert_eq!(gate.cache_list().len(), 1);
        assert_eq!(gate.cache_clear(), 1);
        assert!(!gate.decide(&exec_cmd("Get-ChildItem D:\\文档")).allowed);
        let _ = std::fs::remove_dir_all(dir);
    }
}
