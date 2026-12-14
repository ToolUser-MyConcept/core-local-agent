# -*- coding: utf-8 -*-
"""API key 快捷更换：识别服务商、验证 key、备份并保存配置、自重启。

安全约定：key 只写进 config.json，不进日志/审计/气泡；本模块不打印 key。
验证走 GET /models（不产生生成费用）；个别服务商不支持时退回 1 token 的最小对话。
"""
import datetime
import json
import os
import re
import shutil
import subprocess
import urllib.error
import urllib.request

import config

# 服务商表：label 显示名 / provider 写进配置的 provider 值 / base_url / 默认模型
# 默认模型只是首选：验证时若 /models 列表里没有，会自动挑一个可用的聊天模型。
PROVIDERS = {
    "gemini": {
        "label": "Gemini（谷歌）",
        "provider": "compatible",
        "base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
        "model": "gemini-3.5-flash-lite",
    },
    "deepseek": {
        "label": "DeepSeek",
        "provider": "deepseek",
        "base_url": "https://api.deepseek.com",
        "model": "deepseek-flash",
    },
    "agnes": {
        "label": "Agnes",
        "provider": "compatible",
        "base_url": "https://apihub.agnes-ai.com/v1",
        "model": "agnes-2.5-flash",
    },
    "zhipu": {
        "label": "智谱 GLM",
        "provider": "compatible",
        "base_url": "https://open.bigmodel.cn/api/paas/v4",
        "model": "glm-4-flash",
    },
    "kimi": {
        "label": "Kimi（月之暗面）",
        "provider": "compatible",
        "base_url": "https://api.moonshot.cn/v1",
        "model": "kimi-k2-turbo-preview",
    },
    "qwen": {
        "label": "通义千问",
        "provider": "compatible",
        "base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "model": "qwen-plus",
    },
    "openai": {
        "label": "OpenAI",
        "provider": "openai",
        "base_url": "https://api.openai.com/v1",
        "model": "gpt-4o-mini",
    },
    "anthropic": {
        "label": "Anthropic Claude",
        "provider": "anthropic",
        "base_url": "https://api.anthropic.com",
        "model": "claude-sonnet-4-5",
    },
}

# sk- 开头多家同格式，无法靠格式区分，必须让用户选
AMBIGUOUS = ["deepseek", "agnes", "kimi", "qwen", "openai"]


def detect(key):
    """按 key 格式识别服务商。

    返回 (provider_id 或 None, 候选列表)。唯一识别时 (id, [id])；
    多家同格式时 (None, 候选)；完全不认识时 (None, 全部)。
    """
    k = (key or "").strip()
    if k.startswith("AIza"):
        return "gemini", ["gemini"]
    if k.startswith("sk-ant-"):
        return "anthropic", ["anthropic"]
    if k.startswith(("sk-proj-", "sk-svcacct-")):
        return "openai", ["openai"]
    # 智谱：32 位十六进制 + '.' + 密钥段
    if re.fullmatch(r"[0-9a-fA-F]{32}\.[A-Za-z0-9_\-]+", k):
        return "zhipu", ["zhipu"]
    if k.startswith("sk-"):
        return None, list(AMBIGUOUS)
    return None, list(PROVIDERS.keys())


def current_label(cfg):
    """当前配置对应的服务商显示名（不含 key）。"""
    base = (cfg.get("base_url") or "").lower()
    model = cfg.get("model") or ""
    for pid, p in PROVIDERS.items():
        if base and base.rstrip("/") == p["base_url"].lower().rstrip("/"):
            return p["label"], model
    if "generativelanguage" in base:
        return PROVIDERS["gemini"]["label"], model
    return (cfg.get("provider") or "未知"), model


def _opener():
    """跟随系统代理（与语音/搜索一致），无代理则直连。"""
    try:
        import winreg
        with winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Internet Settings") as h:
            enable, _ = winreg.QueryValueEx(h, "ProxyEnable")
            server, _ = winreg.QueryValueEx(h, "ProxyServer")
        if enable and server:
            if "=" in server:  # 形如 http=127.0.0.1:7897;https=...
                parts = dict(s.split("=", 1) for s in server.split(";") if "=" in s)
                server = parts.get("https") or parts.get("http") or server
            if "://" not in server:
                server = "http://" + server
            return urllib.request.build_opener(
                urllib.request.ProxyHandler({"http": server, "https": server}))
    except Exception:
        pass
    return urllib.request.build_opener()


def _request(method, url, key, provider_id, payload=None, timeout=15):
    headers = {"content-type": "application/json"}
    if provider_id == "anthropic":
        headers["x-api-key"] = key
        headers["anthropic-version"] = "2023-06-01"
    else:
        headers["Authorization"] = "Bearer " + key
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with _opener().open(req, timeout=timeout) as r:
        return r.status, json.loads(r.read().decode("utf-8", "replace") or "{}")


