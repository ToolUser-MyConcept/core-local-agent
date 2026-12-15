"""执行层：跑命令、写文件、MCP 调用，全部挂在权限档位后面。

权限三档（config.permission_mode）：
  full     完全权限：免审批直接执行（硬拦截仍然生效）
  approve  需审批：写文件/跑命令/MCP 调用前弹确认，用户点头才执行
  chat     仅聊天：执行类工具全部禁用

硬拦截（任何档位都拒绝，包括完全权限）：
  改注册表、改系统设置、关机重启、格式化/磁盘操作、删系统目录、
  写系统目录。豆包改坏任务栏就是这类，宁可误拦不可放过。

所有执行类操作记审计日志 ~/.wbagent/audit.log（JSONL）。
"""
import datetime
import hashlib
import json
import os
import re
import subprocess
import threading

import config
import policy
import proxyutil
import rust_gate

AUDIT_PATH = os.path.join(config.AGENT_DIR, "audit.log")
AUDIT_MAX_BYTES = 5 * 1024 * 1024
AUDIT_KEEP = 5
AUDIT_KEEP_DAYS = 30
MCP_MANIFEST_PATH = os.path.join(
    config.REPO_ROOT, "tools", "mcp", "manifest.json")
MAX_OUTPUT = 12000
MAX_CMD_CHARS = 8000        # P2：单条命令长度上限
MAX_WRITE_CHARS = 200000    # P2：单次写文件字符上限
MAX_CAPTURE_BYTES = 262144  # P2：命令输出内存捕获上限（超出丢弃）

# ---------------------------------------------------------------- 硬拦截
_HARD_DENY_CMD = [
    (r"\breg\s+(add|delete|import)\b", "改注册表"),
    (r"Set-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", "改注册表"),
    (r"New-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", "改注册表"),
    (r"Remove-ItemProperty\s+.*HK(LM|CU|CR|U|CC):", "改注册表"),
    (r"TaskbarLocation|StuckRects", "改任务栏设置"),
    (r"\bshutdown(\.exe)?\b", "关机/重启"),
    (r"\brestart-computer\b|\bstop-computer\b", "关机/重启"),
    (r"\bformat\s+[a-z]:", "格式化磁盘"),
    (r"\bdiskpart\b|\bbcdedit\b", "磁盘/启动配置"),
    (r"\bnet\s+user\b|\bnet\s+localgroup\b", "改账户"),
    (r"Disable-(WindowsOptionalFeature|NetAdapter|Service)\b", "禁用系统组件"),
    (r"\bsc\s+(delete|config)\b", "改系统服务"),
    # 删系统目录/程序根：组合逻辑在 policy.delete_system_reason
]
_HARD_DENY_RE = [(re.compile(p, re.I), why) for p, why in _HARD_DENY_CMD]

_PROTECTED_WRITE = [
    r"C:\Windows", r"C:\Program Files", r"C:\Program Files (x86)",
    r"C:\ProgramData\Microsoft",
]


def hard_deny_command(cmd):
    """返回拦截原因，None 表示放行。"""
    why = policy.delete_system_reason(cmd)
    if why:
        return why
    for rx, why in _HARD_DENY_RE:
        if rx.search(cmd or ""):
            return why
    return None


def hard_deny_write(path):
    # 路径级保护：Core 源码/soul/正式记忆/配置日志/系统目录（policy.py）
    return policy.protected_write_reason(path)


# ---------------------------------------------------------------- 审计
_audit_lock = threading.Lock()


def _rotate_audit(now=None):
    now = now or datetime.datetime.now()
    try:
        if os.path.isfile(AUDIT_PATH) and os.path.getsize(AUDIT_PATH) >= AUDIT_MAX_BYTES:
            oldest = "%s.%d" % (AUDIT_PATH, AUDIT_KEEP)
            if os.path.exists(oldest):
                os.remove(oldest)
            for i in range(AUDIT_KEEP - 1, 0, -1):
                src = "%s.%d" % (AUDIT_PATH, i)
                if os.path.exists(src):
                    os.replace(src, "%s.%d" % (AUDIT_PATH, i + 1))
            os.replace(AUDIT_PATH, AUDIT_PATH + ".1")
        cutoff = now.timestamp() - AUDIT_KEEP_DAYS * 86400
        for i in range(1, AUDIT_KEEP + 1):
            path = "%s.%d" % (AUDIT_PATH, i)
            if os.path.isfile(path) and os.path.getmtime(path) < cutoff:
                os.remove(path)
    except Exception:
        pass


