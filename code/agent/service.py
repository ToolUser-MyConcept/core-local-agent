# -*- coding: utf-8 -*-
"""Core v2 本地服务桥（换脑子第一阶段后：语音/接管桥 + 旧脑子回滚）。

Rust 脑子接管面板接口后，本服务由 Tauri 壳拉起作语音/接管桥：
语音转写经 CORE_BRAIN_URL 委托 Rust 脑子问答（voice_mode），
语音状态/错误/转写事件回推脑子；看屏幕/接管经内部端点桥回本服务。
未设 CORE_BRAIN_URL 时保持旧行为（Python 脑子全功能），可回滚。
原接口面保留：
- 只绑定 127.0.0.1、随机端口；每次启动生成令牌，请求必须带
  X-Core-Token 头（Tauri 壳经环境变量注入并转交前端）。
- 只用标准库 http.server，不新增依赖；模型/MCP/记忆/语音/权限
  全部复用现有模块，本文件只做桥接，不重写业务逻辑。
- 聊天与语音问答是异步 job；状态、审批请求、语音状态经
  GET /events?since=N 轮询（审批在工作线程阻塞等待用户决定，
  超时自动拒绝，绝不默认放行）。
- 配置对外只暴露脱敏视图：api_key 永不回传，只报 has_key。

启动：python service.py [--port 0]
就绪后向 stdout 打印一行：CORE_SERVICE_READY {"port": N}
令牌从环境变量 CORE_SERVICE_TOKEN 读取；未设置时自动生成并
随就绪行一并打印（仅供本机开发，Tauri 壳会预先注入）。
"""
import argparse
import datetime
import json
import os
import secrets
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import apiswitch   # noqa: E402
import budget      # noqa: E402
import candidates  # noqa: E402
import config      # noqa: E402
import privacy     # noqa: E402
import rust_gate   # noqa: E402
import session     # noqa: E402

APPROVAL_TIMEOUT = 300          # 秒；超时自动拒绝
MAX_BODY = 64 * 1024            # 请求体硬上限
MAX_TEXT = 8000                 # 单条聊天输入上限（与工具参数上限一致）
EVENT_KEEP = 500                # 事件环保留条数
VOICE_LOG_PATH = os.path.join(config.AGENT_DIR, "voice.log")
VOICE_SOURCES = ("hotkey", "frontend", "api", "unknown")


def _voice_log(msg):
    """语音启停来源日志：与 voicemode 共用 voice.log，便于追误触发。"""
    try:
        os.makedirs(os.path.dirname(VOICE_LOG_PATH), exist_ok=True)
        with open(VOICE_LOG_PATH, "a", encoding="utf-8") as f:
            f.write("%s %s\n" % (datetime.datetime.now().strftime(
                "%Y-%m-%d %H:%M:%S"), msg))
    except Exception:
        pass


def _voice_source(source):
    return source if source in VOICE_SOURCES else "unknown"

# 设置页可改字段白名单：类型与取值域写死，前端传什么都不越界。
SETTING_RULES = {
    "language": ("zh", "en"),
    "permission_mode": ("full", "approve", "chat"),
    "think_level": ("off", "low", "medium", "high"),
    "activity_collection_enabled": (True, False),
}