_SKIP_WORDS = ("image", "video", "audio", "embed", "tts", "whisper",
               "dall", "sora", "moderation", "rerank", "voice")
_PREFER_WORDS = ("flash", "mini", "lite", "turbo", "chat", "plus", "air")


def _pick_model(ids, preferred):
    if preferred in ids:
        return preferred
    cand = [i for i in ids
            if not any(w in i.lower() for w in _SKIP_WORDS)]
    if not cand:
        return preferred
    def score(i):
        s = 0
        low = i.lower()
        for w in _PREFER_WORDS:
            if w in low:
                s -= 2
        if "reasoner" in low or "thinking" in low or "pro" in low:
            s += 3  # 贵/慢的靠后
        return (s, len(i))
    return sorted(cand, key=score)[0]


def verify(provider_id, key, timeout=15):
    """验证 key 可用。成功返回 (True, 选定模型, '')；失败 (False, '', 人话原因)。

    不记录 key；错误信息不含 key。
    """
    p = PROVIDERS[provider_id]
    base = p["base_url"].rstrip("/")
    models_url = base + ("/v1/models" if provider_id == "anthropic" else "/models")
    try:
        _, data = _request("GET", models_url, key, provider_id, timeout=timeout)
        ids = [d.get("id") for d in (data.get("data") or []) if d.get("id")]
        return True, _pick_model(ids, p["model"]), ""
    except urllib.error.HTTPError as e:
        if e.code in (400, 401, 403):
            return False, "", "key 无效或没有权限，检查有没有复制完整、是不是这家的 key。"
        if e.code not in (404, 405):
            return False, "", "验证失败（HTTP %s），稍后再试。" % e.code
        # /models 不支持 -> 退回最小对话验证
    except Exception:
        return False, "", "连不上服务商（网络或代理问题），配置没有改动。"
    try:
        if provider_id == "anthropic":
            _request("POST", base + "/v1/messages", key, provider_id,
                     {"model": p["model"], "max_tokens": 1,
                      "messages": [{"role": "user", "content": "hi"}]},
                     timeout=timeout)
        else:
            _request("POST", base + "/chat/completions", key, provider_id,
                     {"model": p["model"], "max_tokens": 1,
                      "messages": [{"role": "user", "content": "hi"}]},
                     timeout=timeout)
        return True, p["model"], ""
    except urllib.error.HTTPError as e:
        if e.code in (401, 403):
            return False, "", "key 无效或没有权限，检查有没有复制完整、是不是这家的 key。"
        return False, "", "验证失败（HTTP %s），稍后再试。" % e.code
    except Exception:
        return False, "", "连不上服务商（网络或代理问题），配置没有改动。"


def apply(provider_id, key, model):
    """备份旧配置并写入新配置。返回备份文件路径。"""
    p = PROVIDERS[provider_id]
    cfg = config.load()
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    backup = ""
    if os.path.exists(config.CONFIG_PATH):
        backup = config.CONFIG_PATH + ".bak-" + stamp
        shutil.copy2(config.CONFIG_PATH, backup)
    cfg["provider"] = p["provider"]
    cfg["base_url"] = p["base_url"]
    cfg["model"] = model or p["model"]
    cfg["api_key"] = key.strip()
    config.save(cfg)
    return backup


def restart_self():
    """经 WMI 拉起新进程后由调用方退出旧进程（新进程不挂在旧进程树上）。

    辅助 PowerShell 等 2 秒、杀旧 PID、再用 Win32_Process.Create 启动，
    避免新旧两个实例同时抢热键。
    """
    here = os.path.dirname(os.path.abspath(__file__))
    agent_py = os.path.join(here, "agent.py")
    pythonw = os.path.join(os.path.dirname(os.path.dirname(
        os.path.abspath(__import__("sys").executable))), "pythonw.exe")
    if not os.path.exists(pythonw):
        pythonw = os.path.join(os.path.expanduser("~"),
                               r"AppData\Local\Programs\Python\Python314\pythonw.exe")
    ps = (
        "Start-Sleep -Seconds 2; "
        "Stop-Process -Id %d -Force -ErrorAction SilentlyContinue; "
        "Start-Sleep -Milliseconds 500; "
        "Invoke-CimMethod -ClassName Win32_Process -MethodName Create "
        "-Arguments @{CommandLine = '\"%s\" \"%s\"'} | Out-Null"
        % (os.getpid(), pythonw, agent_py))
    subprocess.Popen(
        ["powershell", "-NoProfile", "-WindowStyle", "Hidden", "-Command", ps],
        creationflags=0x00000008 | 0x00000200,  # DETACHED_PROCESS | NEW_PROCESS_GROUP
        close_fds=True)