def audit(action, detail, mode, decision, result=""):
    # 第二阶段：审计由 Rust 核心统一写（同文件）；不可达回退本地写
    if rust_gate.audit(action, detail, mode, decision, result):
        return
    try:
        os.makedirs(config.AGENT_DIR, exist_ok=True)
        rec = {
            "ts": datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
            "action": action,
            "detail": policy.redact(str(detail))[:500],
            "mode": mode,
            "decision": decision,
            "result": policy.redact(str(result))[:300],
        }
        with _audit_lock:
            _rotate_audit()
            with open(AUDIT_PATH, "a", encoding="utf-8") as f:
                f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    except Exception:
        pass


# ---------------------------------------------------------------- 权限门
def _gate(cfg, approve, title, detail, command="", path="",
          args_text="", check_kind=""):
    """返回 (允许?, 拒绝说明)。第二阶段先经 Rust 核心决策
    （档位由 Rust 读配置，硬检+审批都在 Rust），Python 为第二道。"""
    rust = rust_gate.gate_exec(title, title, detail, command=command,
                               path=path, args_text=args_text,
                               check_kind=check_kind)
    if rust is not None:
        return rust
    mode = cfg.get("permission_mode", "approve")
    if mode == "chat":
        audit(title, detail, mode, "denied-chat")
        return False, "当前是「仅聊天」档，不允许执行任务。让用户在设置里改权限档位。"
    if mode == "full":
        audit(title, detail, mode, "allowed-full")
        return True, ""
    # approve 档
    if approve is None:
        audit(title, detail, mode, "denied-no-ui")
        return False, "当前是「需审批」档，但没有可用的确认界面，已拒绝。"
    ok = bool(approve(title, detail))
    audit(title, detail, mode, "approved" if ok else "rejected")
    if not ok:
        return False, "用户拒绝了这次操作。不要重试同一操作，换个办法或向用户说明。"
    return True, ""


