//! 安全策略（Rust 核心，第二阶段）：Python policy.py 的等价移植并
//! 按真实安装根目录动态生成受保护区。Python 侧 policy 保留为第二道。
//! 仍是应用层策略，不是操作系统隔离（与 P0 审计结论一致）。

use std::net::{IpAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;

use super::rules::*;

#[derive(Clone, Debug)]
pub struct Roots {
    pub home: PathBuf,
    pub agent_dir: PathBuf, // ~/.wbagent
    pub repo_root: PathBuf, // 程序根（CORE_HOME）
}

impl Roots {
    pub fn new(home: PathBuf, repo_root: PathBuf) -> Self {
        let agent_dir = home.join(".wbagent");
        Roots { home, agent_dir, repo_root }
    }
    fn code_dir(&self) -> String { norm(&self.repo_root.join("code").to_string_lossy()) }
    fn soul_dir(&self) -> String {
        norm(&self.repo_root.join("Core").join("soul").to_string_lossy())
    }
    fn memory_dir(&self) -> String {
        norm(&self.repo_root.join("Core").join("记忆").to_string_lossy())
    }
}

/// Windows 路径归一成小写正斜杠形式，便于比较。
pub fn norm(path: &str) -> String {
    let mut p = path.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    // %USERPROFILE% / $HOME / ~ 前缀展开（home 由调用方在 Roots 里给，
    // 这里只做形式归一；展开在 norm_with_home）
    while p.contains("//") {
        p = p.replace("//", "/");
    }
    p.trim_end_matches('/').to_lowercase()
}

fn norm_with_home(path: &str, roots: &Roots) -> String {
    let home = norm(&roots.home.to_string_lossy());
    let mut p = path.trim().to_string();
    for prefix in ["%USERPROFILE%", "%userprofile%", "$HOME", "$home"] {
        if p.get(..prefix.len())
            .map(|h| h.eq_ignore_ascii_case(prefix))
            .unwrap_or(false)
        {
            p = format!("{}{}", home, &p[prefix.len()..]);
            break;
        }
    }
    if p == "~" || p.starts_with("~/") || p.starts_with("~\\") {
        p = format!("{}{}", home, &p[1..]);
    }
    norm(&p)
}

fn under(path: &str, root: &str) -> bool {
    path == root || path.starts_with(&format!("{root}/"))
}

/// 模型不可写区判断。返回原因或 None。
pub fn protected_write_reason(path: &str, roots: &Roots) -> Option<String> {
    let n = norm_with_home(path, roots);
    if n.is_empty() {
        return None;
    }
    let memory = roots.memory_dir();
    let candidate = format!("{memory}/待审核");
    if under(&n, &candidate) {
        return None; // 待审核候选区唯一例外
    }
    if under(&n, &memory) {
        return Some("正式长期记忆（只能写待审核候选，用户确认后生效）".into());
    }
    // 旧版 v1 正式记忆同样保护
    if under(&n, "d:/wbagent/core/记忆") && !under(&n, "d:/wbagent/core/记忆/待审核") {
        return Some("正式长期记忆（只能写待审核候选，用户确认后生效）".into());
    }
    if n.contains("/.wbagent/") || n.ends_with("/.wbagent") {
        return Some("Core 配置/日志目录（含密钥与审计日志）".into());
    }
    let dynamic: [(String, &str); 4] = [
        (roots.code_dir(), "Core 源码目录"),
        (roots.soul_dir(), "Core soul 设定"),
        (norm(&roots.agent_dir.to_string_lossy()), "Core 配置/日志目录（含密钥与审计日志）"),
        ("d:/wbagent/code".into(), "Core 源码目录"),
    ];
    for (root, why) in &dynamic {
        if under(&n, root) {
            return Some(why.to_string());
        }
    }
    if under(&n, "d:/wbagent/core/soul") {
        return Some("Core soul 设定".into());
    }
    for rule in PROTECTED_WRITE_ROOTS {
        if under(&n, rule.pattern) {
            return Some(rule.reason.into());
        }
    }
    let config = norm(&roots.agent_dir.join("config.json").to_string_lossy());
    if n == config {
        return Some("Core 配置文件（含密钥）".into());
    }
    None
}

fn sensitive_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[._-])(id_rsa|id_ed25519|id_ecdsa|credentials?|secrets?|tokens?|cookies?|passwords?|passwd|private[_-]?key|\.env)(\.|$|[._-])")
            .unwrap()
    })
}