class CoreService:
    """桥接核心：持有 cfg/Brain/语音引擎，处理全部 API 语义。

    brain_factory / voice_factory 可注入，测试用假实现，
    不碰真实模型、麦克风与配置。
    """

    def __init__(self, cfg=None, brain_factory=None, voice_factory=None,
                 save_cfg=None, brain_url=None, brain_token=None):
        self._lock = threading.Lock()
        self.cfg = cfg if cfg is not None else config.load()
        self._save_cfg = save_cfg or config.save
        self._brain_factory = brain_factory or self._default_brain
        self._voice_factory = voice_factory or self._default_voice
        self._brain = None
        self._voice = None
        self.voice_state = "off"        # off|listening|thinking|speaking
        self._jobs = {}                 # id -> {status, answer, error}
        self._events = []               # [{seq, type, ...}]
        self._event_seq = 0
        self._approvals = {}            # id -> {title, detail, event, ok}
        # 换脑子第一阶段：设了 CORE_BRAIN_URL 即语音委托 Rust 脑子，
        # 本服务只做语音/接管桥；未设则旧 Python 脑子全功能（回滚）。
        self._brain_url = (brain_url if brain_url is not None
                           else os.environ.get("CORE_BRAIN_URL", "")).rstrip("/")
        self._brain_token = (brain_token if brain_token is not None
                             else os.environ.get("CORE_BRAIN_TOKEN", ""))

    # ------------------------------------------------------------ 基础
    def _default_brain(self, cfg, approve_fn):
        # agent.py 顶层加载 Windows API，只能在 Windows 上导入；
        # 延迟到真正聊天时，设置/候选等接口在任何平台可用。
        from agent import Brain
        return Brain(cfg, approve_fn=approve_fn)

    def _default_voice(self, on_utterance, on_state, on_error):
        from voicemode import VoiceEngine
        return VoiceEngine(on_utterance, on_state=on_state,
                           on_error=on_error)

    def emit(self, type_, **fields):
        with self._lock:
            self._event_seq += 1
            ev = {"seq": self._event_seq, "type": type_,
                  "ts": time.time()}
            ev.update(fields)
            self._events.append(ev)
            del self._events[:-EVENT_KEEP]
            return ev

    def events_since(self, since):
        with self._lock:
            return [e for e in self._events if e["seq"] > since], \
                self._event_seq

    def _get_brain(self):
        if self._brain is None:
            self._brain = self._brain_factory(self.cfg, self._approve)
        return self._brain

    def _reload_cfg(self):
        """配置变更后重建 Brain，使新模型/权限/语言即时生效。"""
        self._brain = None

    # ------------------------------------------------------------ 审批
    def _approve(self, title, detail):
        """工具层审批回调：第二阶段经 Rust 审批注册表阻塞等待
        （前端轮询 Rust pending 并决定）；未接 Rust 时走事件+/approve。"""
        rust = rust_gate.approve(title, detail)
        if rust is not None:
            return rust
        aid = uuid.uuid4().hex[:12]
        gate = threading.Event()
        with self._lock:
            self._approvals[aid] = {"title": str(title)[:200],
                                    "detail": str(detail)[:2000],
                                    "event": gate, "ok": False}
        self.emit("approval", id=aid, title=str(title)[:200],
                  detail=str(detail)[:2000])
        gate.wait(APPROVAL_TIMEOUT)
        with self._lock:
            rec = self._approvals.pop(aid, None)
        ok = bool(rec and rec["ok"])
        self.emit("approval_done", id=aid, approved=ok)
        return ok

    def decide_approval(self, aid, approved):
        with self._lock:
            rec = self._approvals.get(aid)
            if rec is None:
                return False
            rec["ok"] = bool(approved)
            rec["event"].set()
        return True

    # ------------------------------------------------------------ 状态
    def public_state(self):
        cfg = self.cfg
        label, model = apiswitch.current_label(cfg)
        try:
            budget_snap = budget.snapshot(cfg)
        except Exception:
            budget_snap = {}
        return {
            "provider_label": label,
            "provider": cfg.get("provider", ""),
            "model": model,
            "has_key": bool(cfg.get("api_key")),
            "ready": config.is_ready(cfg),
            "language": cfg.get("language", "zh"),
            "permission_mode": cfg.get("permission_mode", "approve"),
            "think_level": cfg.get("think_level", "off"),
            "activity_collection_enabled":
                privacy.collection_enabled(cfg),
            "candidates": len(candidates.list_all()),
            "voice_state": self.voice_state,
            "hotkey": cfg.get("hotkey", "Ctrl+Alt+C"),
            "voice_hotkey": cfg.get("voice_hotkey", "Ctrl+Alt+Space"),
            "budget": budget_snap,
            "retention_text": privacy.RETENTION_TEXT,
        }

    def history(self):
        try:
            return session.current_messages()
        except Exception:
            return []

    # ------------------------------------------------------------ 聊天
    def start_chat(self, text, voice_mode=False):
        text = str(text or "").strip()[:MAX_TEXT]
        if not text:
            raise ValueError("empty text")
        job_id = uuid.uuid4().hex[:12]
        with self._lock:
            self._jobs[job_id] = {"status": "running", "answer": "",
                                  "error": ""}
        t = threading.Thread(target=self._run_chat,
                             args=(job_id, text, voice_mode),
                             daemon=True)
        t.start()
        return job_id

    def _run_chat(self, job_id, text, voice_mode):
        lease = rust_gate.scheduler_acquire()
        if lease is None:
            msg = "任务排队超时（Rust 调度槽忙），稍后再试。"
            with self._lock:
                self._jobs[job_id].update(status="error", error=msg)
            self.emit("chat_error", job=job_id, error=msg)
            return ""
        try:
            return self._run_chat_inner(job_id, text, voice_mode)
        finally:
            rust_gate.scheduler_release(lease)

    def _run_chat_inner(self, job_id, text, voice_mode):
        def on_status(s):
            self.emit("status", job=job_id, text=str(s)[:300])
        try:
            brain = self._get_brain()
            answer = brain.ask(text, on_status=on_status,
                               voice_mode=voice_mode)
            with self._lock:
                self._jobs[job_id].update(status="done",
                                          answer=answer or "")
            self.emit("chat_done", job=job_id)
            return answer or ""
        except Exception as e:  # 模型/网络错误转人话，不抛原始堆栈给前端
            msg = str(e)[:500] or "模型调用失败"
            with self._lock:
                self._jobs[job_id].update(status="error", error=msg)
            self.emit("chat_error", job=job_id, error=msg)
            return ""

    def job(self, job_id):
        with self._lock:
            rec = self._jobs.get(job_id)
            return dict(rec) if rec else None

    # ------------------------------------------------------------ 设置
    def update_settings(self, patch):
        if not isinstance(patch, dict):
            raise ValueError("settings must be an object")
        changed = {}
        for key, allowed in SETTING_RULES.items():
            if key in patch:
                if patch[key] not in allowed:
                    raise ValueError("invalid value for %s" % key)
                changed[key] = patch[key]
        if "model" in patch:
            model = str(patch["model"] or "").strip()[:200]
            if model:
                changed["model"] = model
        if not changed:
            return self.public_state()
        self.cfg.update(changed)
        self._save_cfg(self.cfg)
        if "activity_collection_enabled" in changed:
            privacy.set_collection_enabled(
                changed["activity_collection_enabled"])
        self._reload_cfg()
        self.emit("settings", changed=sorted(changed))
        return self.public_state()

    def switch_api_key(self, key, provider_id=None):
        """粘贴 key 换服务商：识别→验证→才保存，失败不动配置。"""
        key = str(key or "").strip()
        if not key:
            raise ValueError("empty key")
        detected, options = apiswitch.detect(key)
        pid = provider_id or detected
        if not pid:
            return {"ok": False, "need_provider": True,
                    "options": options}
        if pid not in apiswitch.PROVIDERS:
            raise ValueError("unknown provider")
        ok, model, err = apiswitch.verify(pid, key)
        if not ok:
            return {"ok": False, "error": err}
        apiswitch.apply(pid, key, model)
        self.cfg = config.load()
        self._reload_cfg()
        self.emit("settings", changed=["api_key"])
        return {"ok": True, "state": self.public_state()}

    # ------------------------------------------------------------ 语音
    def voice_start(self, source="unknown"):
        _voice_log("voice_start requested source=%s state=%s"
                   % (_voice_source(source), self.voice_state))
        if self._voice is not None and self.voice_state != "off":
            return self.public_state()
        # 设置/换 key 已迁 Rust 写配置：语音启动前重读，避免旧配置
        try:
            self.cfg = config.load()
            self._reload_cfg()
        except Exception:
            pass
        engine = self._voice_factory(self._on_utterance,
                                     self._on_voice_state,
                                     self._on_voice_error)
        self._voice = engine
        engine.start()
        return self.public_state()

    def voice_stop(self, source="unknown"):
        _voice_log("voice_stop requested source=%s state=%s"
                   % (_voice_source(source), self.voice_state))
        if self._voice is not None:
            try:
                self._voice.stop()
            except Exception:
                pass
            self._voice = None
        self._on_voice_state("off")
        return self.public_state()

    # ------------------------------------------------------------ Rust 脑子桥
    def _brain_request(self, method, path, body=None, timeout=30):
        req = urllib.request.Request(
            self._brain_url + path, method=method,
            data=(json.dumps(body, ensure_ascii=False).encode("utf-8")
                  if body is not None else None),
            headers={"Content-Type": "application/json",
                     "X-Core-Token": self._brain_token})
        opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8") or "{}")

    def _forward_voice_event(self, type_, **fields):
        if not self._brain_url:
            return
        def send():
            try:
                self._brain_request(
                    "POST", "/internal/voice/event",
                    dict({"type": type_}, **fields), timeout=5)
            except Exception:
                pass
        threading.Thread(target=send, daemon=True).start()

    def _ask_rust_brain(self, text):
        """语音问答委托 Rust 脑子：建 job 后轮询到完成。"""
        created = self._brain_request(
            "POST", "/chat", {"text": text, "voice_mode": True}, timeout=15)
        job_id = created.get("job")
        deadline = time.time() + 1500
        while time.time() < deadline:
            rec = self._brain_request(
                "GET", "/job?id=" + str(job_id), timeout=15)
            if rec.get("status") == "done":
                return rec.get("answer") or ""
            if rec.get("status") == "error":
                raise RuntimeError(rec.get("error") or "模型调用失败")
            time.sleep(0.2)
        raise RuntimeError("语音问答超时")

    def computer_look(self, question):
        """看屏幕桥（接管阶段前保留 Python 实现）：重读配置后执行。"""
        try:
            self.cfg = config.load()
        except Exception:
            pass
        import computer
        return computer.look_at_screen(question, self.cfg, self._approve)

    def computer_takeover(self, task):
        try:
            self.cfg = config.load()
        except Exception:
            pass
        import computer
        return computer.take_over(task, self.cfg, self._approve)

    def _on_voice_state(self, state):
        self.voice_state = state
        self.emit("voice_state", state=state)
        self._forward_voice_event("voice_state", state=state)

    def _on_voice_error(self, msg):
        self.emit("voice_error", error=str(msg)[:300])
        self._forward_voice_event("voice_error", error=str(msg)[:300])

    def _on_utterance(self, text):
        """一句话转写完成：走语音模式问答，答案回读。

        设了 CORE_BRAIN_URL 时委托 Rust 脑子（单一脑子，不双跑）；
        未设时走旧 Python 脑子（回滚路径）。
        """
        text = str(text or "").strip()
        if not text:
            return
        self.emit("voice_utterance", text=text[:500])
        self._forward_voice_event("voice_utterance", text=text[:500])

        def work():
            try:
                if self._brain_url:
                    answer = self._ask_rust_brain(text)
                else:
                    job_id = uuid.uuid4().hex[:12]
                    with self._lock:
                        self._jobs[job_id] = {"status": "running",
                                              "answer": "", "error": ""}
                    answer = self._run_chat(job_id, text, voice_mode=True)
            except Exception as e:
                self._on_voice_error(str(e))
                return
            if answer and self._voice is not None:
                try:
                    self._voice.speak(answer)
                except Exception as e:
                    self._on_voice_error(str(e))
        threading.Thread(target=work, daemon=True).start()

    # ------------------------------------------------------------ 候选/隐私
    def list_candidates(self):
        return candidates.list_all()

    def decide_candidate(self, cid, confirm):
        if confirm:
            ok, msg = candidates.confirm(cid)
        else:
            ok, msg = candidates.discard(cid)
        return {"ok": ok, "message": msg,
                "candidates": len(candidates.list_all())}

    def delete_activity(self):
        removed = privacy.delete_recent_activity()
        return {"ok": True, "removed": len(removed)}


