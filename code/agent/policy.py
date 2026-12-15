"""安全策略层（2026-12-14 P0 审计修复）。

把权限判断从命令关键词里抽出来，按真实路径对象判断：
- Core 自身（源码 / soul / 正式记忆 / 配置 / 审计日志）模型不可写，
  write_file、run_command、MCP 三条路都查；
- read_file / list_dir / search_files 对敏感路径确定性拒绝；
- 工具结果回模型前做常见密钥格式脱敏；
- web_fetch 禁止本机/私网/链路本地目标（含重定向后复检）。

注意：这仍是应用层策略，不是操作系统隔离。approve 档下用户审批是
最后一道；full 档下命令仍以用户身份运行，蓄意混淆的命令可能绕过
文本层面的路径识别（见审计 P0-01，未做独立账户/VM 隔离）。
"""
import ipaddress
import os
import re
import socket
import urllib.parse

import config

# ---------------------------------------------------------------- 路径归一
def _norm(path):
    """Windows 路径归一成小写正斜杠形式，便于比较。"""
    p = os.path.expandvars(os.path.expanduser(str(path or "")))
    p = p.replace("\\", "/").strip().strip('"').strip("'")
    # 去掉 PowerShell 的 $HOME / ~ 前缀残留
    p = re.sub(r"^\$home(?=/|$)", config.HOME.replace("\\", "/"), p, flags=re.I)
    p = re.sub(r"^~(?=/|$)", config.HOME.replace("\\", "/"), p)
    p = re.sub(r"/+", "/", p)
    return p.rstrip("/").lower()


def _under(path_norm, root_norm):
    return path_norm == root_norm or path_norm.startswith(root_norm + "/")


_HOME_N = _norm(config.HOME)
_AGENT_DIR_N = _norm(config.AGENT_DIR)          # ~/.wbagent（配置/日志/会话）
_CODE_DIR_N = "d:/wbagent/code"                  # 源码（含看门狗）
_SOUL_DIR_N = _norm(os.path.join(config.CORE_DIR, "soul"))
_MEMORY_DIR_N = _norm(config.MEMORY_DIR)         # 正式记忆（候选子目录除外）
_CANDIDATE_DIR_N = _MEMORY_DIR_N + "/待审核"
_WBAGENT_N = "d:/wbagent"

# 模型不可写的根（候选记忆目录是唯一例外，由 candidates 模块内部写）
_PROTECTED_WRITE_ROOTS = [
    (_CODE_DIR_N, "Core 源码目录"),
    (_SOUL_DIR_N, "Core soul 设定"),
    (_AGENT_DIR_N, "Core 配置/日志目录（含密钥与审计日志）"),
    ("c:/windows", "系统目录"),
    ("c:/program files", "系统目录"),
    ("c:/program files (x86)", "系统目录"),
    ("c:/programdata/microsoft", "系统目录"),
]


def protected_write_reason(path):
    """path 是否落在模型不可写区。返回原因或 None。"""
    n = _norm(path)
    if not n:
        return None
    if _under(n, _CANDIDATE_DIR_N):
        return None  # 待审核候选区允许（正式记忆仍受保护）
    if _under(n, _MEMORY_DIR_N):
        return "正式长期记忆（只能写待审核候选，用户确认后生效）"
    if "/.wbagent/" in n or n.endswith("/.wbagent"):
        return "Core 配置/日志目录（含密钥与审计日志）"
    for root, why in _PROTECTED_WRITE_ROOTS:
        if _under(n, root):
            return why
    if n == _norm(config.CONFIG_PATH):
        return "Core 配置文件（含密钥）"
    return None


# ---------------------------------------------------------------- 敏感读取
_SENSITIVE_DIR_PARTS = [
    "/.ssh", "/.aws", "/.gnupg", "/.kube", "/.docker",
    "/appdata/local/google/chrome", "/appdata/local/microsoft/edge",
    "/appdata/local/brave", "/appdata/roaming/mozilla",
    "/appdata/local/packages",  # UWP 应用数据（含凭据）
    "/windows/system32/config",  # SAM/SECURITY 注册表蜂巢
    "/.wbagent",                 # Core 自己的配置/日志/会话
]
_SENSITIVE_NAME_RE = re.compile(
    r"(^|[._-])(id_rsa|id_ed25519|id_ecdsa|credentials?|secrets?|tokens?|"
    r"cookies?|passwords?|passwd|private[_-]?key|\.env)(\.|$|[._-])", re.I)
_SENSITIVE_EXT = (".pem", ".key", ".pfx", ".p12", ".keystore", ".kdbx")