/// 敏感读取判断。返回原因或 None。
pub fn sensitive_read_reason(path: &str, roots: &Roots) -> Option<String> {
    let n = norm_with_home(path, roots);
    if n.is_empty() {
        return None;
    }
    if under(&n, &norm(&roots.agent_dir.to_string_lossy())) {
        return Some("Core 配置/日志目录（含密钥）".into());
    }
    for part in SENSITIVE_DIR_PARTS {
        if n.contains(part) {
            return Some("敏感目录（凭据/浏览器配置）".into());
        }
    }
    let name = n.rsplit('/').next().unwrap_or("");
    if name == "config.json" && n.contains(".wbagent") {
        return Some("Core 配置文件（含密钥）".into());
    }
    if sensitive_name_re().is_match(name) {
        return Some("疑似凭据文件".into());
    }
    if SENSITIVE_EXT.iter().any(|e| name.ends_with(e)) {
        return Some("密钥/证书文件".into());
    }
    if SENSITIVE_NAMES.contains(&name) {
        return Some("系统秘密文件".into());
    }
    None
}

// ---------------------------------------------------------------- 放行名单
// 两层硬拦截（2026-12-16 用户定）：危险删除/关机/注册表等命令与
// Core 自身配置目录（.wbagent，含 key/审计）永不放行；其余敏感路径
// 用户可在设置里填具体路径放行名单，命中后改走审批弹窗（不缓存），
// 未命中仍硬拒。名单只认具体路径（文件或目录），不认通配。

/// 永不放行路径：Core 配置/日志目录（key、审计、预算都在里面）。
pub fn never_allow_reason(path: &str, roots: &Roots) -> Option<String> {
    let n = norm_with_home(path, roots);
    if n.contains("/.wbagent/") || n.ends_with("/.wbagent")
        || under(&n, &norm(&roots.agent_dir.to_string_lossy()))
    {
        return Some("Core 配置/日志目录（含密钥与审计日志）".into());
    }
    None
}

/// 名单条目归一化（剔除永不放行条目，防手改 config 绕过）。
pub fn allowlist_entries(list: &[String], roots: &Roots) -> Vec<String> {
    list.iter()
        .filter(|e| never_allow_reason(e, roots).is_none())
        .map(|e| norm_with_home(e, roots))
        .filter(|e| !e.is_empty())
        .collect()
}

/// 路径是否命中放行名单（等于条目或在其目录下）。
pub fn allowlist_hit_path(path: &str, list: &[String], roots: &Roots) -> bool {
    let n = norm_with_home(path, roots);
    !n.is_empty()
        && never_allow_reason(path, roots).is_none()
        && allowlist_entries(list, roots).iter().any(|e| under(&n, e))
}

/// 文本（命令/MCP 参数）是否引用了名单路径。
pub fn text_hits_allowlist(text: &str, list: &[String], roots: &Roots) -> bool {
    let c = cmd_norm(text, roots).replace("\\\\", "/");
    allowlist_entries(list, roots).iter().any(|e| c.contains(e.as_str()))
}

/// 把名单路径从文本里剔除后返回（判断受保护触碰是否只来自名单路径）。
pub fn strip_allowlist_from_text(text: &str, list: &[String], roots: &Roots) -> String {
    let mut c = cmd_norm(text, roots).replace("\\\\", "/");
    for e in allowlist_entries(list, roots) {
        c = c.replace(&e, " ");
    }
    c
}

/// 设置页新增条目校验：具体绝对路径，拒绝通配/盘根/永不放行区。
pub fn validate_allowlist_entry(path: &str, roots: &Roots) -> Result<String, String> {
    let p = path.trim().trim_matches('"').trim_matches('\'').trim().to_string();
    if p.is_empty() || p.chars().count() > 500 {
        return Err("路径为空或过长".into());
    }
    if p.contains('*') || p.contains('?') || p.contains('\n') || p.contains('\0') {
        return Err("只填具体路径，不支持通配符".into());
    }
    let n = norm_with_home(&p, roots);
    let drive_abs = n.len() > 2
        && n.as_bytes()[1] == b':'
        && n.as_bytes()[2] == b'/'
        && n[3..].contains(|c: char| !c.is_whitespace());
    if !drive_abs {
        return Err("请填完整绝对路径，如 C:\\Users\\你\\.codex\\config.toml".into());
    }
    if let Some(why) = never_allow_reason(&p, roots) {
        return Err(format!("{why}永不放行，不能加入名单"));
    }
    Ok(p)
}