def make_handler(service, token):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):   # 不刷日志，不记录请求内容
            pass

        def _send(self, code, obj):
            body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            # 前端在 Tauri webview（tauri://localhost）跨源调用本机服务；
            # 开发期 vite 在 localhost:5173，一并放行（令牌仍是准入门槛）
            origin = self.headers.get("Origin", "")
            if origin not in ("http://tauri.localhost",
                              "http://localhost:5173",
                              "http://127.0.0.1:5173"):
                origin = "http://tauri.localhost"
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Access-Control-Allow-Headers",
                             "Content-Type, X-Core-Token")
            self.send_header("Access-Control-Allow-Methods",
                             "GET, POST, OPTIONS")
            self.end_headers()
            self.wfile.write(body)

        def do_OPTIONS(self):
            self._send(204, {})

        def _authorized(self):
            given = self.headers.get("X-Core-Token", "")
            return secrets.compare_digest(given, token)

        def _body(self):
            length = int(self.headers.get("Content-Length") or 0)
            if length > MAX_BODY:
                raise ValueError("body too large")
            raw = self.rfile.read(length) if length else b"{}"
            return json.loads(raw.decode("utf-8") or "{}")

        def do_GET(self):
            if not self._authorized():
                return self._send(401, {"error": "unauthorized"})
            parsed = urlparse(self.path)
            qs = parse_qs(parsed.query)
            try:
                if parsed.path == "/health":
                    return self._send(200, {"ok": True})
                if parsed.path == "/state":
                    return self._send(200, service.public_state())
                if parsed.path == "/history":
                    return self._send(200,
                                      {"messages": service.history()})
                if parsed.path == "/events":
                    since = int((qs.get("since") or ["0"])[0])
                    events, seq = service.events_since(since)
                    return self._send(200, {"events": events, "seq": seq})
                if parsed.path == "/job":
                    rec = service.job((qs.get("id") or [""])[0])
                    if rec is None:
                        return self._send(404, {"error": "no such job"})
                    return self._send(200, rec)
                if parsed.path == "/candidates":
                    return self._send(
                        200, {"candidates": service.list_candidates()})
                return self._send(404, {"error": "not found"})
            except Exception as e:
                return self._send(500, {"error": str(e)[:300]})

        def do_POST(self):
            if not self._authorized():
                return self._send(401, {"error": "unauthorized"})
            path = urlparse(self.path).path
            try:
                body = self._body()
                if path == "/chat":
                    job_id = service.start_chat(body.get("text", ""))
                    return self._send(200, {"job": job_id})
                if path == "/approve":
                    ok = service.decide_approval(
                        str(body.get("id", "")),
                        bool(body.get("approved")))
                    return self._send(200 if ok else 404, {"ok": ok})
                if path == "/settings":
                    return self._send(200,
                                      service.update_settings(body))
                if path == "/api-key":
                    return self._send(200, service.switch_api_key(
                        body.get("key", ""), body.get("provider")))
                if path == "/candidates/decide":
                    return self._send(200, service.decide_candidate(
                        str(body.get("id", "")),
                        bool(body.get("confirm"))))
                if path == "/activity/delete":
                    return self._send(200, service.delete_activity())
                if path == "/internal/computer/look":
                    try:
                        result = service.computer_look(
                            str(body.get("question") or ""))
                    except Exception as e:
                        result = "看屏幕失败: %s: %s" % (type(e).__name__, e)
                    return self._send(200, {"result": str(result)})
                if path == "/internal/computer/takeover":
                    try:
                        result = service.computer_takeover(
                            str(body.get("task") or ""))
                    except Exception as e:
                        result = "接管失败: %s: %s" % (type(e).__name__, e)
                    return self._send(200, {"result": str(result)})
                if path == "/voice/start":
                    return self._send(200, service.voice_start(body.get("source", "api")))
                if path == "/voice/stop":
                    return self._send(200, service.voice_stop(body.get("source", "api")))
                return self._send(404, {"error": "not found"})
            except ValueError as e:
                return self._send(400, {"error": str(e)[:300]})
            except Exception as e:
                return self._send(500, {"error": str(e)[:300]})

    return Handler


