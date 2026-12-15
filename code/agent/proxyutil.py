"""统一代理解析（P0 代理统一，与 Rust brain/llm.rs 同口径）。

环境变量优先，但本地代理端口失效（如残留旧端口）时自动落到
Windows 注册表系统代理；两者都失效则直连。模型/搜索/语音/MCP
共用同一结果，60 秒缓存。不改用户系统环境变量。
localhost/127.0.0.1 永远绕过代理。
"""
import os
import socket
import time
import urllib.parse
import urllib.request

_CACHE = {"at": 0.0, "value": None}
_ENV_KEYS = ("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy",
             "HTTP_PROXY", "http_proxy")


def _env_proxy():
    for k in _ENV_KEYS:
        v = (os.environ.get(k) or "").strip()
        if v:
            return v
    return None


def _registry_proxy():
    try:
        import winreg
        with winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Internet Settings") as h:
            enable, _ = winreg.QueryValueEx(h, "ProxyEnable")
            server, _ = winreg.QueryValueEx(h, "ProxyServer")
        if not enable or not server:
            return None
        if "=" in server:  # http=127.0.0.1:7897;https=...
            parts = dict(s.split("=", 1) for s in server.split(";") if "=" in s)
            server = parts.get("https") or parts.get("http") or server
        if "://" not in server:
            server = "http://" + server
        return server
    except Exception:
        return None


def proxy_alive(proxy):
    """本地代理探活；远程代理不探活，格式坏视为不可用。"""
    try:
        u = urllib.parse.urlparse(proxy if "://" in proxy else "http://" + proxy)
        host, port = u.hostname, u.port
    except Exception:
        return False
    if not host or not port:
        return False
    if host not in ("127.0.0.1", "localhost", "::1"):
        return True
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.3):
            return True
    except OSError:
        return False


def resolved_proxy():
    now = time.time()
    if now - _CACHE["at"] < 60:
        return _CACHE["value"]
    picked = None
    for cand in (_env_proxy(), _registry_proxy()):
        if cand and proxy_alive(cand):
            picked = cand
            break
    _CACHE["at"] = now
    _CACHE["value"] = picked
    return picked


def no_proxy_value():
    parts = [x.strip() for x in
             (os.environ.get("NO_PROXY") or os.environ.get("no_proxy") or "").split(",")
             if x.strip()]
    for h in ("localhost", "127.0.0.1", "::1"):
        if h not in parts:
            parts.append(h)
    return ",".join(parts)


def opener(*handlers):
    """带统一代理的 urllib opener；无可用代理则显式直连（不吃失效环境变量）。"""
    proxy = resolved_proxy()
    if proxy:
        return urllib.request.build_opener(
            urllib.request.ProxyHandler({"http": proxy, "https": proxy}),
            *handlers)
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}), *handlers)


def proxy_env():
    """子进程（MCP）统一代理环境，与模型/搜索同一解析。"""
    env = {"NO_PROXY": no_proxy_value(), "no_proxy": no_proxy_value()}
    proxy = resolved_proxy()
    if proxy:
        for k in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"):
            env[k] = proxy
    return env