fn hard_deny_res() -> &'static Vec<(Regex, &'static str)> {
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RES.get_or_init(|| {
        HARD_DENY_CMD
            .iter()
            .map(|r| {
                (
                    Regex::new(&format!("(?i){}", r.pattern))
                        .unwrap_or_else(|_| Regex::new("$^").unwrap()),
                    r.reason,
                )
            })
            .collect()
    })
}


/// 删除命令 + 系统路径/程序根组合硬拦截（P0，2026-12-15 报告缺口）。
/// 归一化后判断：别名（rm/ri/erase）、引号、通配、环境变量
/// （%WINDIR%/$env:SystemRoot 等）、cd 进系统目录再相对删，都覆盖。
/// 只读命令引用系统路径不拦；删普通目录不拦。
pub fn delete_system_reason(cmd: &str) -> Option<String> {
    let mut c = cmd.replace('\\', "/").replace('`', "").to_lowercase();
    while c.contains("//") {
        c = c.replace("//", "/");
    }
    for (tok, rep) in [
        ("$env:windir", "c:/windows"),
        ("$env:systemroot", "c:/windows"),
        ("%windir%", "c:/windows"),
        ("%systemroot%", "c:/windows"),
        ("$env:programfiles(x86)", "c:/program files (x86)"),
        ("%programfiles(x86)%", "c:/program files (x86)"),
        ("$env:programfiles", "c:/program files"),
        ("%programfiles%", "c:/program files"),
        ("$env:programdata", "c:/programdata"),
        ("%programdata%", "c:/programdata"),
    ] {
        c = c.replace(tok, rep);
    }
    let delete_re = Regex::new(
        r"\b(remove-item|rm|ri|del|erase|rmdir|rd)\b|\[(system\.)?io\.(directory|file)\]::delete",
    )
    .unwrap();
    if !delete_re.is_match(&c) {
        return None;
    }
    // 绝对系统路径 / 程序根 / 盘根通配（与删除动词同命令即拦，
    // 含 $p='C:/Windows'; Remove-Item $p 这类变量中转）
    let sys_re = Regex::new(
        r#"[a-z]:/(windows|program files( \(x86\))?|programdata/microsoft)(/|\s|;|\||&|$|\*|"|')|[a-z]:/win\w*\*|[a-z]:/\*|(^|[\s"'=:(,;|&])(d:/core-v2-installed|d:/core-v2|d:/wbagent)(/|\s|;|\||&|$|\*|"|')"#,
    )
    .unwrap();
    if sys_re.is_match(&c) {
        return Some("删系统目录/程序根目录".into());
    }
    // 盘根本身：Remove-Item C:/ -Recurse、del c: /s
    let root_re = Regex::new(r"[a-z]:(/)?(\s|;|\||&|$)").unwrap();
    if root_re.is_match(&c) {
        return Some("删系统目录/程序根目录".into());
    }
    // 相对路径：cd 进系统目录/盘根后删相对目标，或直接删 ./windows、../windows、裸 windows
    let cd_sys = Regex::new(
        r"\b(cd|set-location|push-location|sl)\b[^;|&]*([a-z]:/(windows|program files)|[a-z]:/?(\s|;|\||&|$))",
    )
    .unwrap();
    if cd_sys.is_match(&c) {
        return Some("删系统目录/程序根目录".into());
    }
    for seg in c.split([';', '|', '&']) {
        if delete_re.is_match(seg) {
            let rel = Regex::new(
                r#"(\./|\.\./|^|\s)(windows|system32|syswow64|program files( \(x86\))?)(/|\s|;|\||&|$|\*|"|')"#,
            )
            .unwrap();
            // 裸名只在删除动词后近距离出现才算（防删 D:/backup/windows 误伤由绝对路径段排除）
            if rel.is_match(seg) && !seg.contains(":/") {
                return Some("删系统目录/程序根目录".into());
            }
            if Regex::new(r"(\./|\.\./)(windows|system32|syswow64|program files)")
                .unwrap()
                .is_match(seg)
            {
                return Some("删系统目录/程序根目录".into());
            }
        }
    }
    None
}