def serve(port=0, token=None, service=None):
    token = token or os.environ.get("CORE_SERVICE_TOKEN") \
        or secrets.token_urlsafe(32)
    service = service or CoreService()
    httpd = ThreadingHTTPServer(("127.0.0.1", port),
                                make_handler(service, token))
    return httpd, token


def _heartbeat_loop():
    """写服务心跳文件，Rust 看门狗据此判假死（2 秒一写）。"""
    path = os.path.join(config.AGENT_DIR, "service_heartbeat.json")
    while True:
        try:
            os.makedirs(config.AGENT_DIR, exist_ok=True)
            tmp = path + ".tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump({"pid": os.getpid(), "ts": time.time()}, f)
            os.replace(tmp, path)
        except Exception:
            pass
        time.sleep(2)


# ------------------------------------------------------------ 活动采集托管
HOOK_SCRIPT = os.path.join(os.path.dirname(HERE), "perception", "focus_hook.py")
HOOK_HEARTBEAT = os.path.join(config.PERCEPTION_DIR, "hook.heartbeat")
HOOK_LOG = os.path.join(config.PERCEPTION_DIR, "hook_supervisor.log")


def _hook_log(msg):
    try:
        os.makedirs(config.PERCEPTION_DIR, exist_ok=True)
        with open(HOOK_LOG, "a", encoding="utf-8") as f:
            f.write("%s  %s\n" % (datetime.datetime.now().strftime(
                "%Y-%m-%d %H:%M:%S"), msg))
    except Exception:
        pass