# ---------------------------------------------------------------- 跑命令
def run_command(cmd, cfg, approve=None, timeout=None):
    cmd = str(cmd or "").strip()
    if not cmd:
        return "命令为空"
    if len(cmd) > MAX_CMD_CHARS:
        return "命令过长（上限 %d 字符），请拆小。" % MAX_CMD_CHARS
    why = hard_deny_command(cmd) or policy.command_protected_reason(cmd)
    if why:
        audit("run_command", cmd, cfg.get("permission_mode"), "hard-denied:" + why)
        return "硬拦截：%s。这类操作任何档位都不执行。" % why
    # 第三阶段：Rust 执行引擎统一执行（门控在 Rust 内，PowerShell 受控通道）
    try:
        _timeout = int(timeout or cfg.get("command_timeout", 60))
    except (TypeError, ValueError):
        _timeout = 60
    _timeout = max(5, min(_timeout, 600))
    rust = rust_gate.exec_call("/exec/command",
                               {"command": cmd, "timeout": _timeout},
                               timeout=_timeout + 320)
    if rust is not None:
        if not rust.get("ok"):
            return rust.get("error") or "已被 Rust 核心拒绝。"
        return "exit=%s\n%s" % (rust.get("exit_code", "?"),
                                 str(rust.get("output") or "（无输出）")[:MAX_OUTPUT])
    ok, msg = _gate(cfg, approve, "运行命令", cmd)
    if not ok:
        return msg
    try:
        timeout = int(timeout or cfg.get("command_timeout", 60))
    except (TypeError, ValueError):
        timeout = 60
    timeout = max(5, min(timeout, 600))
    try:
        # 边读边限：管道分块读，只保留前 MAX_CAPTURE_BYTES，超出丢弃，
        # 防一条命令刷出几百 MB 输出把内存吃满。
        import threading
        proc = subprocess.Popen(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", cmd],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            cwd=os.path.expanduser("~"))
        captured = {}

        def _drain(stream, key):
            buf = bytearray()
            try:
                while True:
                    chunk = stream.read(65536)
                    if not chunk:
                        break
                    if len(buf) < MAX_CAPTURE_BYTES:
                        buf += chunk[:MAX_CAPTURE_BYTES - len(buf)]
            except Exception:
                pass
            captured[key] = bytes(buf)

        threads = [threading.Thread(target=_drain, args=(proc.stdout, "out"),
                                     daemon=True),
                   threading.Thread(target=_drain, args=(proc.stderr, "err"),
                                     daemon=True)]
        for t in threads:
            t.start()
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            audit("run_command", cmd, cfg.get("permission_mode"), "timeout")
            return "命令超时（%d 秒）已终止。需要更久就拆小或调大 timeout。" % timeout
        for t in threads:
            t.join(timeout=5)
        stdout = captured.get("out", b"").decode("utf-8", "replace")
        stderr = captured.get("err", b"").decode("utf-8", "replace")
        out = stdout + (("\n[stderr]\n" + stderr) if stderr else "")
        out = out.strip() or "（无输出）"
        audit("run_command", cmd, cfg.get("permission_mode"),
              "done", "exit=%d" % proc.returncode)
        return "exit=%d\n%s" % (proc.returncode, out[:MAX_OUTPUT])
    except Exception as e:
        return "命令执行失败: %s: %s" % (type(e).__name__, e)


# ---------------------------------------------------------------- 写文件
def _in_roots(path, roots):
    real = os.path.realpath(path)
    for root in roots or []:
        try:
            r = os.path.realpath(os.path.expandvars(os.path.expanduser(str(root))))
            if os.path.commonpath([real, r]) == r:
                return True
        except Exception:
            pass
    return False


def write_file(path, content, cfg, approve=None, append=False):
    path = os.path.expandvars(os.path.expanduser(str(path or "")))
    if not path:
        return "路径为空"
    if len(str(content)) > MAX_WRITE_CHARS:
        return "内容过长（单次上限 %d 字符），请分段写。" % MAX_WRITE_CHARS
    why = hard_deny_write(path)
    if why:
        audit("write_file", path, cfg.get("permission_mode"), "hard-denied:" + why)
        return "硬拦截：%s。任何档位都不执行。" % why
    roots = cfg.get("write_roots") or [config.REPO_ROOT]
    inside = _in_roots(path, roots)
    detail = "%s文件: %s（%d 字符）%s" % (
        "追加" if append else "写入", path, len(str(content)),
        "" if inside else "\n注意：不在默认可写范围 %s 内" % "、".join(roots))
    # 第三阶段：Rust 执行引擎统一写文件（门控在 Rust 内）
    rust = rust_gate.exec_call("/exec/file/write",
                               {"path": path, "content": str(content),
                                "append": bool(append), "detail": detail})
    if rust is not None:
        if not rust.get("ok"):
            return rust.get("error") or "已被 Rust 核心拒绝。"
        return "已%s %s（%d 字符）" % ("追加" if append else "写入",
                                       rust.get("path") or path,
                                       rust.get("chars", len(str(content))))
    ok, msg = _gate(cfg, approve, "写文件", detail, path=path,
                    check_kind="write")
    if not ok:
        return msg
    try:
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        with open(path, "a" if append else "w", encoding="utf-8") as f:
            f.write(str(content))
        audit("write_file", path, cfg.get("permission_mode"), "done")
        return "已%s %s（%d 字符）" % ("追加" if append else "写入", path, len(str(content)))
    except Exception as e:
        return "写入失败: %s: %s" % (type(e).__name__, e)


# ---------------------------------------------------------------- MCP
# P1-01：只允许预装、固定版本、清单哈希校验通过的 MCP server。
# mcp_list_tools 只读 manifest 缓存，绝不启动或下载程序；真正 call 时
# 才启动本地程序，并把启动动作写入审计。
_MCP_ENV_ALLOW = {
    "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "DDG_REGION",
    "PYTHONIOENCODING",
}
_MCP_PERMISSION_LABELS = {
    "read": "只读",
    "local_write": "本地写",
    "local_write_irreversible": "本地写/不可逆",
    "network_read": "联网只读",
}


def _load_mcp_manifest():
    with open(MCP_MANIFEST_PATH, encoding="utf-8") as f:
        data = json.load(f) or {}
    if not isinstance(data.get("servers"), dict):
        raise RuntimeError("MCP manifest 格式无效")
    return data


def _sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _manifest_entry(cfg, name):
    specs = cfg.get("mcp_servers") or {}
    if name not in specs:
        raise RuntimeError("没有配置名为 %s 的 MCP server（已配: %s）"
                           % (name, "、".join(specs) or "无"))
    manifest = _load_mcp_manifest()
    entry = (manifest.get("servers") or {}).get(name)
    if not entry:
        raise RuntimeError("MCP server %s 未预装或不在固定清单中，已拒绝" % name)
    spec = specs[name] or {}
    if spec.get("manifest_server", name) != name:
        raise RuntimeError("MCP server %s 的清单绑定不一致，已拒绝" % name)
    if str(spec.get("command") or "") != str(entry.get("command") or ""):
        raise RuntimeError("MCP server %s 的 command 与固定清单不一致，已拒绝" % name)
    if [str(a) for a in (spec.get("args") or [])] != [
            str(a) for a in (entry.get("args") or [])]:
        raise RuntimeError("MCP server %s 的 args 与固定清单不一致，已拒绝" % name)
    env = spec.get("env") or {}
    bad_env = [k for k in env if str(k).upper() not in _MCP_ENV_ALLOW]
    if bad_env:
        raise RuntimeError("MCP server %s 含未允许的环境变量 %s，已拒绝"
                           % (name, "、".join(map(str, bad_env))))
    return spec, entry


def _verify_manifest_hashes(name, entry):
    files = entry.get("files") or []
    if not files:
        raise RuntimeError("MCP server %s 清单缺少哈希，已拒绝启动" % name)
    for item in files:
        path = str(item.get("path") or "")
        expected = str(item.get("sha256") or "").lower()
        if not path or not expected or not os.path.isfile(path):
            raise RuntimeError("MCP server %s 预装文件缺失: %s" % (name, path))
        actual = _sha256_file(path)
        if actual != expected:
            raise RuntimeError("MCP server %s 文件哈希不一致: %s" % (name, path))


class MCPServer:
    """一个已预装 MCP server 的 stdio 客户端（JSON-RPC 2.0，逐行）。"""

    def __init__(self, name, spec, entry, mode):
        self.name = name
        self.spec = spec or {}
        self.entry = entry or {}
        self.mode = mode
        self.proc = None
        self._id = 0
        self._lock = threading.Lock()

    def _start(self):
        if self.proc and self.proc.poll() is None:
            return
        _verify_manifest_hashes(self.name, self.entry)
        cmd = self.spec.get("command")
        args = [str(a) for a in (self.spec.get("args") or [])]
        env = dict(os.environ)
        for k, v in (self.spec.get("env") or {}).items():
            if str(k).upper() in ("HTTP_PROXY", "HTTPS_PROXY",
                                  "NO_PROXY", "ALL_PROXY"):
                continue  # 代理统一走 proxyutil，不听 spec 旧值
            env[str(k)] = str(v)
        for k in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy",
                  "https_proxy", "ALL_PROXY", "all_proxy"):
            env.pop(k, None)
        env.update(proxyutil.proxy_env())
        detail = "%s %s@%s command=%s args=%s" % (
            self.name, self.entry.get("package", ""),
            self.entry.get("version", ""), cmd, " ".join(args))
        audit("mcp_start", detail, self.mode, "start")
        try:
            self.proc = subprocess.Popen(
                [cmd] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, env=env, text=True,
                encoding="utf-8", errors="replace", bufsize=1)
            self._rpc("initialize", {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "wbagent", "version": "1.0"},
            })
            self._notify("notifications/initialized", {})
            audit("mcp_start", detail, self.mode, "done",
                  "pid=%s" % self.proc.pid)
        except Exception as e:
            audit("mcp_start", detail, self.mode, "error",
                  "%s: %s" % (type(e).__name__, e))
            raise

    def _send(self, obj):
        self.proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

    def _notify(self, method, params):
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def _rpc(self, method, params, timeout=60):
        with self._lock:
            self._id += 1
            rid = self._id
            self._send({"jsonrpc": "2.0", "id": rid,
                        "method": method, "params": params})
            result = {}

            def reader():
                while True:
                    line = self.proc.stdout.readline()
                    if not line:
                        result["error"] = "MCP server 退出"
                        return
                    try:
                        obj = json.loads(line)
                    except Exception:
                        continue
                    if obj.get("id") == rid:
                        result["obj"] = obj
                        return

            t = threading.Thread(target=reader, daemon=True)
            t.start()
            t.join(timeout)
            if "obj" not in result:
                raise RuntimeError(result.get("error") or "MCP 调用超时（%d 秒）" % timeout)
            obj = result["obj"]
            if "error" in obj:
                raise RuntimeError("MCP 错误: %s" % json.dumps(obj["error"], ensure_ascii=False)[:400])
            return obj.get("result") or {}

    def call(self, tool, arguments):
        self._start()
        res = self._rpc("tools/call", {"name": tool, "arguments": arguments or {}})
        parts = []
        for c in res.get("content") or []:
            if c.get("type") == "text":
                parts.append(c.get("text") or "")
            else:
                parts.append("[%s 内容]" % c.get("type"))
        text = "\n".join(parts).strip() or json.dumps(res, ensure_ascii=False)[:2000]
        if res.get("isError"):
            return "MCP 工具报错: " + text[:MAX_OUTPUT]
        return text[:MAX_OUTPUT]