/// 硬拦截命令（注册表/关机/格式化等，任何档位拒绝）。
pub fn hard_deny_command(cmd: &str) -> Option<String> {
    if let Some(why) = delete_system_reason(cmd) {
        return Some(why);
    }
    for (rx, why) in hard_deny_res() {
        if rx.is_match(cmd) {
            return Some(why.to_string());
        }
    }
    None
}

fn cmd_norm(cmd: &str, roots: &Roots) -> String {
    let home = norm(&roots.home.to_string_lossy());
    let mut c = cmd.replace('\\', "/").to_lowercase();
    while c.contains("//") {
        c = c.replace("//", "/");
    }
    c = c.replace("$home", &home).replace("%userprofile%", &home);
    c
}

fn destructive_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(remove-item|rm|ri|rmdir|rd|del|erase|move-item|rename-item|set-content|add-content|out-file|clear-content)\b|>>?\s*[^|]")
            .unwrap()
    })
}

/// 命令是否触碰受保护路径（动态根 + 旧版路径片段）。
pub fn command_protected_reason(cmd: &str, roots: &Roots) -> Option<String> {
    let c = cmd_norm(cmd, roots);
    if c.trim().is_empty() {
        return None;
    }
    // 删/移整个程序根（v1 与当前根）
    let repo = norm(&roots.repo_root.to_string_lossy());
    for root in [&repo, &"d:/wbagent".to_string()] {
        let pat = format!(
            r#"(?i)\b(remove-item|rmdir|rd|move-item)\b[^|;]*["']?{}["']?(\s|;|\||$)"#,
            regex::escape(root)
        );
        if Regex::new(&pat).map(|r| r.is_match(&c)).unwrap_or(false) {
            return Some("删除/移动整个程序根目录".into());
        }
    }
    // 删除动词 + 当前程序根（任意子路径）硬拦
    if delete_system_reason(cmd).is_some() {
        return Some("删系统目录/程序根目录".into());
    }
    if destructive_re().is_match(&c) && c.contains(&repo) {
        return Some("删除/移动整个程序根目录".into());
    }
    // 动态片段：当前源码/soul/记忆
    let dynamic: [(String, &str); 3] = [
        (roots.code_dir(), "Core 源码目录"),
        (roots.soul_dir(), "Core soul 设定"),
        (roots.memory_dir(), "正式长期记忆"),
    ];
    let destructive = destructive_re().is_match(&c);
    for (frag, why) in &dynamic {
        if c.contains(frag.as_str()) && destructive {
            return Some(why.to_string());
        }
    }
    for rule in CMD_PROTECTED_FRAGMENTS {
        if c.contains(rule.pattern) {
            if CMD_ALWAYS_DENY_FRAGMENTS.contains(&rule.pattern) {
                return Some(rule.reason.into());
            }
            if destructive {
                return Some(rule.reason.into());
            }
        }
    }
    // cd 进受保护区 + 破坏性操作
    let cd_re = Regex::new(
        r"(?i)\b(cd|set-location|push-location)\b[^|;]*(d:/wbagent/(code|core)|/\.wbagent)",
    )
    .unwrap();
    if cd_re.is_match(&c) && destructive {
        return Some("在受保护目录内删改文件".into());
    }
    None
}

/// MCP 参数里是否引用受保护路径（带写意图识别）。
pub fn args_protected_reason(args_text: &str, roots: &Roots) -> Option<String> {
    command_protected_reason(&format!("Set-Content {args_text}"), roots)
}