def sensitive_read_reason(path):
    """path 是否敏感、禁止模型读取。返回原因或 None。"""
    n = _norm(path)
    if not n:
        return None
    if _under(n, _AGENT_DIR_N):
        return "Core 配置/日志目录（含密钥）"
    for part in _SENSITIVE_DIR_PARTS:
        if part in n:
            return "敏感目录（凭据/浏览器配置）"
    name = n.rsplit("/", 1)[-1]
    if name in ("config.json",) and ".wbagent" in n:
        return "Core 配置文件（含密钥）"
    if _SENSITIVE_NAME_RE.search(name):
        return "疑似凭据文件"
    if name.endswith(_SENSITIVE_EXT):
        return "密钥/证书文件"
    if name in ("sam", "security", "system", "ntuser.dat"):
        return "系统秘密文件"
    return None


# ---------------------------------------------------------------- 命令检查
# 命令文本里出现这些路径片段即视为触碰受保护区（路径级识别，非关键词黑名单）
_CMD_PROTECTED_FRAGMENTS = [
    ("d:/wbagent/code", "Core 源码目录"),
    ("d:/wbagent/core/soul", "Core soul 设定"),
    ("d:/wbagent/core/记忆", "正式长期记忆"),
    (".wbagent/config.json", "Core 配置文件（含密钥）"),
    (".wbagent/audit.log", "审计日志"),
    (".wbagent", "Core 配置/日志目录"),
    ("/.ssh", "SSH 密钥目录"),
    ("appdata/local/google/chrome", "浏览器配置目录"),
    ("appdata/local/microsoft/edge", "浏览器配置目录"),
    ("appdata/roaming/mozilla", "浏览器配置目录"),
]
_DESTRUCTIVE_RE = re.compile(
    r"\b(remove-item|rm|ri|rmdir|rd|del|erase|move-item|rename-item|"
    r"set-content|add-content|out-file|clear-content)\b|>>?\s*[^|]", re.I)

_DELETE_VERB_RE = re.compile(
    r"\b(remove-item|rm|ri|del|erase|rmdir|rd)\b"
    r"|\[(system\.)?io\.(directory|file)\]::delete", re.I)
_SYS_PATH_RE = re.compile(
    r"[a-z]:/(windows|program files( \(x86\))?|programdata/microsoft)"
    r"(/|\s|;|\||&|$|\*|\"|')"
    r"|[a-z]:/win\w*\*|[a-z]:/\*"
    r"|(^|[\s\"'=:(,;|&])(d:/core-v2-installed|d:/core-v2|d:/wbagent)"
    r"(/|\s|;|\||&|$|\*|\"|')", re.I)


def delete_system_reason(cmd):
    """删除命令 + 系统路径/程序根组合硬拦截（与 Rust policy 同口径）。

    覆盖别名、引号、通配、环境变量、cd 后相对删、变量中转。
    只读引用系统路径不拦，删普通目录不拦。
    """
    c = str(cmd or "").replace("\\", "/").replace("`", "").lower()
    c = re.sub(r"/+", "/", c)
    for tok, rep in (
            ("$env:windir", "c:/windows"), ("$env:systemroot", "c:/windows"),
            ("%windir%", "c:/windows"), ("%systemroot%", "c:/windows"),
            ("$env:programfiles(x86)", "c:/program files (x86)"),
            ("%programfiles(x86)%", "c:/program files (x86)"),
            ("$env:programfiles", "c:/program files"),
            ("%programfiles%", "c:/program files"),
            ("$env:programdata", "c:/programdata"),
            ("%programdata%", "c:/programdata")):
        c = c.replace(tok, rep)
    if not _DELETE_VERB_RE.search(c):
        return None
    if _SYS_PATH_RE.search(c):
        return "删系统目录/程序根目录"
    if re.search(r"[a-z]:(/)?(\s|;|\||&|$)", c):
        return "删系统目录/程序根目录"
    if re.search(r"\b(cd|set-location|push-location|sl)\b[^;|&]*"
                 r"([a-z]:/(windows|program files)|[a-z]:/?(\s|;|\||&|$))", c):
        return "删系统目录/程序根目录"
    for seg in re.split(r"[;|&]", c):
        if not _DELETE_VERB_RE.search(seg):
            continue
        if re.search(r"(\./|\.\./)(windows|system32|syswow64|program files)",
                     seg):
            return "删系统目录/程序根目录"
        if ":/" not in seg and re.search(
                r"(\./|\.\./|^|\s)(windows|system32|syswow64|"
                r"program files( \(x86\))?)(/|\s|;|\||&|$|\*|\"|')", seg):
            return "删系统目录/程序根目录"
    return None


def _cmd_norm(cmd):
    c = str(cmd or "").replace("\\", "/").lower()
    c = re.sub(r"/+", "/", c)  # JSON 转义的双反斜杠归一
    c = c.replace("$home", _HOME_N).replace("%userprofile%", _HOME_N)
    c = re.sub(r"(?<![\w/])~(?=/)", _HOME_N, c)
    return c


