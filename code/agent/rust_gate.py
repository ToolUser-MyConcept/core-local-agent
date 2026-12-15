# -*- coding: utf-8 -*-
"""Rust 核心门控客户端（第二阶段）。

Tauri 壳启动 Rust 门控服务后经环境变量 CORE_GATE_URL/CORE_GATE_TOKEN
注入 Python 服务。执行类操作先经 Rust 决策（权限三档/硬拦截/审批），
Python policy 保留为第二道。未注入（v1/开发/测试）时全部返回 None，
调用方回退原有 Python 逻辑——但只要注入了，门控不可达即拒绝执行，
绝不静默放行。
"""
import json
import os
import urllib.request

_URL = os.environ.get("CORE_GATE_URL", "").rstrip("/")
_TOKEN = os.environ.get("CORE_GATE_TOKEN", "")


def enabled():
    return bool(_URL and _TOKEN)


def _post(path, body, timeout=320):
    req = urllib.request.Request(
        _URL + path,
        data=json.dumps(body, ensure_ascii=False).encode("utf-8"),
        headers={"Content-Type": "application/json", "X-Core-Token": _TOKEN},
        method="POST")
    # 本机回环不走代理
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8") or "{}")


def decide(kind, action="", title="", detail="", command="", path="",
           url="", args_text="", tool="", check="", timeout_secs=0,
           http_timeout=320):
    """返回 Rust 决策 dict；未启用返回 None；不可达抛异常（调用方拒绝）。"""
    if not enabled():
        return None
    return _post("/decide", {
        "kind": kind, "action": action, "title": title, "detail": detail,
        "command": command, "path": path, "url": url,
        "args_text": args_text, "tool": tool, "check": check,
        "timeout_secs": timeout_secs,
    }, timeout=http_timeout)


def check(check_kind, action="", command="", path="", url="", args_text=""):
    """硬检：返回拒绝原因或 None（未启用/通过）。门控不可达返回拒绝原因。"""
    if not enabled():
        return None
    try:
        d = decide("check", action=action, command=command, path=path,
                   url=url, args_text=args_text, check=check_kind)
    except Exception as e:
        return "Rust 核心门控不可达，已拒绝执行（%s）" % type(e).__name__
    if d and not d.get("allowed"):
        return d.get("reason") or "硬拦截"
    return None


def gate_exec(action, title, detail, command="", path="", args_text="",
              check_kind=""):
    """执行门：返回 (允许?, 拒绝说明)；未启用返回 None 表示走 Python 旧门。"""
    if not enabled():
        return None
    try:
        d = decide("exec", action=action, title=title, detail=detail,
                   command=command, path=path, args_text=args_text,
                   check=check_kind)
    except Exception as e:
        return False, "Rust 核心门控不可达，已拒绝执行（%s）。" % type(e).__name__
    if d.get("allowed"):
        return True, ""
    return False, d.get("reason") or "已被 Rust 核心拒绝。"


def approve(title, detail):
    """审批回调：经 Rust 审批注册表阻塞等待；未启用返回 None。"""
    if not enabled():
        return None
    try:
        d = decide("approve_only", action="approve", title=title,
                   detail=detail)
    except Exception:
        return False
    return bool(d.get("allowed"))


def audit(action, detail, mode, decision, result=""):
    """审计转发 Rust（同文件 JSONL）；未启用返回 False 走本地写。"""
    if not enabled():
        return False
    try:
        _post("/audit", {"action": action, "detail": str(detail)[:500],
                         "mode": mode or "", "decision": decision,
                         "result": str(result)[:300]}, timeout=5)
        return True
    except Exception:
        return False


def scheduler_acquire(wait_ms=120000):
    """申请调度槽；未启用返回 ''（不调度）；满且超时返回 None。"""
    if not enabled():
        return ""
    try:
        d = _post("/scheduler/acquire", {"wait_ms": wait_ms},
                  timeout=wait_ms / 1000 + 10)
        return d.get("lease") if d.get("ok") else None
    except Exception:
        return None


def scheduler_release(lease):
    if not enabled() or not lease:
        return
    try:
        _post("/scheduler/release", {"lease": lease}, timeout=5)
    except Exception:
        pass


# ---------------------------------------------------------------- 第三阶段执行层
def exec_call(route, body, timeout=320):
    """Rust 执行引擎调用。未启用返回 None（走 Python 旧执行层）；
    已启用但不可达/被拒返回 {"ok": False, "error": ...}，绝不静默放行。"""
    if not enabled():
        return None
    import urllib.error
    try:
        return _post(route, body, timeout=timeout)
    except urllib.error.HTTPError as e:
        try:
            data = json.loads(e.read().decode("utf-8") or "{}")
        except Exception:
            data = {}
        data.setdefault("ok", False)
        data.setdefault("error", "Rust 执行层拒绝（HTTP %s）" % e.code)
        return data
    except Exception as e:
        return {"ok": False,
                "error": "Rust 核心执行层不可达，已拒绝执行（%s）。" % type(e).__name__}


def confirm_always(title, detail, timeout_secs=30):
    """无条件弹窗确认（任何权限档都弹，含完全权限）；拒绝/超时/门控
    不可用一律 False。系统音量调整专用：用户 2026-12-15 规则。"""
    if not enabled():
        return False
    try:
        d = decide("confirm_always", action="adjust_system_volume",
                   title=title, detail=detail,
                   timeout_secs=timeout_secs,
                   http_timeout=timeout_secs + 10)
    except Exception:
        return False
    return bool(d.get("allowed"))