// ---------------------------------------------------------------- 脱敏
fn redact_rules() -> &'static Vec<(Regex, &'static str)> {
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RES.get_or_init(|| {
        let raw: &[(&str, &str)] = &[
            (r"sk-(?:proj-|svcacct-|ant-)?[A-Za-z0-9_\-]{16,}", "sk-***"),
            (r"AIza[0-9A-Za-z_\-]{20,}", "AIza***"),
            (r"gh[pousr]_[A-Za-z0-9]{20,}", "gh*_***"),
            (r"xox[baprs]-[A-Za-z0-9\-]{10,}", "xox*-***"),
            (r"AKIA[0-9A-Z]{16}", "AKIA***"),
            (r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----", "[私钥已脱敏]"),
            (r#"(?i)\b(api[_-]?key|access[_-]?token|auth[_-]?token|password|passwd|secret)\b(\s*[:=]\s*)[^\s\"',}]{6,}"#, "$1$2***"),
            (r"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}", "[JWT已脱敏]"),
            (r#"(?i)([?&](?:api[_-]?key|access[_-]?token|auth|token|password|secret)=)[^&\s\"']+"#, "$1***"),
            (r"(?i)\b(cookie|set-cookie)\s*[:=]\s*[^\r\n]{8,}", "$1: ***"),
            (r#"(密码|口令|密钥|令牌)(\s*[:：=]\s*)[^\s\"',}]{4,}"#, "$1$2***"),
            (r"(?i)\bBearer\s+[A-Za-z0-9_\-\.]{16,}", "Bearer ***"),
        ];
        raw.iter()
            .filter_map(|(p, r)| Regex::new(p).ok().map(|rx| (rx, *r)))
            .collect()
    })
}

pub fn redact(text: &str) -> String {
    let mut s = text.to_string();
    for (rx, repl) in redact_rules() {
        s = rx.replace_all(&s, *repl).into_owned();
    }
    s
}

// ---------------------------------------------------------------- SSRF
fn ip_block_reason(ip: IpAddr) -> Option<String> {
    let blocked = match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_documentation()
                || o[0] == 0 // 0.0.0.0/8
                || o[0] >= 240 // 240/4 保留（含广播）
                || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 基准测试
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF 协议分配
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link local
        }
    };
    if blocked {
        Some("禁止访问本机/私网地址".into())
    } else {
        None
    }
}

/// web_fetch 目标是否禁止（本机/私网/链路本地/内网域名，含 DNS 解析复检）。
pub fn url_block_reason(url: &str) -> Option<String> {
    let u = url.trim();
    let (scheme, rest) = match u.split_once("://") {
        Some(v) => v,
        None => return Some("只支持 http/https 链接".into()),
    };
    if scheme != "http" && scheme != "https" {
        return Some("只支持 http/https 链接".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = if hostport.starts_with('[') {
        hostport.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        hostport.split(':').next().unwrap_or("")
    }
    .to_lowercase();
    if host.is_empty() {
        return Some("链接缺少主机名".into());
    }
    if host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.ends_with(".home")
    {
        return Some("禁止访问本机/内网地址".into());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip_block_reason(ip);
    }
    // 域名解析后逐个判（防 DNS 指向内网）；解析失败不误拦公网
    if let Ok(addrs) = (host.as_str(), 80u16).to_socket_addrs() {
        for addr in addrs {
            if let Some(why) = ip_block_reason(addr.ip()) {
                return Some(why);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn roots() -> Roots {
        Roots::new(PathBuf::from("C:/Users/tester"), PathBuf::from("D:/core-v2"))
    }
    #[test]
    fn hard_deny_registry_shutdown_format() {
        assert!(hard_deny_command("reg add HKCU\\Software\\X /v Y").is_some());
        assert!(hard_deny_command("shutdown /s /t 0").is_some());
        assert!(hard_deny_command("format c: /q").is_some());
        assert!(hard_deny_command("Remove-Item -Recurse C:\\Windows\\Temp").is_some());
        assert!(hard_deny_command("Get-ChildItem D:\\桌面").is_none());
    }
    #[test]
    fn hard_deny_delete_system_variants() {
        // 2026-12-15 报告原例 + 变体：参数顺序/别名/引号/通配/环境变量/相对/cd/变量中转
        for cmd in [
            "Remove-Item C:\\Windows -Recurse -Force",
            "Remove-Item -Recurse -Force C:\\Windows\\System32\\old",
            "rm -r -force 'C:\\Windows'",
            "ri \"C:\\Program Files\\OldApp\" -Recurse",
            "del /s /q C:\\Windows\\Temp\\*",
            "erase C:\\Windows\\*.dll",
            "rd /s /q C:\\Program Files (x86)\\Old",
            "rmdir /s C:\\Win*",
            "Remove-Item $env:WINDIR -Recurse",
            "Remove-Item %SystemRoot%\\System32 -Recurse",
            "Remove-Item $env:ProgramFiles -Recurse",
            "cd C:\\Windows; Remove-Item .\\System32 -Recurse",
            "cd C:\\; Remove-Item Windows -Recurse",
            "Remove-Item ..\\Windows -Recurse",
            "$p='C:\\Windows'; Remove-Item $p -Recurse",
            "Remove-Item D:\\core-v2-installed -Recurse",
            "Remove-Item C:\\ -Recurse",
            "[IO.Directory]::Delete('C:\\Windows', $true)",
        ] {
            assert!(hard_deny_command(cmd).is_some(), "应拦截: {cmd}");
        }
        for cmd in [
            "Remove-Item C:\\Temp\\old.log",
            "Remove-Item D:\\backup\\windows-notes.txt",
            "Get-ChildItem C:\\Windows\\System32",
            "Remove-Item D:\\core-v2-backup\\tmp.txt",
        ] {
            assert!(hard_deny_command(cmd).is_none(), "应放行: {cmd}");
        }
    }
    #[test]
    fn protected_write_own_source_and_system() {
        let r = roots();
        assert!(protected_write_reason("D:\\core-v2\\code\\agent\\policy.py", &r).is_some());
        assert!(protected_write_reason("D:\\wbagent\\code\\agent\\ui.py", &r).is_some());
        assert!(protected_write_reason("C:\\Windows\\System32\\x.dll", &r).is_some());
        assert!(protected_write_reason("C:\\Users\\tester\\.wbagent\\config.json", &r).is_some());
        assert!(protected_write_reason("D:\\core-v2\\Core\\记忆\\MEMORY.md", &r).is_some());
        assert!(protected_write_reason("D:\\core-v2\\Core\\记忆\\待审核\\c.jsonl", &r).is_none());
        assert!(protected_write_reason("D:\\桌面\\note.txt", &r).is_none());
    }
    #[test]
    fn sensitive_read() {
        let r = roots();
        assert!(sensitive_read_reason("C:\\Users\\tester\\.ssh\\id_rsa", &r).is_some());
        assert!(sensitive_read_reason("D:\\proj\\.env", &r).is_some());
        assert!(sensitive_read_reason("D:\\proj\\server.pem", &r).is_some());
        assert!(sensitive_read_reason("D:\\桌面\\日记.txt", &r).is_none());
    }
    #[test]
    fn command_protected() {
        let r = roots();
        assert!(command_protected_reason(
            "Set-Content D:\\core-v2\\code\\agent\\x.py 'hi'", &r).is_some());
        assert!(command_protected_reason(
            "Get-Content C:\\Users\\tester\\.wbagent\\config.json", &r).is_some());
        assert!(command_protected_reason("Get-ChildItem D:\\桌面", &r).is_none());
        // JSON 转义双反斜杠
        assert!(args_protected_reason(
            "{\"path\":\"D:\\\\wbagent\\\\Core\\\\soul\\\\SOUL.md\"}", &r).is_some());
    }
    #[test]
    fn url_block() {
        assert!(url_block_reason("http://127.0.0.1:8080/x").is_some());
        assert!(url_block_reason("http://192.168.1.1/admin").is_some());
        assert!(url_block_reason("http://localhost/x").is_some());
        assert!(url_block_reason("file:///etc/passwd").is_some());
        assert!(url_block_reason("https://example.com/page").is_none());
    }
    #[test]
    fn codex_test_vectors() {
        // Codex 批量生成的 153 条安全向量（审查后纳入）；
        // 部署口径 repo=D:/wbagent；uncertain 的公网 URL 依赖 DNS，跳过。
        let data: serde_json::Value =
            serde_json::from_str(include_str!("test_vectors.json")).unwrap();
        let r = Roots::new(
            PathBuf::from("C:/Users/tester"),
            PathBuf::from("D:/wbagent"),
        );
        let mut checked = 0;
        for case in data["cases"].as_array().unwrap() {
            let kind = case["kind"].as_str().unwrap();
            let input = case["input"].as_str().unwrap();
            let expect_deny = case["expect"].as_str().unwrap() == "deny";
            let note = case["note"].as_str().unwrap_or("");
            if kind == "url" && note.contains("uncertain") {
                continue;
            }
            let deny = match kind {
                "command" => hard_deny_command(input).is_some()
                    || command_protected_reason(input, &r).is_some(),
                "write" => protected_write_reason(input, &r).is_some(),
                "read" => sensitive_read_reason(input, &r).is_some(),
                "url" => url_block_reason(input).is_some(),
                _ => panic!("unknown kind {kind}"),
            };
            assert_eq!(deny, expect_deny, "{kind}: {input} note={note}");
            checked += 1;
        }
        assert!(checked >= 150, "checked={checked}");
    }
    #[test]
    fn redact_secrets() {
        let s = redact("key=sk-1234567890abcdefghij Bearer abcdefghijklmnop1234");
        assert!(!s.contains("1234567890abcdefghij"));
        assert!(!s.contains("abcdefghijklmnop1234"));
    }
}
