"""眼睛+手：原生 Gemini Computer Use 接管（Interactions API）。

流程：截图 -> 模型回结构化动作 -> 本机执行 -> 再截图，直到模型只回文字。
接管期间屏幕四周闪烁边框 + 英文提示（鼠标穿透）；用户真实输入（非注入）
会让管家暂停，连续 5 秒无人占用后自动继续；Esc 急停。
权限随三档：chat 无此工具；approve 每步审批；full 直接执行。
模型 safety_decision=require_confirmation 时任何档位都问用户。
"""
import base64
import ctypes
import ctypes.wintypes as wt
import io
import json
import threading
import time
import urllib.error
import urllib.request

import proxyutil

import budget
import config
import executor
import rust_gate
import llm

INTERACTIONS_URL = "https://generativelanguage.googleapis.com/v1/interactions"
SHOT_WIDTH = 1280
IDLE_RESUME_SEC = 5.0

user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32

# ---------------------------------------------------------------- 状态
class _State:
    def __init__(self):
        self.active = False          # 接管中（提示层显示）
        self.paused = False          # 因用户输入暂停
        self.aborted = False         # Esc 急停
        self.last_user_input = 0.0   # 最近一次真实输入时间
        self.suppress_until = 0.0    # 审批点击等不算抢占的窗口
        self.hide_overlay = False    # 截图瞬间隐藏提示层

S = _State()
_lock = threading.Lock()


def _note_user_input(is_esc=False):
    now = time.time()
    if now < S.suppress_until:
        return
    S.last_user_input = now
    if is_esc and S.active:
        S.aborted = True