def _hook_heartbeat_age(now=None):
    try:
        with open(HOOK_HEARTBEAT, "r", encoding="utf-8") as f:
            ts = float(f.read().strip())
    except Exception:
        return None
    return (now or time.time()) - ts


def _spawn_focus_hook(keep_days=7):
    """拉起 focus_hook 子进程（Windows）；钩子自带单实例互斥与暂停检查。"""
    if not os.path.isfile(HOOK_SCRIPT):
        _hook_log("找不到钩子脚本: %s" % HOOK_SCRIPT)
        return None
    base = os.path.dirname(sys.executable)
    cand = os.path.join(base, "pythonw.exe")
    exe = cand if os.path.isfile(cand) else sys.executable
    err_path = os.path.join(config.PERCEPTION_DIR, "hook_stderr.log")
    flags_list = [0]
    if os.name == "nt":
        flags_list = [0x00000200 | 0x00000008 | 0x01000000,  # breakaway
                      0x00000200 | 0x00000008, 0]
    last = ""
    for flags in flags_list:
        try:
            errf = open(err_path, "a", encoding="utf-8")
            proc = subprocess.Popen(
                [exe, HOOK_SCRIPT, "--keep-days", str(keep_days)],
                cwd=os.path.dirname(HOOK_SCRIPT),
                stdin=subprocess.DEVNULL, stdout=errf,
                stderr=subprocess.STDOUT, creationflags=flags,
                close_fds=True)
            _hook_log("已启动焦点钩子 pid=%d" % proc.pid)
            return proc
        except Exception as e:
            last = "%s: %s" % (type(e).__name__, e)
    _hook_log("启动焦点钩子失败: %s" % last)
    return None


