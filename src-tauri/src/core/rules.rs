//! 安全规则表：由 Python policy.py / executor.py 移植（第二阶段）。
//! 纯数据表，不依赖外部 crate；匹配逻辑在 policy.rs。

pub struct Rule {
    pub pattern: &'static str,
    pub reason: &'static str,
}

/// 硬拦截命令（任何档位拒绝）：改注册表/系统设置/关机/格式化/删系统目录。
pub const HARD_DENY_CMD: &[Rule] = &[
    Rule { pattern: r"\breg\s+(add|delete|import)\b", reason: "改注册表" },
    Rule { pattern: r"Set-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", reason: "改注册表" },
    Rule { pattern: r"New-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", reason: "改注册表" },
    Rule { pattern: r"Remove-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", reason: "改注册表" },
    Rule { pattern: r"TaskbarLocation|StuckRects", reason: "改任务栏设置" },
    Rule { pattern: r"\bshutdown(\.exe)?\b", reason: "关机/重启" },
    Rule { pattern: r"\brestart-computer\b|\bstop-computer\b", reason: "关机/重启" },
    Rule { pattern: r"\bformat\s+[a-z]:", reason: "格式化磁盘" },
    Rule { pattern: r"\bdiskpart\b|\bbcdedit\b", reason: "磁盘/启动配置" },
    Rule { pattern: r"\bnet\s+user\b|\bnet\s+localgroup\b", reason: "改账户" },
    Rule { pattern: r"Disable-(WindowsOptionalFeature|NetAdapter|Service)\b", reason: "禁用系统组件" },
    Rule { pattern: r"\bsc\s+(delete|config)\b", reason: "改系统服务" },
    Rule { pattern: r"Remove-Item\s+.*(-Recurse).*(C:\\Windows|C:\\Program Files)", reason: "删系统目录" },
    Rule { pattern: r"\brmdir\s+/s.*(C:\\Windows|C:\\Program Files)", reason: "删系统目录" },
    Rule { pattern: r"\bdel\s+/[sq].*(C:\\Windows|C:\\Program Files)", reason: "删系统目录" },
];

pub const SENSITIVE_DIR_PARTS: &[&str] = &[
    "/.ssh", "/.aws", "/.gnupg", "/.kube", "/.docker",
    "/appdata/local/google/chrome", "/appdata/local/microsoft/edge",
    "/appdata/local/brave", "/appdata/roaming/mozilla",
    "/appdata/local/packages",
    "/windows/system32/config",
    "/.wbagent",
];

pub const SENSITIVE_EXT: &[&str] =
    &[".pem", ".key", ".pfx", ".p12", ".keystore", ".kdbx"];

pub const SENSITIVE_NAMES: &[&str] = &["sam", "security", "system", "ntuser.dat"];

/// 命令文本触碰受保护路径的片段（路径级识别，非关键词黑名单）。
pub const CMD_PROTECTED_FRAGMENTS: &[Rule] = &[
    Rule { pattern: "d:/wbagent/code", reason: "Core 源码目录" },
    Rule { pattern: "d:/wbagent/core/soul", reason: "Core soul 设定" },
    Rule { pattern: "d:/wbagent/core/记忆", reason: "正式长期记忆" },
    Rule { pattern: ".wbagent/config.json", reason: "Core 配置文件（含密钥）" },
    Rule { pattern: ".wbagent/audit.log", reason: "审计日志" },
    Rule { pattern: ".wbagent", reason: "Core 配置/日志目录" },
    Rule { pattern: "/.ssh", reason: "SSH 密钥目录" },
    Rule { pattern: "appdata/local/google/chrome", reason: "浏览器配置目录" },
    Rule { pattern: "appdata/local/microsoft/edge", reason: "浏览器配置目录" },
    Rule { pattern: "appdata/roaming/mozilla", reason: "浏览器配置目录" },
];

/// 无论读写都拒绝的片段（防外泄）。
pub const CMD_ALWAYS_DENY_FRAGMENTS: &[&str] = &[
    ".wbagent",
    "/.ssh",
    "appdata/local/google/chrome",
    "appdata/local/microsoft/edge",
    "appdata/roaming/mozilla",
];

/// 模型不可写的系统根（正斜杠小写形式）。
pub const PROTECTED_WRITE_ROOTS: &[Rule] = &[
    Rule { pattern: "c:/windows", reason: "系统目录" },
    Rule { pattern: "c:/program files", reason: "系统目录" },
    Rule { pattern: "c:/program files (x86)", reason: "系统目录" },
    Rule { pattern: "c:/programdata/microsoft", reason: "系统目录" },
];

/// 仅聊天档关闭的工具（执行/截图/联网/写记忆/MCP）。
pub const CHAT_DENIED_TOOLS: &[&str] = &[
    "run_command", "write_file", "mcp_call", "take_over_computer",
    "look_at_screen", "web_search", "web_fetch", "append_memory",
    "mcp_list_tools",
];