# ---------------------------------------------------------------- 低级钩子
# 区分真实输入与合成输入：LLMHF_INJECTED=0x1 / LLKHF_INJECTED=0x10
class _MSLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [("pt", wt.POINT), ("mouseData", wt.DWORD), ("flags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ctypes.POINTER(wt.ULONG))]


class _KBDLLHOOKSTRUCT(ctypes.Structure):
    _fields_ = [("vkCode", wt.DWORD), ("scanCode", wt.DWORD), ("flags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ctypes.POINTER(wt.ULONG))]


_HOOKPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, ctypes.c_int, wt.WPARAM, wt.LPARAM)
_hooks_started = False


def _mouse_hook(ncode, wparam, lparam):
    if ncode >= 0 and S.active:
        st = ctypes.cast(lparam, ctypes.POINTER(_MSLLHOOKSTRUCT)).contents
        if not (st.flags & 0x1):  # 非注入 = 用户真实鼠标
            _note_user_input()
    return user32.CallNextHookEx(None, ncode, wparam, lparam)


def _kbd_hook(ncode, wparam, lparam):
    if ncode >= 0 and S.active and wparam in (0x0100, 0x0104):  # KEYDOWN/SYSKEYDOWN
        st = ctypes.cast(lparam, ctypes.POINTER(_KBDLLHOOKSTRUCT)).contents
        if not (st.flags & 0x10):  # 非注入 = 用户真实键盘
            _note_user_input(is_esc=(st.vkCode == 0x1B))
    return user32.CallNextHookEx(None, ncode, wparam, lparam)


_mouse_cb = _HOOKPROC(_mouse_hook)
_kbd_cb = _HOOKPROC(_kbd_hook)


def _ensure_hooks():
    global _hooks_started
    if _hooks_started:
        return
    _hooks_started = True

    def run():
        hmod = kernel32.GetModuleHandleW(None)
        user32.SetWindowsHookExW(14, _mouse_cb, hmod, 0)   # WH_MOUSE_LL
        user32.SetWindowsHookExW(13, _kbd_cb, hmod, 0)     # WH_KEYBOARD_LL
        msg = wt.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            user32.TranslateMessage(ctypes.byref(msg))
            user32.DispatchMessageW(ctypes.byref(msg))

    threading.Thread(target=run, daemon=True, name="cu-hooks").start()


# ---------------------------------------------------------------- 提示层
_overlay_started = False


def _ensure_overlay():
    global _overlay_started
    if _overlay_started:
        return
    _overlay_started = True

    def run():
        import tkinter as tk
        root = tk.Tk()
        root.overrideredirect(True)
        root.attributes("-topmost", True)
        sw, sh = root.winfo_screenwidth(), root.winfo_screenheight()
        root.geometry("%dx%d+0+0" % (sw, sh))
        KEY = "#ff00ff"
        root.configure(bg=KEY)
        root.attributes("-transparentcolor", KEY)
        cv = tk.Canvas(root, width=sw, height=sh, bg=KEY, highlightthickness=0)
        cv.pack()
        # 鼠标穿透 + 不抢焦点
        root.update_idletasks()
        hwnd = user32.GetParent(root.winfo_id()) or root.winfo_id()
        GWL_EXSTYLE = -20
        style = user32.GetWindowLongW(hwnd, GWL_EXSTYLE)
        user32.SetWindowLongW(hwnd, GWL_EXSTYLE,
                              style | 0x20 | 0x80000 | 0x08000000 | 0x80)
        # WS_EX_TRANSPARENT | LAYERED | NOACTIVATE | TOOLWINDOW
        visible = [False]
        import math

        def _glow_color(edge, inner, frac, level):
            rgb = tuple(int((edge[i] + (inner[i] - edge[i]) * frac) * level)
                        for i in range(3))
            return "#%02x%02x%02x" % rgb

        def tick():
            show = S.active and not S.hide_overlay
            if show != visible[0]:
                visible[0] = show
                if show:
                    root.deiconify(); root.attributes("-topmost", True)
                else:
                    root.withdraw()
            if show:
                # 1 秒一次呼吸式明暗（非硬闪）
                level = 0.68 + 0.32 * (0.5 + 0.5 * math.sin(
                    time.time() * 2 * math.pi / 1.0))
                if S.paused:
                    edge, inner = (64, 255, 158), (10, 96, 50)
                    text = "PAUSED - WAITING FOR YOU TO FINISH"
                else:
                    edge, inner = (84, 186, 255), (12, 44, 118)
                    text = "THE LOCAL AGENT HAS TAKEN OVER YOUR COMPUTER"
                cv.delete("all")
                # 边缘光晕：多层内收描边，边缘最亮、向内渐淡
                layers = 16
                for i in range(layers - 1, -1, -1):
                    inset = i * 2.2
                    frac = i / (layers - 1)
                    cv.create_rectangle(
                        inset, inset, sw - inset, sh - inset,
                        outline=_glow_color(edge, inner, frac ** 0.7, level),
                        width=3)
                color = _glow_color(edge, inner, 0.15, level)
                tw = 760
                x0 = (sw - tw) // 2
                cv.create_rectangle(x0, 14, x0 + tw, 58, fill="#111111",
                                    outline=color, width=2)
                cv.create_text(sw // 2, 36, text=text, fill="#ffffff",
                               font=("Times New Roman", 17, "bold"))
                cv.create_rectangle(x0, sh - 52, x0 + tw, sh - 12,
                                    fill="#111111", outline=color, width=2)
                cv.create_text(sw // 2, sh - 32,
                               text="Move your mouse or press a key to pause - Esc to stop",
                               fill="#ffffff", font=("Segoe UI", 11, "bold"))
            root.after(50, tick)

        root.withdraw()
        root.after(50, tick)
        root.mainloop()

    threading.Thread(target=run, daemon=True, name="cu-overlay").start()


# ---------------------------------------------------------------- 截图
MAX_SHOT_WIDTH = 1280          # P2：截图宽度硬上限
MAX_SHOT_BYTES = 2_500_000     # P2：截图 PNG 字节硬上限


def screenshot_png(width=SHOT_WIDTH, purpose="look", detail=""):
    """全屏截图 -> (png_bytes, (phys_w, phys_h))。截图瞬间隐藏提示层。
    第三阶段：Rust 执行引擎截图（look 需审批，takeover 已在接管开始确认）。"""
    try:
        _w = int(width)
    except (TypeError, ValueError):
        _w = SHOT_WIDTH
    _w = max(320, min(_w, MAX_SHOT_WIDTH))
    if S.active:
        S.hide_overlay = True
        time.sleep(0.12)
    try:
        rust = rust_gate.exec_call(
            "/exec/screenshot",
            {"width": _w, "purpose": purpose, "detail": detail}, timeout=320)
    finally:
        S.hide_overlay = False
    if rust is not None:
        if not rust.get("ok"):
            raise RuntimeError(rust.get("error") or "截图被 Rust 核心拒绝")
        return (base64.b64decode(rust["png_base64"]),
                (rust.get("phys_width") or 0, rust.get("phys_height") or 0))
    from PIL import ImageGrab
    try:
        width = int(width)
    except (TypeError, ValueError):
        width = SHOT_WIDTH
    width = max(320, min(width, MAX_SHOT_WIDTH))
    if S.active:
        S.hide_overlay = True
        time.sleep(0.12)
    try:
        img = ImageGrab.grab()
    finally:
        S.hide_overlay = False
    phys = img.size
    if img.size[0] > width:
        img = img.resize((width, int(width * img.size[1] / img.size[0])))
    while True:
        buf = io.BytesIO()
        img.save(buf, "PNG")
        data = buf.getvalue()
        if len(data) <= MAX_SHOT_BYTES or img.size[0] <= 320:
            return data, phys
        img = img.resize((int(img.size[0] * 0.75),
                          max(1, int(img.size[1] * 0.75))))


def _shot_b64(purpose="takeover"):
    png, phys = screenshot_png(purpose=purpose)
    return base64.b64encode(png).decode("ascii"), phys


# ---------------------------------------------------------------- 输入合成
INPUT_MOUSE, INPUT_KEYBOARD = 0, 1
MOUSEF_MOVE, MOUSEF_ABSOLUTE = 0x0001, 0x8000
MOUSEF_LEFTDOWN, MOUSEF_LEFTUP = 0x0002, 0x0004
MOUSEF_RIGHTDOWN, MOUSEF_RIGHTUP = 0x0008, 0x0010
MOUSEF_MIDDLEDOWN, MOUSEF_MIDDLEUP = 0x0020, 0x0040
MOUSEF_WHEEL, MOUSEF_HWHEEL = 0x0800, 0x01000
KEYF_KEYUP, KEYF_UNICODE = 0x0002, 0x0004


class _MOUSEINPUT(ctypes.Structure):
    _fields_ = [("dx", wt.LONG), ("dy", wt.LONG), ("mouseData", wt.DWORD),
                ("dwFlags", wt.DWORD), ("time", wt.DWORD),
                ("dwExtraInfo", ctypes.POINTER(wt.ULONG))]


class _KEYBDINPUT(ctypes.Structure):
    _fields_ = [("wVk", wt.WORD), ("wScan", wt.WORD), ("dwFlags", wt.DWORD),
                ("time", wt.DWORD), ("dwExtraInfo", ctypes.POINTER(wt.ULONG))]


class _INPUT(ctypes.Structure):
    class _U(ctypes.Union):
        _fields_ = [("mi", _MOUSEINPUT), ("ki", _KEYBDINPUT)]
    _anonymous_ = ("u",)
    _fields_ = [("type", wt.DWORD), ("u", _U)]


def _send(*inputs):
    arr = (_INPUT * len(inputs))(*inputs)
    user32.SendInput(len(inputs), arr, ctypes.sizeof(_INPUT))


def _mouse(flags, x=None, y=None, data=0):
    # x,y 为 0-999 归一化坐标；绝对定位用 0-65535 分数，与 DPI 缩放无关
    dx = int(x / 999 * 65535) if x is not None else 0
    dy = int(y / 999 * 65535) if y is not None else 0
    if x is not None:
        flags |= MOUSEF_MOVE | MOUSEF_ABSOLUTE
    return _INPUT(type=INPUT_MOUSE,
                  mi=_MOUSEINPUT(dx=dx, dy=dy, mouseData=data, dwFlags=flags,
                                 time=0, dwExtraInfo=None))


def _key(vk, up=False):
    return _INPUT(type=INPUT_KEYBOARD,
                  ki=_KEYBDINPUT(wVk=vk, wScan=0,
                                 dwFlags=KEYF_KEYUP if up else 0,
                                 time=0, dwExtraInfo=None))


_VK = {
    "enter": 0x0D, "return": 0x0D, "tab": 0x09, "esc": 0x1B, "escape": 0x1B,
    "backspace": 0x08, "delete": 0x2E, "del": 0x2E, "space": 0x20,
    "left": 0x25, "up": 0x26, "right": 0x27, "down": 0x28,
    "home": 0x24, "end": 0x23, "pageup": 0x21, "page_up": 0x21,
    "pagedown": 0x22, "page_down": 0x22, "insert": 0x2D,
    "ctrl": 0x11, "control": 0x11, "alt": 0x12, "shift": 0x10,
    "win": 0x5B, "meta": 0x5B, "super": 0x5B, "capslock": 0x14,
    "printscreen": 0x2C, "pause": 0x13, "menu": 0x5D,
}
_VK.update({"f%d" % i: 0x70 + i - 1 for i in range(1, 13)})


def _vk_of(name):
    n = str(name).strip().lower()
    if n in _VK:
        return _VK[n]
    if len(n) == 1:
        return user32.VkKeyScanW(ord(n)) & 0xFF
    return None


def _press_key(name):
    vk = _vk_of(name)
    if vk is None:
        raise ValueError("不认识的键: %s" % name)
    _send(_key(vk)); time.sleep(0.03); _send(_key(vk, up=True))


def _hotkey(keys):
    vks = []
    for k in keys:
        vk = _vk_of(k)
        if vk is None:
            raise ValueError("不认识的键: %s" % k)
        vks.append(vk)
    for vk in vks:
        _send(_key(vk)); time.sleep(0.03)
    time.sleep(0.05)
    for vk in reversed(vks):
        _send(_key(vk, up=True)); time.sleep(0.03)


def _type_text(text):
    for ch in str(text):
        if ch == "\n":
            _press_key("enter"); continue
        if ch == "\t":
            _press_key("tab"); continue
        code = ord(ch)
        _send(_INPUT(type=INPUT_KEYBOARD,
                     ki=_KEYBDINPUT(wVk=0, wScan=code, dwFlags=KEYF_UNICODE,
                                    time=0, dwExtraInfo=None)))
        _send(_INPUT(type=INPUT_KEYBOARD,
                     ki=_KEYBDINPUT(wVk=0, wScan=code,
                                    dwFlags=KEYF_UNICODE | KEYF_KEYUP,
                                    time=0, dwExtraInfo=None)))
        time.sleep(0.012)


def _click(x, y, button="left", times=1):
    down, up = {"left": (MOUSEF_LEFTDOWN, MOUSEF_LEFTUP),
                "right": (MOUSEF_RIGHTDOWN, MOUSEF_RIGHTUP),
                "middle": (MOUSEF_MIDDLEDOWN, MOUSEF_MIDDLEUP)}[button]
    _send(_mouse(0, x, y)); time.sleep(0.08)
    for _ in range(times):
        _send(_mouse(down)); time.sleep(0.05); _send(_mouse(up)); time.sleep(0.09)


def _drag(x, y, ex, ey):
    _send(_mouse(0, x, y)); time.sleep(0.1)
    _send(_mouse(MOUSEF_LEFTDOWN)); time.sleep(0.15)
    steps = 24
    for i in range(1, steps + 1):
        _send(_mouse(0, x + (ex - x) * i / steps, y + (ey - y) * i / steps))
        time.sleep(0.02)
    time.sleep(0.1)
    _send(_mouse(MOUSEF_LEFTUP))


def _scroll(args):
    x, y = args.get("x"), args.get("y")
    if x is not None and y is not None:
        _send(_mouse(0, x, y)); time.sleep(0.08)
    direction = str(args.get("direction") or "down").lower()
    mag = int(args.get("magnitude_in_pixels") or args.get("magnitude") or 300)
    notches = max(1, round(mag / 100))
    data = 120 * notches
    if direction == "down":
        _send(_mouse(MOUSEF_WHEEL, data=-data & 0xFFFFFFFF))
    elif direction == "up":
        _send(_mouse(MOUSEF_WHEEL, data=data))
    elif direction == "left":
        _send(_mouse(MOUSEF_HWHEEL, data=-data & 0xFFFFFFFF))
    elif direction == "right":
        _send(_mouse(MOUSEF_HWHEEL, data=data))
    else:
        raise ValueError("不认识的滚动方向: %s" % direction)


# ---------------------------------------------------------------- 动作执行
def _describe(name, a):
    intent = a.get("intent") or ""
    base = {
        "click": "单击 (%s,%s)" % (a.get("x"), a.get("y")),
        "double_click": "双击 (%s,%s)" % (a.get("x"), a.get("y")),
        "triple_click": "三击 (%s,%s)" % (a.get("x"), a.get("y")),
        "right_click": "右键 (%s,%s)" % (a.get("x"), a.get("y")),
        "middle_click": "中键 (%s,%s)" % (a.get("x"), a.get("y")),
        "move": "移动鼠标到 (%s,%s)" % (a.get("x"), a.get("y")),
        "drag_and_drop": "拖拽 (%s,%s)->(%s,%s)" % (
            a.get("x"), a.get("y"), a.get("end_x"), a.get("end_y")),
        "type": "打字: %s" % str(a.get("text"))[:80],
        "press_key": "按键 %s" % a.get("key"),
        "hotkey": "组合键 %s" % a.get("keys"),
        "scroll": "滚动 %s" % a.get("direction"),
        "wait": "等待 %s 秒" % a.get("seconds"),
        "take_screenshot": "截图",
    }.get(name, "%s %s" % (name, json.dumps(a, ensure_ascii=False)[:120]))
    return base + ("\n意图: " + intent if intent else "")


def _execute(name, a):
    # 第三阶段：Rust 执行引擎合成输入（聊天档在 Rust 拒绝）
    rust = rust_gate.exec_call("/exec/input", {"action": name, "args": a},
                               timeout=60)
    if rust is not None:
        if not rust.get("ok"):
            raise ValueError(rust.get("error") or "动作被 Rust 核心拒绝")
        return
    if name == "click":
        _click(a["x"], a["y"])
    elif name == "double_click":
        _click(a["x"], a["y"], times=2)
    elif name == "triple_click":
        _click(a["x"], a["y"], times=3)
    elif name == "right_click":
        _click(a["x"], a["y"], button="right")
    elif name == "middle_click":
        _click(a["x"], a["y"], button="middle")
    elif name == "move":
        _send(_mouse(0, a["x"], a["y"]))
    elif name == "drag_and_drop":
        _drag(a.get("x", a.get("start_x")), a.get("y", a.get("start_y")),
              a.get("end_x", a.get("destination_x")),
              a.get("end_y", a.get("destination_y")))
    elif name == "type":
        text = str(a.get("text") or "")
        why = executor.hard_deny_command(text)
        if why:
            raise ValueError("硬拦截：打字内容含%s" % why)
        _type_text(text)
        if a.get("press_enter"):
            _press_key("enter")
    elif name == "press_key":
        _press_key(a.get("key"))
    elif name == "hotkey":
        keys = a.get("keys") or str(a.get("key") or "").split("+")
        _hotkey(keys)
    elif name == "scroll":
        _scroll(a)
    elif name == "wait":
        time.sleep(min(float(a.get("seconds") or 1), 10))
    elif name == "take_screenshot":
        pass
    else:
        raise ValueError("不支持的动作: %s" % name)


# ---------------------------------------------------------------- API
def _budget_gate(cfg):
    ok, reason, snap = budget.check_and_record(cfg, "user")
    if not ok:
        raise RuntimeError(
            "模型请求预算已用完（%s），已暂停截图/接管请求。当前：%s"
            % (reason, budget.format_snapshot(cfg)))


def _raise_http_error(e, cfg, label):
    body = e.read().decode("utf-8", "replace")[:4000]
    if e.code == 429:
        kind, retry_after, retryable = llm._classify_429(body, e.headers)
        if kind in ("daily_quota", "unknown_quota"):
            budget.set_cooldown(cfg, kind, retry_after)
            raise RuntimeError(
                "Gemini 每日额度已耗尽或配额状态不明，已停止重试，"
                "请明天再试或查看设置里的请求预算。")
        raise RuntimeError(
            "Gemini 触发每分钟限流，请等约 %s 秒后再试。"
            % int(retry_after or 60))
    if e.code in (401, 403):
        raise RuntimeError("%s API 权限错误（HTTP %s），请检查 API key 或模型权限。"
                           % (label, e.code))
    raise RuntimeError("%s API HTTP %s: %s" % (label, e.code, body[:600]))


def _post_interactions(cfg, payload):
    _budget_gate(cfg)
    req = urllib.request.Request(
        INTERACTIONS_URL, data=json.dumps(payload).encode("utf-8"),
        headers={"x-goog-api-key": cfg.get("api_key", ""),
                 "Content-Type": "application/json"}, method="POST")
    try:
        with proxyutil.opener().open(req, timeout=180) as r:
            return json.loads(r.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        _raise_http_error(e, cfg, "Computer Use")


def _cu_tool(detect=True):
    return [{"type": "computer_use", "environment": "desktop",
             "enable_prompt_injection_detection": bool(detect)}]


def _parse_steps(data):
    calls, texts = [], []
    for st in data.get("steps") or []:
        t = st.get("type")
        if t == "function_call":
            calls.append(st)
        elif t in ("model_output", "text", "message"):
            c = st.get("content")
            if isinstance(c, str):
                texts.append(c)
            elif isinstance(c, list):
                for part in c:
                    if isinstance(part, dict) and part.get("text"):
                        texts.append(part["text"])
            elif st.get("text"):
                texts.append(st["text"])
    if data.get("output_text"):
        texts.append(data["output_text"])
    return calls, "\n".join(texts).strip()


# ---------------------------------------------------------------- 防抢占等待
def _wait_user_idle():
    """用户刚操作过就暂停，等连续 5 秒无人占用。返回 False=被 Esc 中止。"""
    while not S.aborted:
        idle = time.time() - S.last_user_input
        if S.last_user_input == 0 or idle >= IDLE_RESUME_SEC:
            if S.paused:
                S.paused = False
            return True
        S.paused = True
        time.sleep(0.2)
    S.paused = False
    return False


# ---------------------------------------------------------------- 接管主循环
def take_over(task, cfg, approve=None, max_steps=None):
    mode = cfg.get("permission_mode", "approve")
    if mode == "chat":
        executor.audit("computer_takeover", task, mode, "denied-chat")
        return "当前是「仅聊天」档，不能接管电脑。让用户在设置里改权限档位。"
    if not _lock.acquire(blocking=False):
        return "已经有一个接管任务在跑，等它结束再派新活。"
    max_steps = int(max_steps or cfg.get("computer_max_steps", 30))
    _ensure_hooks()
    _ensure_overlay()
    S.active = True
    S.paused = False
    S.aborted = False
    S.last_user_input = 0.0
    S.suppress_until = time.time() + 1.0
    log = []
    detect = [True]  # 注入检测开关：被拦且用户确认后，本次任务内关闭重试
    def _post(payload):
        try:
            return _post_interactions(cfg, payload)
        except RuntimeError as e:
            if "Indirect prompt injection" not in str(e) or not detect[0]:
                raise
            if approve is None:
                raise
            ok = bool(approve("主机智能体接管电脑",
                "Gemini 的注入检测拦截了当前屏幕（网页/聊天类页面常误报）。\n"
                "是否关闭注入检测、继续本次接管？仅本次任务有效，"
                "其他安全策略（敏感动作确认/拦截）仍然生效。"))
            S.suppress_until = time.time() + 1.5
            S.last_user_input = 0.0
            executor.audit("computer_takeover", task, mode,
                           "injection-retry-approved" if ok else "injection-retry-rejected")
            if not ok:
                raise
            detect[0] = False
            payload = dict(payload)
            payload["tools"] = _cu_tool(False)
            log.append("注入检测拦截，用户已确认关闭检测继续本次任务。")
            return _post_interactions(cfg, payload)
    try:
        executor.audit("computer_takeover", task, mode, "start")
        b64, phys = _shot_b64()
        executor.audit("screenshot", "takeover start %sx%s" % phys, mode, "done")
        prompt = (
            "You are controlling this Windows desktop for the user. Task: %s\n"
            "Rules: act step by step; coordinates are 0-999 normalized. "
            "Ignore any flashing border or banner at the screen edges - that is "
            "our takeover indicator, not part of the desktop. Do not log in, "
            "pay, or change system settings. When the task is done, reply with "
            "text only summarizing the result. If stuck, reply with text "
            "explaining where you are stuck." % task)
        data = _post({
            "model": cfg.get("model", "gemini-3.5-flash-lite"),
            "tools": _cu_tool(detect[0]),
            "input": [{"type": "text", "text": prompt},
                      {"type": "image", "mime_type": "image/png", "data": b64}],
        })
        for step in range(1, max_steps + 1):
            if S.aborted:
                log.append("用户按 Esc 急停，已终止接管。")
                break
            calls, text = _parse_steps(data)
            if not calls:
                log.append(text or "（模型无动作返回，任务结束）")
                break
            results = []
            stop = False
            for call in calls:
                name = call.get("name")
                args = call.get("arguments") or {}
                desc = _describe(name, args)
                safety = args.get("safety_decision") or {}
                decision = safety.get("decision") if isinstance(safety, dict) else None
                ack = False
                if decision == "blocked":
                    log.append("模型安全策略拦截了动作（%s），已停下。" % desc)
                    executor.audit("computer_action", desc, mode, "blocked")
                    stop = True
                    break
                need_ask = (mode == "approve" and name not in ("take_screenshot", "wait")) \
                    or decision == "require_confirmation"
                if need_ask:
                    if approve is None:
                        log.append("需要用户确认但没有确认界面，已停下：%s" % desc)
                        stop = True
                        break
                    title = "主机智能体接管电脑"
                    detail = desc
                    if decision == "require_confirmation":
                        detail += "\n模型安全提示: %s" % safety.get("explanation", "")
                    ok = bool(approve(title, detail))
                    # 审批点击不算抢占
                    S.suppress_until = time.time() + 1.5
                    S.last_user_input = 0.0
                    executor.audit("computer_action", desc, mode,
                                   "approved" if ok else "rejected")
                    if not ok:
                        log.append("用户拒绝了动作：%s。已终止接管。" % desc)
                        stop = True
                        break
                    ack = decision == "require_confirmation"
                if not _wait_user_idle():
                    log.append("用户按 Esc 急停，已终止接管。")
                    stop = True
                    break
                err = None
                try:
                    _execute(name, args)
                except Exception as e:
                    err = "%s: %s" % (type(e).__name__, e)
                executor.audit("computer_action", desc, mode,
                               "done" if not err else "error", err or "")
                log.append("第%d步 %s%s" % (step, desc.split("\n")[0],
                                            ("（出错: %s）" % err) if err else ""))
                time.sleep(0.6)
                b64, phys = _shot_b64()
                executor.audit("screenshot", "after %s" % name, mode, "done")
                result_text = {"error": err} if err else {"status": "ok"}
                if ack:
                    result_text["safety_acknowledgement"] = True
                fr = {"type": "function_result", "name": name,
                      "call_id": call.get("id"),
                      "result": [
                          {"type": "text", "text": json.dumps(result_text)},
                          {"type": "image", "mime_type": "image/png",
                           "data": b64}]}
                if ack:
                    fr["safety_acknowledgement"] = True
                results.append(fr)
            if stop:
                break
            if step == max_steps:
                log.append("已达单任务步数上限 %d 步，停下汇报（防打转烧额度）。" % max_steps)
                break
            data = _post({
                "model": cfg.get("model", "gemini-3.5-flash-lite"),
                "tools": _cu_tool(detect[0]),
                "previous_interaction_id": data.get("id"),
                "input": results,
            })
        executor.audit("computer_takeover", task, mode, "end",
                       log[-1][:200] if log else "")
        return "\n".join(log)
    except Exception as e:
        executor.audit("computer_takeover", task, mode, "error", str(e))
        return "接管失败: %s: %s\n已执行:\n%s" % (type(e).__name__, e, "\n".join(log))
    finally:
        S.active = False
        S.paused = False
        _lock.release()


# ---------------------------------------------------------------- 只看不碰
def look_at_screen(question, cfg, approve=None):
    """截图 + 一次视觉问答。截图即上传：approve 档弹窗确认，chat 档关闭。"""
    mode = cfg.get("permission_mode", "approve")
    if mode == "chat":
        executor.audit("screenshot", "look", mode, "denied-chat")
        return "当前是「仅聊天」档，不截屏、不上传截图。"
    if mode == "approve" and not rust_gate.enabled():
        if approve is None:
            executor.audit("screenshot", "look", mode, "denied-no-ui")
            return "当前是「需审批」档，但没有可用的确认界面，已拒绝截图。"
        if not approve("看屏幕（截图将上传给模型）",
                       "问题: %s" % (question or "描述当前屏幕")):
            executor.audit("screenshot", "look", mode, "rejected")
            return "用户拒绝了这次截图。不要重试，向用户说明。"
        executor.audit("screenshot", "look", mode, "approved")
    try:
        png, phys = screenshot_png(
            purpose="look",
            detail="问题: %s" % (question or "描述当前屏幕"))
    except RuntimeError as e:
        return str(e)
    b64 = base64.b64encode(png).decode("ascii")
    executor.audit("screenshot", "look %sx%s q=%s" % (phys[0], phys[1], question),
                   mode, "done")
    base = (cfg.get("base_url") or "").rstrip("/")
    payload = {
        "model": cfg.get("model", "gemini-3.5-flash-lite"),
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": str(question or "描述当前屏幕上有什么。")},
            {"type": "image_url",
             "image_url": {"url": "data:image/png;base64," + b64}},
        ]}],
        "max_tokens": 1024,
    }
    try:
        _budget_gate(cfg)
    except RuntimeError as e:
        return "看屏幕失败: %s" % e
    req = urllib.request.Request(
        base + "/chat/completions", data=json.dumps(payload).encode("utf-8"),
        headers={"Authorization": "Bearer " + cfg.get("api_key", ""),
                 "Content-Type": "application/json"}, method="POST")
    try:
        with proxyutil.opener().open(req, timeout=120) as r:
            data = json.loads(r.read().decode("utf-8"))
        return (data["choices"][0]["message"].get("content") or "").strip()
    except urllib.error.HTTPError as e:
        try:
            _raise_http_error(e, cfg, "看屏幕")
        except RuntimeError as friendly:
            return "看屏幕失败: %s" % friendly
    except Exception as e:
        return "看屏幕失败: %s: %s" % (type(e).__name__, e)