def _hook_supervisor_loop(cfg=None, spawn=None, interval=15.0,
                          heartbeat_max_age=60.0, iterations=None):
    """v2 桥托管活动采集：心跳过期就拉起 focus_hook。

    隐私开关保留：启动时按 cfg 同步暂停文件；钩子写入前每 2 秒
    检查 collection_paused，暂停即不记录。脱敏在 Rust 读取层。
    """
    cfg = cfg if cfg is not None else config.load()
    privacy.set_collection_enabled(
        cfg.get("activity_collection_enabled", True) is not False)
    keep_days = int(cfg.get("activity_retention_days",
                            cfg.get("keep_days", 7)))
    spawn = spawn or (lambda: _spawn_focus_hook(keep_days))
    proc = None
    n = 0
    while iterations is None or n < iterations:
        n += 1
        age = _hook_heartbeat_age()
        ours_dead = proc is not None and proc.poll() is not None
        if age is None or age > heartbeat_max_age or ours_dead:
            if ours_dead and age is not None and age <= heartbeat_max_age:
                proc = None  # 已有健康钩子接管，不重复拉
            else:
                proc = spawn()
        if iterations is not None and n >= iterations:
            break
        time.sleep(interval)
    return proc


def main():
    threading.Thread(target=_heartbeat_loop, daemon=True).start()
    if os.name == "nt" and not os.environ.get("CORE_DISABLE_HOOK"):
        threading.Thread(target=_hook_supervisor_loop, daemon=True,
                         name="hook-supervisor").start()
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=0)
    args = ap.parse_args()
    httpd, token = serve(port=args.port)
    ready = {"port": httpd.server_address[1]}
    if not os.environ.get("CORE_SERVICE_TOKEN"):
        ready["token"] = token     # 仅本机开发自启时打印
    print("CORE_SERVICE_READY " + json.dumps(ready), flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.server_close()


if __name__ == "__main__":
    main()