_servers = {}
_servers_lock = threading.Lock()


def _server(cfg, name):
    spec, entry = _manifest_entry(cfg, name)
    key = (name, json.dumps(spec, ensure_ascii=False, sort_keys=True),
           str(entry.get("version") or ""))
    with _servers_lock:
        if key not in _servers:
            _servers[key] = MCPServer(
                name, spec, entry, cfg.get("permission_mode", "approve"))
        return _servers[key]


def mcp_list_tools(cfg, server=None):
    """只读固定清单缓存；不启动、不下载任何 MCP 程序。"""
    specs = cfg.get("mcp_servers") or {}
    if not specs:
        return "没有配置任何 MCP server。"
    names = [server] if server else list(specs)
    out = []
    for name in names:
        try:
            _spec, entry = _manifest_entry(cfg, name)
            tools = entry.get("tools") or []
            out.append("## %s（%s@%s，%d 个工具，清单缓存）" % (
                name, entry.get("package", ""), entry.get("version", ""),
                len(tools)))
            for t in tools:
                perm = _MCP_PERMISSION_LABELS.get(
                    t.get("permission"), t.get("permission") or "未标注")
                out.append("- %s [%s]: %s" % (
                    t.get("name"), perm,
                    (t.get("description") or "")[:120]))
        except Exception as e:
            out.append("## %s\n清单校验失败: %s" % (name, e))
    audit("mcp_list_tools", ",".join(names),
          cfg.get("permission_mode"), "manifest-cache")
    return "\n".join(out)[:MAX_OUTPUT]