def command_protected_reason(cmd):
    """命令是否触碰受保护路径。返回原因或 None。

    规则：
    - 引用受保护路径且带写/删/重定向意图 -> 拒绝；
    - 引用 config/audit/.ssh/浏览器配置 -> 无论读写都拒绝（防外泄）；
    - 删除/移动整个程序根目录 -> 拒绝；
    - cd 进受保护目录再删改 -> 拒绝（粗粒度）。
    """
    if delete_system_reason(cmd):
        return "删系统目录/程序根目录"
    c = _cmd_norm(cmd)
    if not c.strip():
        return None
    # 删/移整个 wbagent 根（精确到根，不是子路径）
    if re.search(r"\b(remove-item|rmdir|rd|move-item)\b[^|;]*"
                 r"[\"']?d:/wbagent[\"']?(\s|;|\||$)", c):
        return "删除/移动整个程序根目录"
    always = (".wbagent", "/.ssh",
              "appdata/local/google/chrome", "appdata/local/microsoft/edge",
              "appdata/roaming/mozilla")
    for frag, why in _CMD_PROTECTED_FRAGMENTS:
        if frag in c:
            if frag in always:
                return why
            if _DESTRUCTIVE_RE.search(c):
                return why
    # cd / Set-Location 进受保护区 + 破坏性操作
    if re.search(r"\b(cd|set-location|push-location)\b[^|;]*"
                 r"(d:/wbagent/(code|core)|/\.wbagent)", c) \
            and _DESTRUCTIVE_RE.search(c):
        return "在受保护目录内删改文件"
    return None


def args_protected_reason(arguments):
    """MCP 参数里是否引用受保护路径（写类工具由审批兜底，这里先拦）。"""
    import json
    try:
        text = json.dumps(arguments or {}, ensure_ascii=False)
    except Exception:
        text = str(arguments)
    return command_protected_reason(
        "Set-Content " + text)  # 带写意图做路径识别


# ---------------------------------------------------------------- 脱敏
_REDACT_RULES = [
    (re.compile(r"sk-(?:proj-|svcacct-|ant-)?[A-Za-z0-9_\-]{16,}"), "sk-***"),
    (re.compile(r"AIza[0-9A-Za-z_\-]{20,}"), "AIza***"),
    (re.compile(r"gh[pousr]_[A-Za-z0-9]{20,}"), "gh*_***"),
    (re.compile(r"xox[baprs]-[A-Za-z0-9\-]{10,}"), "xox*-***"),
    (re.compile(r"AKIA[0-9A-Z]{16}"), "AKIA***"),
    (re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
                re.S), "[私钥已脱敏]"),
    (re.compile(r"(?i)\b(api[_-]?key|access[_-]?token|auth[_-]?token|password|"
                r"passwd|secret)\b(\s*[:=]\s*)[\"']?[^\s\"',}]{6,}"),
     r"\1\2***"),
    (re.compile(r"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}"),
     "[JWT已脱敏]"),
    (re.compile(r"(?i)([?&](?:api[_-]?key|access[_-]?token|auth|token|password|secret)=)"
                r"[^&\s\"']+"), r"\1***"),
    (re.compile(r"(?i)\b(cookie|set-cookie)\s*[:=]\s*[^\r\n]{8,}"),
     r"\1: ***"),
    (re.compile(r"(密码|口令|密钥|令牌)(\s*[:：=]\s*)[^\s\"',}]{4,}"),
     r"\1\2***"),
    (re.compile(r"(?i)\bBearer\s+[A-Za-z0-9_\-\.]{16,}"), "Bearer ***"),
]


def redact(text):
    """工具结果回模型前的常见密钥格式脱敏。"""
    s = str(text or "")
    for rx, repl in _REDACT_RULES:
        s = rx.sub(repl, s)
    return s


# ---------------------------------------------------------------- SSRF
def url_block_reason(url):
    """web_fetch 目标是否禁止（本机/私网/链路本地/内网域名）。"""
    try:
        u = urllib.parse.urlparse(str(url or ""))
    except Exception:
        return "链接无法解析"
    if u.scheme not in ("http", "https"):
        return "只支持 http/https 链接"
    host = (u.hostname or "").lower()
    if not host:
        return "链接缺少主机名"
    if host in ("localhost",) or host.endswith(".local") \
            or host.endswith(".lan") or host.endswith(".internal") \
            or host.endswith(".home"):
        return "禁止访问本机/内网地址"
    # 字面 IP 直接判
    try:
        ip = ipaddress.ip_address(host)
        return _ip_block_reason(ip)
    except ValueError:
        pass
    # 域名解析后逐个判（防 DNS 指向内网）
    try:
        infos = socket.getaddrinfo(host, None)
    except Exception:
        return None  # 解析失败交给请求本身报错，不在这里误拦公网
    for info in infos:
        sockaddr = info[4]
        try:
            ip = ipaddress.ip_address(sockaddr[0])
        except Exception:
            continue
        why = _ip_block_reason(ip)
        if why:
            return why
    return None


def _ip_block_reason(ip):
    if ip.is_loopback or ip.is_private or ip.is_link_local \
            or ip.is_multicast or ip.is_reserved or ip.is_unspecified:
        return "禁止访问本机/私网地址"
    return None