def mcp_call(server, tool, arguments, cfg, approve=None):
    import json as _json
    why = rust_gate.check("mcp", "mcp_call",
                          args_text=_json.dumps(arguments or {},
                                                ensure_ascii=False))
    if why:
        return why if why.startswith("硬拦截") else "硬拦截：%s。任何档位都不执行。" % why
    why = policy.args_protected_reason(arguments)
    if why:
        audit("mcp_call", "%s.%s" % (server, tool),
              cfg.get("permission_mode"), "hard-denied: " + why)
        return "硬拦截：MCP 参数触碰受保护路径（%s），任何档位都不执行。" % why
    try:
        _spec, entry = _manifest_entry(cfg, server)
    except Exception as e:
        audit("mcp_call", "%s.%s" % (server, tool),
              cfg.get("permission_mode"), "hard-denied: manifest")
        return "硬拦截：%s" % e
    tool_entry = next((t for t in (entry.get("tools") or [])
                       if t.get("name") == tool), None)
    if tool_entry is None:
        audit("mcp_call", "%s.%s" % (server, tool),
              cfg.get("permission_mode"), "hard-denied: unknown-tool")
        return "硬拦截：工具 %s.%s 不在固定清单中，已拒绝。" % (server, tool)
    perm = _MCP_PERMISSION_LABELS.get(
        tool_entry.get("permission"), tool_entry.get("permission") or "未标注")
    detail = "MCP %s.%s [%s] 参数: %s" % (
        server, tool, perm,
        json.dumps(arguments or {}, ensure_ascii=False)[:400])
    ok, msg = _gate(cfg, approve, "调用 MCP 工具", detail)
    if not ok:
        return msg
    try:
        res = _server(cfg, server).call(tool, arguments or {})
        audit("mcp_call", detail, cfg.get("permission_mode"), "done")
        return res
    except Exception as e:
        audit("mcp_call", detail, cfg.get("permission_mode"), "error",
              "%s: %s" % (type(e).__name__, e))
        return "MCP 调用失败: %s: %s" % (type(e).__name__, e)
