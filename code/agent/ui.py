# -*- coding: utf-8 -*-
"""管家悬浮窗界面（v3：去功能卡 + 全身形象 + 头顶独立对话框）。

布局自上而下：
  标题栏   星标 + "主机智能体" + 在线状态点 + 齿轮 / 最小化 / 关闭
  对话框区 模型输出 / 问候，固定紧凑高度，长文可滚动
  动效区   四态灵魂核心：待机 / 聆听 / 思考 / 回复
  输入框   占位文字 + 发送按钮

v3 相对 v2 的改动（按用户要求）：
  * 去掉"系统助手 / 文件管理 / 全局搜索 / 更多功能"一排功能卡。
  * 形象换成裁剪前的整张原图（全身方形），窗口随之加高。
  * 回答不再叠在人物身上，而是放在头顶上方的独立对话框区。
"""
import ctypes
import datetime
import json
import math
import os
import queue
import threading
import time

import tkinter as tk
from tkinter import font as tkfont

import voice
import voicemode
import config
import session
import soulhost
import apiswitch
import watchdog
import candidates
import budget
import privacy
import i18n

HERE = os.path.dirname(os.path.abspath(__file__))
ASSET_DIR = os.path.join(HERE, "assets")


def _enable_acrylic(win):
    """Windows acrylic 毛玻璃：让窗口背景实时模糊其后桌面内容（iOS 风）。"""
    try:
        import ctypes
        hwnd = ctypes.windll.user32.GetParent(win.winfo_id())

        class ACCENT_POLICY(ctypes.Structure):
            _fields_ = [("AccentState", ctypes.c_int),
                        ("AccentFlags", ctypes.c_int),
                        ("GradientColor", ctypes.c_uint),
                        ("AnimationId", ctypes.c_int)]

        class WINCOMPATTRDATA(ctypes.Structure):
            _fields_ = [("Attribute", ctypes.c_int),
                        ("Data", ctypes.POINTER(ACCENT_POLICY)),
                        ("SizeOfData", ctypes.c_size_t)]

        # 4 = ACCENT_ENABLE_ACRYLICBLURBEHIND; 深灰罩约 77%（仿 Win 开始菜单深色亚克力）
        # GradientColor 为 AABBGGRR：RGB(38,38,46) alpha 0xC4
        policy = ACCENT_POLICY(4, 0, 0xC42E2626, 0)
        data = WINCOMPATTRDATA(19, ctypes.pointer(policy), ctypes.sizeof(policy))
        ctypes.windll.user32.SetWindowCompositionAttribute(hwnd, ctypes.byref(data))
    except Exception:
        pass


_GLASS_TEXT_CACHE = {}


def _glass_text_img(text, size, fill, bold=False):
    """把文字渲染成二值 alpha 图，叠在真毛玻璃上不留品红抗锯齿晕。"""
    key = (text, size, fill, bold, S)
    if key in _GLASS_TEXT_CACHE:
        return _GLASS_TEXT_CACHE[key]
    from PIL import Image, ImageDraw, ImageFont, ImageTk
    big = px(size) * 2
    path = r"C:\Windows\Fonts\msyhbd.ttc" if bold else r"C:\Windows\Fonts\msyh.ttc"
    try:
        f = ImageFont.truetype(path, big)
    except Exception:
        f = ImageFont.load_default()
    probe = ImageDraw.Draw(Image.new("RGBA", (4, 4)))
    bb = probe.textbbox((0, 0), text, font=f)
    w, h = bb[2] - bb[0] + 4, bb[3] - bb[1] + 4
    im = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    ImageDraw.Draw(im).text((2 - bb[0], 2 - bb[1]), text, font=f, fill=fill)
    im = im.resize((max(1, w // 2), max(1, h // 2)), Image.LANCZOS)
    r, g, b, a = im.split()
    a = a.point(lambda v: 255 if v > 127 else 0)
    ph = ImageTk.PhotoImage(Image.merge("RGBA", (r, g, b, a)))
    _GLASS_TEXT_CACHE[key] = ph
    return ph


def _glass_text(cv, x, y, text, size, fill, bold=False, anchor="w"):
    return cv.create_image(px(x), px(y), image=_glass_text_img(text, size, fill, bold),
                           anchor=anchor)


def _round_corners(win):
    """四角圆弧：用圆角矩形区域裁剪窗口（含 acrylic 模糊）。"""
    try:
        import ctypes
        win.update_idletasks()
        hwnd = ctypes.windll.user32.GetParent(win.winfo_id())
        w, h = win.winfo_width(), win.winfo_height()
        r = px(22)
        rgn = ctypes.windll.gdi32.CreateRoundRectRgn(0, 0, w + 1, h + 1, r * 2, r * 2)
        ctypes.windll.user32.SetWindowRgn(hwnd, rgn, True)
        # Win11 DWM 圆角偏好：让 acrylic 模糊也随 DWM 一起圆角
        try:
            pref = ctypes.c_int(2)  # DWMWCP_ROUND
            ctypes.windll.dwmapi.DwmSetWindowAttribute(
                hwnd, 33, ctypes.byref(pref), ctypes.sizeof(pref))
        except Exception:
            pass
    except Exception:
        pass



def _circle_corners(win):
    """Voice mode: clip window (incl. acrylic glass) to a full circle."""
    try:
        import ctypes
        win.update_idletasks()
        hwnd = ctypes.windll.user32.GetParent(win.winfo_id())
        w, h = win.winfo_width(), win.winfo_height()
        rgn = ctypes.windll.gdi32.CreateEllipticRgn(0, 0, w + 1, h + 1)
        ctypes.windll.user32.SetWindowRgn(hwnd, rgn, True)
        try:
            pref = ctypes.c_int(1)  # DWMWCP_DONOTROUND: region does the shape
            ctypes.windll.dwmapi.DwmSetWindowAttribute(
                hwnd, 33, ctypes.byref(pref), ctypes.sizeof(pref))
        except Exception:
            pass
    except Exception:
        pass


def _work_bounds(sw, sh):
    """可用屏幕边界：避开不自动隐藏的任务栏（下/右/左/上）。

    任务栏自动隐藏时不理会它；任务栏在上/左时对左下角面板按需避让。
    """
    left, right, top, bottom = 0, sw, 0, sh
    try:
        import ctypes

        class RECT(ctypes.Structure):
            _fields_ = [("left", ctypes.c_long), ("top", ctypes.c_long),
                        ("right", ctypes.c_long), ("bottom", ctypes.c_long)]

        class APPBARDATA(ctypes.Structure):
            _fields_ = [("cbSize", ctypes.c_uint), ("hWnd", ctypes.c_void_p),
                        ("uCallbackMessage", ctypes.c_uint),
                        ("uEdge", ctypes.c_uint), ("rc", RECT),
                        ("lParam", ctypes.c_void_p)]

        abd = APPBARDATA()
        abd.cbSize = ctypes.sizeof(APPBARDATA)
        state = ctypes.windll.shell32.SHAppBarMessage(4, ctypes.byref(abd))
        autohide = bool(state & 1)                      # ABS_AUTOHIDE
        if ctypes.windll.shell32.SHAppBarMessage(5, ctypes.byref(abd)):
            e, rc = abd.uEdge, abd.rc
            if not autohide:
                if e == 3:                              # ABE_BOTTOM
                    bottom = min(bottom, rc.top)
                elif e == 1:                            # ABE_TOP
                    top = max(top, rc.bottom)
                elif e == 2:                            # ABE_RIGHT
                    right = min(right, rc.left)
                elif e == 0:                            # ABE_LEFT
                    left = max(left, rc.right)
    except Exception:
        pass
    return left, right, top, bottom


def _dpi_aware():
    u = ctypes.windll.user32
    try:
        u.SetProcessDpiAwarenessContext.restype = ctypes.c_bool
        if u.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4)):
            return
    except Exception:
        pass
    try:
        if ctypes.windll.shcore.SetProcessDpiAwareness(2) == 0:
            return
    except Exception:
        pass
    try:
        u.SetProcessDPIAware()
    except Exception:
        pass


_dpi_aware()

W = 380
RADIUS = 18
MAGIC = "#2A2A33"  # 色键色：近深色亚克力深灰紫，白字抗锯齿边缘不泛彩晕（2026-12-14 深色版）
TOPBAR_BG = "#3C3C46"     # 2026-12-14 顶栏连体条灰底（实底保点击命中）
TOPBAR_HOVER = "#4C4C58"  # 顶栏按钮 hover
TOPBAR_SEP = "#555560"    # 顶栏按钮间细分隔线
HIT = "#2B2B34"  # 近色键一阶：肉眼无差但不被色键穿透，可交互表面用（2026-12-14 点击修复）

BODY = "#23232B"
HEADER = "#23232B"
CARD = "#2E2E38"
SOUL_BG = "#26262F"
ACCENT = "#5B9BFF"
ACCENT_DARK = "#3D7BE0"
LIGHT_BLUE = "#7FC4FF"      # 2026-12-14 发送按钮/十字星浅蓝
LIGHT_BLUE_DARK = "#5FA8E8" # 发送按钮 hover
LIGHT_BLUE_TINT = "#2E4258" # 发送按钮 hover 光晕
PURPLE = "#9D85FF"        # 2026-12-14 UI 优化强调色（顶/底栏、设置、历史）
PURPLE_DARK = "#8B6FF0"
PURPLE_TINT = "#3B3556"
PURPLE_LINE = "#4A4468"
SETTINGS_BG = "#23232B"
TEXT = "#F5F5F7"
SUB = "#B8BCC9"
LINE = "#3A3A46"
GREEN = "#34D399"
OUTLINE = "#8EA2C9"   # 思考泡描边（深navy，参考图风格）
PLACEHOLDER = "#8E93A3"
TILE = "#2E3350"

FONT = "Microsoft YaHei UI"

MODELS = {
    "deepseek": ["deepseek-chat", "deepseek-reasoner"],
    "openai": ["gpt-4o", "gpt-4o-mini", "gpt-4.1", "o3"],
    "anthropic": ["claude-sonnet-4-5", "claude-opus-4-1", "claude-haiku-4-5"],
    "compatible": ["gemini-3.5-flash-lite", "gemini-3.1-flash-lite"],
}
THINK_LABELS = [("关闭", "off"), ("低", "low"), ("中", "medium"), ("高", "high")]
# 思考强度按模型分档：Gemini 五档、DeepSeek 开/关、其余四档
THINK_TIERS = {
    "compatible": [("关闭", "off"), ("极低", "minimal"), ("低", "low"),
                   ("中", "medium"), ("高", "high")],
    "openai": THINK_LABELS,
    "anthropic": THINK_LABELS,
    "deepseek": [("关闭", "off"), ("开启", "on")],
}
PERMISSION_LABELS = [("完全权限（免审批）", "full"),
                     ("需审批（执行前确认）", "approve"),
                     ("仅聊天（不执行任务）", "chat")]

TITLE_H = 46
BUBBLE_TOP = TITLE_H + 10      # 对话框区上沿
BUBBLE_H = 144                 # 对话框区固定高度（大字号 + 滚轮看长文）
IMAGE_X = 16
IMAGE_W = W - 32               # 全身方形图显示宽度 = 348
IMAGE_TOP = BUBBLE_TOP + BUBBLE_H + 10
INPUT_H = 52

S = 1.0


def px(v):
    return int(round(v * S))


def fnt(size, bold=False):
    return (FONT, -px(size), "bold") if bold else (FONT, -px(size))


def _insert_markdown(t, text):
    """轻量 markdown 渲染：**粗体**/# 标题/列表/链接，星号不再原样露出。"""
    import re as _re
    lines = (text or "").split("\n")
    for li, line in enumerate(lines):
        if li:
            t.insert("end", "\n")
        head = _re.match(r"^\s*#{1,6}\s+(.*)$", line)
        if head:
            t.insert("end", _re.sub(r"\*\*|__|`", "", head.group(1)),
                     "md_head")
            continue
        line = _re.sub(r"^\s*[-*+]\s+", "• ", line)
        line = _re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", line)
        for part in _re.split(r"(\*\*[^*]+\*\*|__[^_]+__)", line):
            if not part:
                continue
            if (part.startswith("**") and part.endswith("**")) or \
               (part.startswith("__") and part.endswith("__")):
                t.insert("end", part[2:-2], "md_bold")
            else:
                t.insert("end", _re.sub(r"\*([^*]+)\*", r"\1", part).replace("`", ""))


def _line(cv, *coords, fill, width=1):
    return cv.create_line(*[px(v) for v in coords], fill=fill,
                          width=max(1, px(width)))


def _oval(cv, x1, y1, x2, y2, fill, outline="", width=1):
    return cv.create_oval(px(x1), px(y1), px(x2), px(y2), fill=fill,
                          outline=outline, width=max(1, px(width)))


def _poly(cv, coords, fill, outline=""):
    return cv.create_polygon(*[px(v) for v in coords], fill=fill, outline=outline)


def _text(cv, x, y, text, font, fill, anchor="center"):
    return cv.create_text(px(x), px(y), text=text, font=font, fill=fill,
                          anchor=anchor)


def _round_rect(cv, x1, y1, x2, y2, r, fill, outline=None, width=1):
    x1, y1, x2, y2, r = px(x1), px(y1), px(x2), px(y2), px(r)
    width = max(1, px(width))
    o = outline if outline else fill
    kw = dict(fill=fill, outline=o, width=width, style="pieslice")
    cv.create_arc(x1, y1, x1 + 2 * r, y1 + 2 * r, start=90, extent=90, **kw)
    cv.create_arc(x2 - 2 * r, y1, x2, y1 + 2 * r, start=0, extent=90, **kw)
    cv.create_arc(x2 - 2 * r, y2 - 2 * r, x2, y2, start=270, extent=90, **kw)
    cv.create_arc(x1, y2 - 2 * r, x1 + 2 * r, y2, start=180, extent=90, **kw)
    cv.create_rectangle(x1 + r, y1, x2 - r, y2, fill=fill, outline="")
    cv.create_rectangle(x1, y1 + r, x2, y2 - r, fill=fill, outline="")
    if outline:
        cv.create_rectangle(x1 + r, y1 + width, x2 - r, y2 - width,
                            fill=fill, outline="")
        cv.create_rectangle(x1 + width, y1 + r, x2 - width, y2 - r,
                            fill=fill, outline="")
        cv.create_line(x1 + r, y1, x2 - r, y1, fill=outline, width=width)
        cv.create_line(x1 + r, y2, x2 - r, y2, fill=outline, width=width)
        cv.create_line(x1, y1 + r, x1, y2 - r, fill=outline, width=width)
        cv.create_line(x2, y1 + r, x2, y2 - r, fill=outline, width=width)


def _rgb(color):
    color = color.lstrip("#")
    return tuple(int(color[i:i + 2], 16) for i in (0, 2, 4))


def _mix_color(a, b, t):
    """线性混合两个十六进制颜色，供 Tk 画布模拟渐变与淡出。"""
    t = max(0.0, min(1.0, float(t)))
    ca, cb = _rgb(a), _rgb(b)
    return "#%02X%02X%02X" % tuple(
        int(round(ca[i] + (cb[i] - ca[i]) * t)) for i in range(3))


def _greeting():
    h = datetime.datetime.now().hour
    if h < 6:
        return "夜深了～\n有什么我可以帮忙的吗？"
    if h < 12:
        return "早上好～\n有什么我可以帮忙的吗？"
    if h < 18:
        return "下午好～\n有什么我可以帮忙的吗？"
    return "晚上好～\n有什么我可以帮忙的吗？"


class _Widget:
    def __init__(self, parent, x, y, w, h, bg, draw, cmd=None):
        self.c = tk.Canvas(parent, width=px(w), height=px(h), bg=bg,
                           highlightthickness=0, bd=0)
        parent.create_window(px(x), px(y), window=self.c, anchor="nw")
        self._draw = draw
        self.redraw(False)
        self.c.bind("<Enter>", lambda e: self.redraw(True))
        self.c.bind("<Leave>", lambda e: self.redraw(False))
        if cmd is not None:
            self.c.bind("<Button-1>", lambda e: cmd())

    def redraw(self, hover):
        self.c.delete("all")
        self._draw(self.c, hover)


class SoulMotion:
    """管家四态灵魂核心：待机、聆听、思考、回复。

    视觉从用户提供的 Three.js 状态页移植到 Tk：
    球核负责色彩与呼吸，轨道环负责速度，声波/神经脉冲负责状态差异。
    """

    CONFIG = {
        "idle": {
            "label": "待机中", "badge": "STANDBY",
            "core_a": "#F7E8C5", "core_b": "#A9854E",
            "accent": "#C9A45A", "ink": "#8C6A2F",
            "ring_speed": 0.45, "pulse": 0.30, "wave": 0.18,
            "neural": 0.0, "particles": 14,
        },
        "listening": {
            "label": "聆听中", "badge": "LISTENING",
            "core_a": "#52E7D2", "core_b": "#087E99",
            "accent": "#19BCAE", "ink": "#087E75",
            "ring_speed": 1.15, "pulse": 1.0, "wave": 1.0,
            "neural": 0.0, "particles": 22,
        },
        "thinking": {
            "label": "思考中", "badge": "NEURAL THINKING",
            "core_a": "#CFA8FF", "core_b": "#4355C8",
            "accent": "#8B67E8", "ink": "#6650B3",
            "ring_speed": 2.10, "pulse": 0.45, "wave": 0.25,
            "neural": 1.0, "particles": 26,
        },
        "speaking": {
            "label": "回复中", "badge": "RESPONDING",
            "core_a": "#73DAFF", "core_b": "#1479C5",
            "accent": "#2E9FE4", "ink": "#176FA3",
            "ring_speed": 1.30, "pulse": 0.85, "wave": 0.90,
            "neural": 0.22, "particles": 24,
        },
    }

    def __init__(self, parent, x, y, w, h):
        self.ww, self.hh = px(w), px(h)
        self.c = tk.Canvas(parent, width=self.ww, height=self.hh,
                           bg=SOUL_BG, highlightthickness=0, bd=0)
        parent.create_window(px(x), px(y), window=self.c, anchor="nw",
                             width=self.ww, height=self.hh)
        self.state = "idle"
        self._frames = {}
        self._after = None
        self._started_at = time.monotonic()
        self._elapsed = 0.0
        self._stars = []
        self._particles = []
        for i in range(30):
            self._stars.append((
                (0.04 + (i * 0.137) % 0.92),
                (0.05 + (i * 0.193) % 0.90),
                px(0.55 + (i % 3) * 0.35),
                0.35 + (i % 5) * 0.12,
                i * 0.71))
        for i in range(30):
            self._particles.append((
                i * 2.399,
                0.52 + (i % 6) * 0.065,
                0.25 + (i % 4) * 0.12,
                px(1.0 + (i % 3) * 0.45),
                i * 0.63))
        self.draw(0.0)

    @property
    def _cfg(self):
        return self.CONFIG[self.state]

    def set_state(self, state):
        if state not in self.CONFIG or state == self.state:
            return
        self.state = state
        self.draw(self._elapsed)

    def start(self):
        if self._after is None:
            self._started_at = time.monotonic() - self._elapsed
            self._tick()

    def pause(self):
        if self._after is not None:
            try:
                self.c.after_cancel(self._after)
            except Exception:
                pass
            self._elapsed = time.monotonic() - self._started_at
            self._after = None

    def destroy(self):
        self.pause()
        try:
            self.c.destroy()
        except Exception:
            pass

    def _tick(self):
        self._after = None
        self._elapsed = time.monotonic() - self._started_at
        self.draw(self._elapsed)
        self._after = self.c.after(45, self._tick)

    def _ring_points(self, cx, cy, rx, ry, tilt, spin, samples=64):
        pts = []
        ct, st = math.cos(tilt), math.sin(tilt)
        for i in range(samples + 1):
            a = 2 * math.pi * i / samples + spin
            x, y = rx * math.cos(a), ry * math.sin(a)
            pts.extend((cx + x * ct - y * st, cy + x * st + y * ct))
        return pts

    def _square_points(self, cx, cy, size, angle):
        pts = []
        for dx, dy in ((-1, -1), (1, -1), (1, 1), (-1, 1)):
            pts.extend((cx + (dx * math.cos(angle) - dy * math.sin(angle)) * size,
                        cy + (dx * math.sin(angle) + dy * math.cos(angle)) * size))
        return pts

    def _orb_frames(self):
        if self.state in self._frames:
            return self._frames[self.state]
        cfg = self._cfg
        diameter = max(px(92), min(self.ww - px(48),
                                   self.hh - px(104), px(232)))
        master = self._render_orb(diameter, cfg["core_a"],
                                  cfg["core_b"], cfg["accent"])
        frames = []
        from PIL import ImageTk
        for i in range(8):
            phase = 2 * math.pi * i / 8.0
            sx = 1.0 + 0.018 * math.sin(phase)
            sy = 1.0 + 0.025 * math.cos(phase * 0.75)
            nw = max(2, int(round(diameter * sx)))
            nh = max(2, int(round(diameter * sy)))
            ph = ImageTk.PhotoImage(master.resize((nw, nh)))
            frames.append((ph, nw, nh))
        self._frames[self.state] = (frames, diameter)
        return self._frames[self.state]

    @staticmethod
    def _render_orb(diameter, color_a, color_b, accent):
        from PIL import Image, ImageDraw, ImageFilter
        size = max(80, int(diameter))
        im = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        cx = cy = size / 2.0
        radius = size * 0.33

        glow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        gd = ImageDraw.Draw(glow)
        ac = _rgb(accent)
        for frac in (1.55, 1.36, 1.18):
            rr = radius * frac
            gd.ellipse((cx - rr, cy - rr, cx + rr, cy + rr),
                       fill=(ac[0], ac[1], ac[2], 26))
        glow = glow.filter(ImageFilter.GaussianBlur(max(2, size // 38)))
        im.alpha_composite(glow)

        draw = ImageDraw.Draw(im)
        ca = _rgb(color_a)
        cb = _rgb(color_b)
        for step in range(56, -1, -1):
            t = step / 56.0
            rr = radius * (0.45 + 0.55 * t)
            col = tuple(int(ca[i] + (cb[i] - ca[i]) * (t ** 0.82))
                        for i in range(3))
            draw.ellipse((cx - rr, cy - rr, cx + rr, cy + rr), fill=col + (255,))

        rim = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        rd = ImageDraw.Draw(rim)
        rd.ellipse((cx - radius, cy - radius, cx + radius, cy + radius),
                   outline=(min(255, ca[0] + 22), min(255, ca[1] + 22),
                            min(255, ca[2] + 22), 155),
                   width=max(1, size // 90))
        rim = rim.filter(ImageFilter.GaussianBlur(max(0.4, size / 220.0)))
        im.alpha_composite(rim)

        shine = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        sd = ImageDraw.Draw(shine)
        sd.ellipse((cx - radius * 0.50, cy - radius * 0.58,
                    cx + radius * 0.02, cy - radius * 0.08),
                   fill=(255, 255, 255, 82))
        shine = shine.filter(ImageFilter.GaussianBlur(max(2, size // 42)))
        im.alpha_composite(shine)
        return im

    def draw(self, elapsed):
        c = self.c
        c.delete("dynamic")
        cfg = self._cfg
        accent = cfg["accent"]
        bg = SOUL_BG
        cx, cy = self.ww / 2.0, self.hh * 0.435
        frames, diameter = self._orb_frames()

        for xr, yr, r, speed, phase in self._stars:
            twinkle = 0.46 + 0.54 * (0.5 + 0.5 * math.sin(
                elapsed * speed + phase))
            col = _mix_color(bg, accent, 0.18 + twinkle * 0.34)
            x, y = xr * self.ww, yr * self.hh
            c.create_oval(x - r, y - r, x + r, y + r, fill=col,
                          outline="", tags="dynamic")

        if cfg["pulse"] > 0.2:
            for i in range(3):
                frac = (elapsed * (0.26 + cfg["pulse"] * 0.32) + i / 3.0) % 1.0
                rr = diameter * (0.45 + frac * 0.40)
                col = _mix_color(bg, accent, (1.0 - frac) * cfg["pulse"])
                c.create_oval(cx - rr, cy - rr * 0.68,
                              cx + rr, cy + rr * 0.68,
                              outline=col, width=max(1, px(1)),
                              tags="dynamic")

        spin = elapsed * cfg["ring_speed"]
        for i, (rx_f, ry_f, tilt) in enumerate((
                (0.68, 0.27, -0.22), (0.60, 0.43, 0.42),
                (0.47, 0.69, -0.62))):
            rx, ry = diameter * rx_f, diameter * ry_f
            ring = self._ring_points(
                cx, cy, rx, ry, tilt + math.sin(spin * 0.25 + i) * 0.08,
                spin * (0.16 + i * 0.04))
            col = _mix_color(bg, accent, 0.34 + i * 0.12)
            c.create_line(*ring, fill=col, width=max(1, px(1)),
                          smooth=True, tags="dynamic")

        count = cfg["particles"]
        for i, (angle, radius_f, speed, r, phase) in enumerate(self._particles[:count]):
            a = angle + elapsed * speed * (0.42 + cfg["ring_speed"] * 0.22)
            rr = diameter * radius_f
            x = cx + math.cos(a) * rr
            y = cy + math.sin(a) * rr * 0.48
            col = _mix_color(accent, "#FFFFFF",
                             0.16 + 0.25 * (0.5 + 0.5 * math.sin(phase + elapsed)))
            c.create_oval(x - r, y - r, x + r, y + r, fill=col,
                          outline="", tags="dynamic")

        if cfg["neural"] > 0:
            for j in range(5):
                base = elapsed * (0.6 + cfg["ring_speed"] * 0.16) + j * 1.27
                pts = []
                for k in range(7):
                    a = base + k * 0.19
                    rr = diameter * (0.24 + 0.022 * (k % 3))
                    pts.extend((cx + math.cos(a) * rr,
                                cy + math.sin(a) * rr))
                col = _mix_color(bg, accent, 0.52 * cfg["neural"])
                c.create_line(*pts, fill=col, width=max(1, px(1)),
                              smooth=True, tags="dynamic")

        fi = int((elapsed * 5.0) % len(frames))
        ph, iw, ih = frames[fi]
        c.create_image(cx, cy, image=ph, anchor="center", tags="dynamic")

        if cfg["neural"] > 0.5:
            for j in range(5):
                a = elapsed * (0.6 + cfg["ring_speed"] * 0.18) + j * 1.256
                rr = diameter * (0.58 + (j % 2) * 0.07)
                x = cx + math.cos(a) * rr
                y = cy + math.sin(a) * rr * 0.52
                size = px(3.0 + (j % 2) * 0.8)
                pts = self._square_points(x, y, size, elapsed * 0.9 + j)
                col = _mix_color(bg, accent, 0.64)
                c.create_polygon(*pts, fill="", outline=col,
                                 width=max(1, px(1)), tags="dynamic")

        wave = cfg["wave"]
        if wave > 0:
            span = diameter * 1.35
            base_y = cy + diameter * 0.45
            amp = px(1.6 + wave * 7.0)
            for layer in range(3):
                pts = []
                for i in range(42):
                    t = i / 41.0
                    x = cx - span / 2.0 + span * t
                    envelope = math.sin(math.pi * t)
                    y = base_y + layer * px(3) + math.sin(
                        t * math.pi * (4.5 + layer * 1.2)
                        + elapsed * (2.6 + wave * 1.8)
                        + layer * 1.1) * amp * envelope
                    pts.extend((x, y))
                col = _mix_color(bg, accent, 0.30 + wave * 0.42 - layer * 0.06)
                c.create_line(*pts, fill=col, width=max(1, px(1)),
                              smooth=True, tags="dynamic")

        label_y = self.hh - px(43)
        badge_y = self.hh - px(22)
        c.create_text(cx, badge_y, text=cfg["badge"],
                      font=fnt(8, True), fill=_mix_color(bg, cfg["ink"], 0.62),
                      tags="dynamic")
        c.create_text(cx, label_y, text=cfg["label"],
                      font=fnt(14, True), fill=cfg["ink"], tags="dynamic")


class UI:
    def __init__(self, brain, hotkey_q, cfg):
        global S, W, IMAGE_W, IMAGE_X, IMAGE_TOP, BUBBLE_H
        self.brain = brain
        self.q = hotkey_q
        self.cfg = cfg
        # 2026-12-14 用户要求删除：动作视频与空闲微表情，功能强制停用
        self.cfg["video_enabled"] = False
        self.cfg["expr_idle"] = False
        self.busy = False
        self.recorder = voice.Recorder()
        self.voice_mode = False
        self._hidden_items = []        # 语音新 UI 隐藏的画布元素
        self._panel_geo = None         # 进语音模式前的面板位置
        self._voice_pending_write = None
        self._voice_engine = None
        self._voice_busy = False
        self.voice_hotkey = cfg.get("voice_hotkey", "Ctrl+Alt+V")
        self._drag = None
        self._bubble_items = []
        self._bubble_text = None
        self._photo = None
        self._ph = True
        self._reply_after = None
        self.soul = soulhost.SoulWebHost()

        self.root = tk.Tk()
        self.root.withdraw()
        S = self.root.winfo_fpixels("1i") / 96.0
        if S <= 0:
            S = 1.0

        self.win = tk.Toplevel(self.root)
        self.win.overrideredirect(True)
        self.win.attributes("-topmost", True)
        self.win.attributes("-alpha", 1.0)
        self.win.configure(bg=MAGIC)
        try:
            self.win.attributes("-transparentcolor", MAGIC)
        except Exception:
            pass
        self.win.protocol("WM_DELETE_WINDOW", self.hide)

        sw = self.win.winfo_screenwidth()
        sh = self.win.winfo_screenheight()
        W = max(320, int(round(sw / S / 4.0)))      # 宽 = 屏幕 1/4
        self.H = int(round(sh * 0.8 / S))           # 高 = 屏幕 80%
        left, right, top, bottom = _work_bounds(sw, sh)
        self.input_top = self.H - INPUT_H - 46
        # 2026-12-14 动效区压高：只包住球体星环，省下空间给聊天区
        region = self.input_top - 10 - BUBBLE_TOP
        self.motion_h = max(240, min(342, int(round(W * 0.80))))
        BUBBLE_H = max(120, region - 10 - self.motion_h)
        bubble_bottom = BUBBLE_TOP + BUBBLE_H
        self.motion_top = bubble_bottom + 10
        IMAGE_W = W - 32
        IMAGE_X = 16
        IMAGE_TOP = self.motion_top
        self.hero_h = IMAGE_W
        gx = max(left, right - px(W))               # 右下角，避开任务栏
        gy = max(top, bottom - px(self.H))
        self._gx, self._gy = gx, gy
        self.win.geometry("%dx%d+%d+%d" % (px(W), px(self.H), gx, gy))
        self.win.withdraw()

        # 背景层：独立玻璃窗承载 acrylic，内容/人物在其上，不被模糊
        self.glass = tk.Toplevel(self.root)
        self.glass.overrideredirect(True)
        self.glass.attributes("-topmost", True)
        self.glass.configure(bg=MAGIC)
        try:
            self.glass.attributes("-transparentcolor", MAGIC)
        except Exception:
            pass
        self.glass.geometry("%dx%d+%d+%d" % (px(W), px(self.H), self._gx, self._gy))
        self.glass.withdraw()
        _enable_acrylic(self.glass)
        _round_corners(self.glass)

        self.cv = tk.Canvas(self.win, width=px(W), height=px(self.H), bg=MAGIC,
                            highlightthickness=0, bd=0)
        self.cv.pack()

        self._build_body()
        self._build_title()
        # 2026-12-14 形象已撤：不加载人物图、不建任务层（资源文件保留）
        self.hero = None
        self._hero_im = None
        self._expr_ims = []
        self._expr_after = None
        self._expr_seq = None
        self._breath_after = None
        self._breath_t0 = 0.0
        self._shown = False
        self._hero_xy = (0, 0)
        # 2026-12-14 形象已撤：不再启动 host.exe
        self.l2d = None
        self.player = None   # 视频后续接入任务层；原型先静态
        self._build_input()
        # 语音新 UI 下输入框隐藏，空格/Esc 直接绑窗口
        self.win.bind("<space>", self._on_win_space)
        self.win.bind("<Escape>",
                      lambda e: self.hide() if self.voice_mode else None)

        self._draw_bubble(_greeting())
        if voicemode.models_ready():
            self._engine().preload()
        self.root.after(100, self._poll)

    # ------------------------------------------------------------ 骨架
    def _build_body(self):
        cv = self.cv
        # 全毛玻璃：动效区不画深色卡，色键透出 acrylic（2026-12-14 透明动效）
        _round_rect(cv, 16, self.motion_top, W - 16,
                    self.motion_top + self.motion_h, 26,
                    fill=HIT, outline=PURPLE_LINE, width=1)
        # 2026-12-14 输入框改透明底：色键色透出下层 acrylic 毛玻璃
        _round_rect(cv, 16, self.input_top, W - 16, self.input_top + INPUT_H, 26,
                    fill=HIT, outline=PURPLE_LINE, width=1)
        _glass_text(cv, W // 2, self.H - 17,
                    self._t("input_hint"),
                    9, SUB, anchor="center")

    # ------------------------------------------------------------ 标题栏
    def _build_title(self):
        cv = self.cv
        # 顶栏不画承底条，与主界面同为毛玻璃
        self._sparkle(cv, 26, 23, 9, LIGHT_BLUE)
        _glass_text(cv, 44, 23, self._t("app_name"), 13, TEXT, bold=True)
        self._dot = _oval(cv, 146, 19, 154, 27, GREEN)
        self._state = _glass_text(cv, 160, 23, "在线", 10, GREEN)

        # 2026-12-14 删最小化（与热键收起重复）；剩余三按钮灰色连体条
        self._icon_btn(W - 100, 23, "history", self._open_history, first=True)
        self._icon_btn(W - 68, 23, "gear", self._on_settings)
        self._icon_btn(W - 36, 23, "close", self.hide, last=True)
        # 面板固定右侧 1/4，不再拖动

    def _sparkle(self, cv, cx, cy, r, color):
        pts = []
        for i in range(8):
            ang = i * math.pi / 4 - math.pi / 2
            rad = r if i % 2 == 0 else r * 0.32
            pts.append(cx + rad * math.cos(ang))
            pts.append(cy + rad * math.sin(ang))
        _poly(cv, pts, fill=color)

    def _icon_btn(self, cx, cy, kind, cmd, first=False, last=False):
        def draw(c, hover):
            base = TOPBAR_HOVER if hover else TOPBAR_BG
            c.create_rectangle(0, 0, px(32), px(32), fill=base, outline="")
            # 连体条外侧圆角：角外区域涂色键色透出毛玻璃
            r = 9
            for sx, sy, on in ((-1, -1, first), (-1, 1, first),
                               (1, -1, last), (1, 1, last)):
                if not on:
                    continue
                cx0 = 0 if sx < 0 else 32
                cy0 = 0 if sy < 0 else 32
                pts = [cx0, cy0]
                for i in range(7):
                    a = (i / 6.0) * (math.pi / 2)
                    pts += [cx0 - sx * r * (1 - math.sin(a)),
                            cy0 - sy * r * (1 - math.cos(a))]
                _poly(c, pts, fill=MAGIC)
            if not first:
                _line(c, 1, 8, 1, 24, fill=TOPBAR_SEP, width=1)
            col = PURPLE if hover else "#D6D9E2"
            if kind == "gear":
                for i in range(8):
                    a = i * math.pi / 4
                    _line(c, 16 + 6.5 * math.cos(a), 16 + 6.5 * math.sin(a),
                          16 + 10.5 * math.cos(a), 16 + 10.5 * math.sin(a),
                          fill=col, width=3)
                _oval(c, 8.5, 8.5, 23.5, 23.5, col)
                _oval(c, 12.5, 12.5, 19.5, 19.5, base)
            elif kind == "history":
                _oval(c, 9, 9, 23, 23, "", outline=col, width=2)
                _line(c, 16, 12.5, 16, 16, fill=col, width=2)
                _line(c, 16, 16, 19.5, 18, fill=col, width=2)
            else:
                _line(c, 11, 11, 21, 21, fill=col, width=2)
                _line(c, 21, 11, 11, 21, fill=col, width=2)
        _Widget(self.cv, cx - 16, cy - 16, 32, 32, TOPBAR_BG, draw, cmd)

    # ------------------------------------------------------------ 静态形象
    def _load_hero_im(self):
        """任务层素材：连续 alpha 的柔和抠图 PIL RGBA（不二值化）。"""
        from PIL import Image
        target = px(IMAGE_W)
        best = None
        for name in ("butler_soft.png", "butler_soft@1.25x.png",
                     "butler_soft@1.5x.png", "butler_soft@2x.png"):
            p = os.path.join(ASSET_DIR, name)
            if os.path.isfile(p):
                im = Image.open(p).convert("RGBA")
                if best is None or abs(im.width - target) < abs(best.width - target):
                    best = im
        if best is None:
            return None
        if best.width != target:
            best = best.resize((target, int(round(best.height * target / best.width))),
                               Image.LANCZOS)
        return best

    # ------------------------------------------------------------ 待机呼吸
    def _breath_parts(self):
        """头/身两层：呼吸时身体微伸缩、头部随肩颈微抬，接缝藏在领口下。"""
        im = self._hero_im
        if im is None:
            return None
        w, h = im.size
        yh, yb = int(h * 0.40), int(h * 0.36)
        return im.crop((0, 0, w, yh)), im.crop((0, yb, w, h)), yb

    def _breath_ok(self):
        return (bool(self.cfg.get("breath_idle", True)) and self._shown
                and self.l2d is None
                and not self.busy and self._hero_im is not None
                and self._expr_seq is None
                and (self.player is None
                     or not getattr(self.player, "playing", False)))

    def _breath_stop(self):
        if self._breath_after is not None:
            try:
                self.root.after_cancel(self._breath_after)
            except Exception:
                pass
            self._breath_after = None
        if self._hero_im is not None and self._shown and self.l2d is None:
            self.hero.show_image(self._hero_im, *self._hero_xy)

    def _breath_start(self):
        self._breath_stop()
        if self._breath_ok():
            self._breath_t0 = time.time()
            self._breath_tick()

    def _breath_tick(self):
        self._breath_after = None
        if not self._breath_ok():
            return
        parts = self._breath_parts()
        if parts is None:
            return
        head, body, yb = parts
        from PIL import Image
        t = time.time() - self._breath_t0
        e = 0.006 * (0.5 - 0.5 * math.cos(2 * math.pi * t / 4.0))
        w, h = self._hero_im.size
        hb = h - yb
        nh = max(1, int(round(hb * (1 + e))))
        delta = nh - hb
        comp = Image.new("RGBA", (w, h), (0, 0, 0, 0))
        comp.alpha_composite(body.resize((w, nh), Image.LANCZOS), (0, yb))
        comp.alpha_composite(head, (0, -delta))
        self.hero.show_image(comp, *self._hero_xy)
        fps = max(12, int(self.cfg.get("anim_fps", 30)))
        self._breath_after = self.root.after(max(16, int(1000 / fps)),
                                             self._breath_tick)

    # ------------------------------------------------------------ 空闲微表情
    def _load_expr_ims(self):
        """1024p 微表情帧对齐后的脸部 overlay（与底图同尺寸）。"""
        from PIL import Image
        out = []
        if self._hero_im is None:
            return out
        for n in ("open", "think", "closed", "smile"):
            p = os.path.join(ASSET_DIR, "expr_%s.png" % n)
            if os.path.isfile(p):
                im = Image.open(p).convert("RGBA")
                if im.size != self._hero_im.size:
                    im = im.resize(self._hero_im.size, Image.LANCZOS)
                out.append(im)
        return out

    def _expr_idle_ok(self):
        return False  # 2026-12-14 已删除空闲微表情功能，恒为关
        return (bool(self.cfg.get("expr_idle", True)) and self._shown
                and self.l2d is None
                and not self.busy and self._hero_im is not None
                and bool(self._expr_ims)
                and (self.player is None
                     or not getattr(self.player, "playing", False)))

    def _expr_abort(self):
        if self._expr_after is not None:
            try:
                self.root.after_cancel(self._expr_after)
            except Exception:
                pass
            self._expr_after = None
        self._expr_seq = None
        if self._hero_im is not None and self._shown and self.l2d is None:
            self.hero.show_image(self._hero_im, *self._hero_xy)

    def _expr_schedule(self):
        self._expr_abort()
        if self._expr_idle_ok():
            iv = max(5, int(self.cfg.get("expr_interval", 30))) * 1000
            self._expr_after = self.root.after(iv, self._expr_play)

    def _expr_play(self):
        self._expr_after = None
        if not self._expr_idle_ok():
            self._expr_schedule()
            return
        import random
        expr = random.choice(self._expr_ims)
        self._breath_stop()
        fps = max(12, int(self.cfg.get("anim_fps", 30)))
        step = max(16, int(1000 / fps))
        nin = max(4, int(0.4 * fps))
        nhold = max(6, int(1.0 * fps))
        seq = ([i / nin for i in range(1, nin + 1)] + [1.0] * nhold
               + [1 - i / nin for i in range(1, nin + 1)])
        self._expr_seq = (expr, seq, 0, step)
        self._expr_tick()

    def _expr_tick(self):
        if self._expr_seq is None:
            return
        expr, seq, i, step = self._expr_seq
        if not self._expr_idle_ok() or i >= len(seq):
            self._expr_seq = None
            if self._hero_im is not None and self.l2d is None:
                self.hero.show_image(self._hero_im, *self._hero_xy)
            self._expr_schedule()
            self._breath_start()
            return
        w = seq[i]
        ov = expr.copy()
        ov.putalpha(ov.split()[3].point(lambda v: int(v * w)))
        comp = self._hero_im.copy()
        comp.alpha_composite(ov)
        self.hero.show_image(comp, *self._hero_xy)
        self._expr_seq = (expr, seq, i + 1, step)
        self._expr_after = self.root.after(step, self._expr_tick)

    # ------------------------------------------------------------ 云朵对话框（头顶上方）
    def _cloud_puffs(self, bx, by, bw, bh):
        """返回组成云朵的椭圆列表（逻辑坐标），中央实心 + 四周鼓包。"""
        p = []
        p.append((bx + 6, by + 10, bx + bw - 6, by + bh - 4))          # 中央
        for fx in (0.26, 0.50, 0.74):                                  # 顶部鼓包
            r = bh * 0.26
            cx, cy = bx + bw * fx, by + bh * 0.28
            p.append((cx - r, cy - r, cx + r, cy + r))
        for fx in (0.14, 0.86):                                        # 左右圆端
            r = bh * 0.30
            cx, cy = bx + bw * fx, by + bh * 0.58
            p.append((cx - r, cy - r, cx + r, cy + r))
        p.append((bx + bw * 0.08, by + bh * 0.55, bx + bw * 0.92, by + bh))  # 底
        for cx, cy in ((bx + 22, by + 22), (bx + bw - 22, by + 22),
                       (bx + 22, by + bh - 22), (bx + bw - 22, by + bh - 22)):
            r = 16                                                   # 四角鼓包，包住文本区
            p.append((cx - r, cy - r, cx + r, cy + r))
        return p

    def _cloud(self, cv, bx, by, bw, bh):
        puffs = self._cloud_puffs(bx, by, bw, bh)
        ow = 2
        for (x1, y1, x2, y2) in puffs:                                 # 阴影
            _oval(cv, x1 + 2, y1 + 3, x2 + 2, y2 + 3, "#17171D")
        for (x1, y1, x2, y2) in puffs:                                 # 外描边（扩一圈）
            _oval(cv, x1 - ow, y1 - ow, x2 + ow, y2 + ow, OUTLINE)
        for (x1, y1, x2, y2) in puffs:                                 # 白云体盖内部描边
            _oval(cv, x1, y1, x2, y2, CARD)
        # thought 尾泡：三粒递减小云，指向人物头顶
        tx = bx + bw // 2
        for (cx, cy, r) in ((tx - 2, by + bh + 9, 7),
                            (tx + 6, by + bh + 20, 5),
                            (tx + 12, by + bh + 28, 3)):
            _oval(cv, cx - r - ow, cy - r - ow, cx + r + ow, cy + r + ow, OUTLINE)
            _oval(cv, cx - r, cy - r, cx + r, cy + r, CARD)

    # ------------------------------------------------------------ 思考泡贴图（1:1 参考图）
    def _svg_master(self):
        """用本机 Edge headless 以透明底光栅化用户提供的 SVG（矢量、真 alpha）。"""
        m = getattr(self, "_svg_master_im", None)
        if m is not None:
            return m
        import subprocess
        from PIL import Image
        W, H = 1560, 750
        tmp = os.environ.get("TEMP", ".")
        html = os.path.join(tmp, "wb_thought.html")
        out = os.path.join(tmp, "wb_thought.png")
        svg = os.path.join(ASSET_DIR, "thought-bubble.svg").replace("\\", "/")
        with open(html, "w", encoding="utf-8") as f:
            f.write('<html><body style="margin:0;padding:0">'
                    '<img src="file:///%s" width="%d" height="%d"></body></html>'
                    % (svg, W, H))
        edge = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        if not os.path.isfile(edge):
            edge = r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"
        subprocess.run([edge, "--headless=new", "--disable-gpu", "--hide-scrollbars",
                        "--default-background-color=00000000",
                        "--window-size=%d,%d" % (W, H),
                        "--screenshot=" + out, "file:///" + html.replace("\\", "/")],
                       capture_output=True, timeout=90)
        m = Image.open(out).convert("RGBA")
        self._svg_master_im = m
        return m

    def _thought_sprite(self, bw, bh):
        """缩放 SVG 主图到气泡尺寸；返回 (PhotoImage, 贴图高, 云顶偏移)。云体占 0.656。"""
        key = (bw, bh)
        cache = getattr(self, "_sprite_cache", None)
        if cache is None:
            cache = self._sprite_cache = {}
        if key in cache:
            return cache[key]
        from PIL import Image, ImageTk
        spriteH = bh / 0.656
        im = self._svg_master().resize((bw, int(round(spriteH))), Image.LANCZOS)
        r, g, b, al = im.split()
        al = al.point(lambda v: 255 if v > 127 else 0)
        ph = ImageTk.PhotoImage(Image.merge("RGBA", (r, g, b, al)))
        cache[key] = (ph, spriteH, 0.032 * spriteH)
        return cache[key]

    def _draw_bubble(self, text):
        cv = self.cv
        for it in self._bubble_items:
            try:
                cv.delete(it)
            except Exception:
                pass
        self._bubble_items = []
        for w in (self._bubble_text, getattr(self, "_bubble_bar", None)):
            if w is not None:
                try:
                    w.destroy()
                except Exception:
                    pass
        self._bubble_text = None
        self._bubble_bar = None
        if not text:
            return

        before = set(cv.find_all())
        size = 14
        f = tkfont.Font(family=FONT, size=-px(size))
        # 紧凑回复卡，给下方灵魂动效留出稳定空间
        bx, bw = 16, W - 32
        by = BUBBLE_TOP
        bh = BUBBLE_H
        # 2026-12-14 聊天气泡改透明底：色键色透出下层 acrylic 毛玻璃
        _round_rect(cv, bx, by, bx + bw, by + bh, 18,
                    fill=HIT, outline=PURPLE_LINE, width=1)
        self._bubble_items = [i for i in cv.find_all() if i not in before]

        t = tk.Text(cv, font=fnt(size), bg=HIT, fg=TEXT, relief="flat",
                    selectbackground=PURPLE_TINT, selectforeground=TEXT,
                    wrap="word", padx=px(6), pady=px(4),
                    highlightthickness=0, bd=0, spacing1=px(2),
                    spacing2=px(2), spacing3=px(4),
                    cursor="arrow")
        t.tag_configure("md_bold", font=fnt(size, True))
        t.tag_configure("md_head", font=fnt(size + 1, True),
                        foreground=PURPLE_DARK, spacing1=px(6),
                        spacing3=px(4))
        _insert_markdown(t, text)
        t.configure(state="disabled")

        def wheel(e):
            t.yview_scroll(-1 if e.delta > 0 else 1, "units")
            return "break"
        t.bind("<MouseWheel>", wheel)

        ix, iy = 14, 12
        cv.create_window(px(bx + ix), px(by + iy), window=t, anchor="nw",
                         width=px(bw - ix * 2 - 8), height=px(bh - iy * 2))
        self._bubble_text = t
        self._bubble_bar = None
        self._bubble_geo = (bx, bw, by, bh, ix, iy)
        self._sync_bubble_bar()
        self.root.after(30, self._sync_bubble_bar)   # 布局算好后再复核显隐

    def _sync_bubble_bar(self):
        """内容溢出才显示滚动条；放得下就隐藏。"""
        if getattr(self, "voice_mode", False):
            return
        t = self._bubble_text
        if t is None:
            return
        t.update_idletasks()
        bx, bw, by, bh, ix, iy = self._bubble_geo
        avail = px(bh - iy * 2)
        info = t.dlineinfo("end-1c")
        if info is not None:
            need = (info[1] + info[3]) > avail
        else:
            lo, hi = t.yview()
            need = (hi - lo) < 0.999
        bar = self._bubble_bar
        if need and bar is None:
            cv = self.cv
            bar = tk.Scrollbar(cv, orient="vertical", command=t.yview,
                               width=px(5), troughcolor=HIT, bg="#55566A",
                               activebackground=ACCENT, highlightthickness=0,
                               bd=0, relief="flat")
            t.configure(yscrollcommand=bar.set)
            item = cv.create_window(px(bx + bw - 12), px(by + iy + 2),
                                    window=bar, anchor="nw", width=px(5),
                                    height=px(bh - iy * 2 - 4))
            self._bubble_items.append(item)
            self._bubble_bar = bar
        elif not need and bar is not None:
            t.configure(yscrollcommand="")
            try:
                bar.destroy()
            except Exception:
                pass
            self._bubble_bar = None

    # ------------------------------------------------------------ 输入框
    def _build_input(self):
        cv = self.cv
        self._sparkle(cv, 40, self.input_top + INPUT_H // 2, 7, LIGHT_BLUE)

        self.entry = tk.Entry(cv, font=fnt(12), bg=HIT, fg=PLACEHOLDER,
                              relief="flat", bd=0, highlightthickness=0,
                              insertbackground=TEXT,
                              selectbackground=PURPLE_TINT,
                              selectforeground=TEXT)
        cv.create_window(px(56), px(self.input_top + 6), window=self.entry,
                         anchor="nw", width=px(W - 56 - 62), height=px(INPUT_H - 12))
        self.entry.insert(0, "和我说点什么吧…")
        self.entry.bind("<Return>", self._on_submit)
        self.entry.bind("<Escape>", lambda e: self.hide())
        self.entry.bind("<Shift-Escape>", lambda e: self.quit())
        self.entry.bind("<KeyPress>", self._on_key)
        self.entry.bind("<space>", self._on_space)
        self.entry.bind("<FocusIn>", lambda e: self.entry.selection_range(0, "end")
                      if self._ph else None)
        self.entry.bind("<FocusOut>", lambda e: self._ph_restore())

        def draw(c, hover):
            if hover:
                _oval(c, 0, 0, 40, 40, LIGHT_BLUE_TINT)
            _oval(c, 2, 2, 38, 38, LIGHT_BLUE_DARK if hover else LIGHT_BLUE)
            _poly(c, [12, 20, 28, 12, 22, 28, 19, 22], fill="#12314F")
        _Widget(self.cv, W - 16 - 46, self.input_top + 6, 40, 40, HIT, draw,
                self._on_submit)

    def _on_key(self, e=None):
        if e is not None and e.keysym == "space" and self._ph:
            return
        if self._ph:
            self._ph_clear()

    def _on_space(self, _=None):
        # 输入框为空（占位状态）时空格进/出语音通话；有字时空格正常打字
        if self._ph or not self.entry.get().strip():
            self.toggle_voice_mode()
            return "break"
        return None

    def _ph_clear(self):
        if self._ph:
            self.entry.delete(0, "end")
            self.entry.configure(fg=TEXT)
            self._ph = False

    def _ph_restore(self):
        if not self.entry.get().strip():
            self.entry.delete(0, "end")
            self.entry.insert(0, "和我说点什么吧…")
            self.entry.configure(fg=PLACEHOLDER)
            self._ph = True

    # ------------------------------------------------------------ 拖动
    def _drag_start(self, e):
        if e.y > px(TITLE_H) or e.x > px(W - 160):
            return
        self._drag = (e.x_root - self.win.winfo_x(),
                      e.y_root - self.win.winfo_y())

    def _drag_move(self, e):
        if not self._drag:
            return
        self.win.geometry("+%d+%d" % (e.x_root - self._drag[0],
                                      e.y_root - self._drag[1]))

    def _drag_end(self, _=None):
        self._drag = None

    def _t(self, key):
        return i18n.t(key, self.cfg.get("language", "zh"))

    def _on_settings(self):
        if getattr(self, "_settings_win", None) is not None:
            try:
                if self._settings_win.winfo_exists():
                    self._settings_win.lift()
                    return
            except Exception:
                pass
        # 打开设置时以磁盘配置为准刷新内存，避免显示启动时的旧模型
        try:
            self.cfg.update(config.load())
            self.cfg["video_enabled"] = False
            self.cfg["expr_idle"] = False
            self.brain.llm.model = self.cfg.get("model", "")
            self.brain.llm.think = self.cfg.get("think_level", "off")
        except Exception:
            pass
        try:
            import customtkinter as ctk
            self._on_settings_ctk(ctk)
        except Exception:
            self._on_settings_legacy()

    def _settings_data(self):
        provider = self.cfg.get("provider", "deepseek")
        cur_model = self.cfg.get("model", "")
        opts = list(MODELS.get(provider, []))
        if cur_model and cur_model not in opts:
            opts.insert(0, cur_model)
        if not opts:
            opts = [cur_model or "default"]
        tiers = THINK_TIERS.get(provider, THINK_LABELS)
        return provider, cur_model or opts[0], opts, tiers

    def _save_cfg(self):
        try:
            config.save(self.cfg)
        except Exception:
            pass

    def _open_candidates(self):
        """待审核记忆：模型/提炼写的候选，用户确认才进正式记忆（P0-03）。"""
        if getattr(self, "_cand_win", None) is not None:
            try:
                if self._cand_win.winfo_exists():
                    self._cand_win.lift()
                    return
            except Exception:
                pass
        w = tk.Toplevel(self.root)
        w.title("待审核记忆")
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.geometry("%dx%d+%d+%d" % (px(460), px(560),
                                    max(0, self.win.winfo_rootx() - px(480)),
                                    self.win.winfo_rooty()))
        tk.Label(w, text="待审核记忆", bg=BODY, fg=TEXT,
                 font=fnt(13, True)).pack(padx=16, pady=(14, 2), anchor="w")
        tk.Label(w, text="模型和自动提炼只能写候选；你确认后才进入正式记忆。",
                 bg=BODY, fg=SUB, font=fnt(10), wraplength=px(420),
                 justify="left").pack(padx=16, pady=(0, 8), anchor="w")
        body = tk.Frame(w, bg=BODY)
        body.pack(fill="both", expand=True, padx=16, pady=(0, 16))
        canvas = tk.Canvas(body, bg=BODY, highlightthickness=0)
        sb = tk.Scrollbar(body, orient="vertical", command=canvas.yview,
                          troughcolor=CARD, bg=LINE, activebackground=ACCENT, bd=0)
        inner = tk.Frame(canvas, bg=BODY)
        inner.bind("<Configure>", lambda e: canvas.configure(
            scrollregion=canvas.bbox("all")))
        canvas.create_window((0, 0), window=inner, anchor="nw",
                             width=px(400))
        canvas.configure(yscrollcommand=sb.set)
        sb.pack(side="right", fill="y")
        canvas.pack(side="left", fill="both", expand=True)

        def render():
            for ch in inner.winfo_children():
                ch.destroy()
            records = candidates.list_all()
            if not records:
                tk.Label(inner, text="暂无待审核候选。", bg=BODY, fg=SUB,
                         font=fnt(11)).pack(anchor="w", pady=8)
                return
            for rec in records:
                fr = tk.Frame(inner, bg=CARD)
                fr.pack(fill="x", pady=4)
                tk.Label(fr, text=str(rec.get("text", "")), bg=CARD, fg=TEXT,
                         font=fnt(11), wraplength=px(380), justify="left"
                         ).pack(anchor="w", padx=12, pady=(10, 2))
                meta = "%s · 目标 %s · 来源 %s" % (
                    rec.get("ts", ""), rec.get("target", ""),
                    rec.get("source", ""))
                if rec.get("evidence"):
                    meta += " · %s" % rec["evidence"]
                tk.Label(fr, text=meta, bg=CARD, fg=SUB, font=fnt(9),
                         wraplength=px(380), justify="left"
                         ).pack(anchor="w", padx=12, pady=(0, 6))
                row = tk.Frame(fr, bg=CARD)
                row.pack(anchor="w", padx=12, pady=(0, 10))

                def do_confirm(cid=rec.get("id")):
                    candidates.confirm(cid)
                    render()

                def do_discard(cid=rec.get("id")):
                    candidates.discard(cid)
                    render()

                tk.Button(row, text="确认记入", font=fnt(10, True),
                          bg=PURPLE, fg="#FFFFFF", relief="flat",
                          activebackground=PURPLE_DARK,
                          command=do_confirm).pack(side="left", padx=(0, 8))
                tk.Button(row, text="删除", font=fnt(10), bg=BODY, fg=SUB,
                          relief="flat", activebackground=CARD,
                          command=do_discard).pack(side="left")
        render()
        self._cand_win = w

    def _set_activity_collection(self, enabled):
        self.cfg["activity_collection_enabled"] = bool(enabled)
        self._save_cfg()
        privacy.set_collection_enabled(bool(enabled))

    def _confirm_delete_activity(self, set_status):
        w = tk.Toplevel(self.root)
        w.title("删除最近活动记录")
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.resizable(False, False)
        tk.Label(w, text="删除最近活动记录？", bg=BODY, fg=TEXT,
                 font=fnt(12, True)).pack(padx=18, pady=(16, 4), anchor="w")
        tk.Label(w, text="只删窗口活动日志和活动游标，不删会话、正式记忆或审计日志。",
                 bg=BODY, fg=SUB, font=fnt(10), wraplength=px(300),
                 justify="left").pack(padx=18, pady=(0, 14), anchor="w")
        row = tk.Frame(w, bg=BODY)
        row.pack(padx=18, pady=(0, 16), anchor="e")

        def do_delete():
            removed = privacy.delete_recent_activity()
            w.destroy()
            set_status("已删除 %d 个活动记录文件。" % len(removed))

        tk.Button(row, text="取消", font=fnt(10), width=10, bg=CARD, fg=TEXT,
                  relief="flat", command=w.destroy).pack(side="left", padx=(0, 8))
        tk.Button(row, text="删除", font=fnt(10, True), width=10,
                  bg="#5A2328", fg="#FF9A9E", relief="flat",
                  command=do_delete).pack(side="left")

    def _confirm_quit(self):
        """退出主机智能体：二次确认后干净退出（quit 清 host 宿主，兜底强退防孤儿）。"""
        w = tk.Toplevel(self.root)
        w.title("退出主机智能体")
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.resizable(False, False)
        try:
            w.geometry("+%d+%d" % (self.win.winfo_rootx() + px(40),
                                   self.win.winfo_rooty() + px(120)))
        except Exception:
            pass
        tk.Label(w, text="退出主机智能体？", bg=BODY, fg=TEXT,
                 font=fnt(12, True)).pack(padx=18, pady=(16, 4), anchor="w")
        tk.Label(w, text="主机智能体进程将完全退出，热键随之失效，\n需重新启动程序才能再用。",
                 bg=BODY, fg=SUB, font=fnt(10), justify="left").pack(
                     padx=18, pady=(0, 14), anchor="w")
        row = tk.Frame(w, bg=BODY)
        row.pack(padx=18, pady=(0, 16), anchor="e")

        def do_quit():
            w.destroy()
            # 兜底：正常 quit 后 mainloop 返回进程即退；4 秒未退则强退，不留孤儿
            threading.Timer(4.0, lambda: os._exit(0)).start()
            self.quit()

        tk.Button(row, text="取消", font=fnt(10), width=10, bg=CARD, fg=TEXT,
                  activebackground=PURPLE_TINT, activeforeground=TEXT,
                  relief="flat", command=w.destroy).pack(side="left", padx=(0, 8))
        tk.Button(row, text="退出主机智能体", font=fnt(10, True), width=12,
                  bg="#5A2328", fg="#FF9A9E", activebackground="#7A2E34",
                  activeforeground="#FFC4C7", relief="flat",
                  command=do_quit).pack(side="left")
        w.protocol("WM_DELETE_WINDOW", w.destroy)
        w.lift()
        w.focus_force()


    # ------------------------------------------------------------ API key 更换
    def _api_switch(self, key, chosen_label, set_status, set_busy):
        """填 key -> 识别/选服务商 -> 验证 -> 保存 -> 自动重启。

        key 只进 config.json，不进日志/气泡；验证失败不覆盖现有配置。
        """
        key = (key or "").strip()
        if not key:
            set_status("先把 API key 粘进来。")
            return
        label2pid = dict((p["label"], pid)
                         for pid, p in apiswitch.PROVIDERS.items())
        pid = label2pid.get(chosen_label)
        if pid is None:  # 自动识别
            pid, cand = apiswitch.detect(key)
            if pid is None:
                names = "、".join(apiswitch.PROVIDERS[c]["label"] for c in cand)
                set_status("这种格式多家通用，分不清是哪家：%s。"
                           "在上面选一下服务商再确认。" % names)
                return
        set_busy(True)
        set_status("正在验证 %s 的 key…" % apiswitch.PROVIDERS[pid]["label"])

        def work():
            ok, model, err = apiswitch.verify(pid, key)
            def done():
                set_busy(False)
                if not ok:
                    set_status(err + "现有配置没有改动。")
                    return
                try:
                    apiswitch.apply(pid, key, model)
                except Exception:
                    set_status("保存配置失败，现有配置没有改动。")
                    return
                note = ""
                if pid != "gemini":
                    note = "提醒：换非 Gemini 模型后，看屏接管（Computer Use）"
                    note += "不可用；聊天、语音、联网搜索不受影响。"
                set_status("验证通过，已切换到 %s · %s。%s正在自动重启…"
                           % (apiswitch.PROVIDERS[pid]["label"], model, note))
                try:
                    apiswitch.restart_self()
                except Exception:
                    set_status("已保存，但自动重启没拉起来，请手动重启主机智能体。")
                    return
                threading.Timer(4.0, lambda: os._exit(0)).start()
                self.root.after(1200, self.quit)
            try:
                self.root.after(0, done)
            except Exception:
                pass
        threading.Thread(target=work, daemon=True).start()

    def _on_settings_ctk(self, ctk):
        ctk.set_appearance_mode("dark")
        provider, cur_model, opts, tiers = self._settings_data()
        w = tk.Toplevel(self.root)
        w.title(self._t("settings_title"))
        w.attributes("-topmost", True)
        w.configure(bg=SETTINGS_BG)
        w.resizable(False, False)
        w.geometry("+%d+%d" % (self.win.winfo_rootx(),
                               self.win.winfo_rooty() + px(TITLE_H) + 8))
        F = lambda s, b=False: ctk.CTkFont(family=FONT, size=s,
                                           weight="bold" if b else "normal")
        head = ctk.CTkFrame(w, fg_color="transparent")
        head.pack(fill="x", padx=18, pady=(16, 4))
        ctk.CTkLabel(head, text=self._t("settings_title"), font=F(16, True),
                     text_color=TEXT).pack(anchor="w")
        ctk.CTkLabel(head, text=self._t("settings_sub"), font=F(11),
                     text_color=SUB).pack(anchor="w", pady=(2, 0))
        scroll = ctk.CTkScrollableFrame(
            w, fg_color="transparent", width=px(495), height=px(200))
        scroll.pack(fill="both", expand=True, padx=4, pady=(2, 0))

        def card(title, note=None):
            fr = ctk.CTkFrame(scroll, fg_color=CARD, corner_radius=14,
                              border_width=1, border_color=PURPLE_LINE)
            fr.pack(fill="x", padx=16, pady=6)
            ctk.CTkLabel(fr, text=title, font=F(13, True),
                         text_color=TEXT).pack(anchor="w", padx=14,
                                               pady=(12, 0))
            if note:
                ctk.CTkLabel(fr, text=note, font=F(11), text_color=SUB,
                             wraplength=px(455), justify="left").pack(
                                 anchor="w", padx=14, pady=(2, 0))
            return fr

        def on_model(val):
            self.cfg["model"] = val
            self._save_cfg()
            try:
                self.brain.llm.model = val
            except Exception:
                pass

        menu_kw = dict(fg_color=PURPLE, button_color=PURPLE_DARK,
                       button_hover_color=PURPLE_DARK, text_color="#FFFFFF",
                       dropdown_fg_color=CARD, dropdown_text_color=TEXT,
                       dropdown_hover_color=PURPLE_TINT, corner_radius=10,
                       height=34, width=px(455), font=F(12),
                       dropdown_font=F(12))
        def on_language(val):
            code = dict(i18n.LANGUAGES).get(val, "zh")
            if code != self.cfg.get("language", "zh"):
                self.cfg["language"] = code
                self._save_cfg()
                # 即时生效：关掉设置窗按新语言重开
                self._settings_win = None
                w.destroy()
                self.root.after(50, self._on_settings)

        fr = card(self._t("language"), self._t("language_note"))
        lang_menu = ctk.CTkOptionMenu(
            fr, values=[l for l, _ in i18n.LANGUAGES],
            command=on_language, **menu_kw)
        lang_menu.pack(fill="x", padx=14, pady=(10, 14))
        lang_menu.set(dict((c, l) for l, c in i18n.LANGUAGES).get(
            self.cfg.get("language", "zh"), "中文"))

        fr = card(self._t("model"), self._t("model_note"))
        ctk.CTkOptionMenu(fr, values=opts, command=on_model,
                          **menu_kw).pack(fill="x", padx=14, pady=(10, 14))
        fr.winfo_children()[-1].set(cur_model)

        lab = dict((c, l) for l, c in tiers)
        cur_think = lab.get(self.cfg.get("think_level", "off"), "关闭")

        def on_think(val):
            code = dict(tiers)[val]
            self.cfg["think_level"] = code
            self._save_cfg()
            try:
                self.brain.llm.think = code
            except Exception:
                pass

        fr = card(self._t("think"))
        ctk.CTkOptionMenu(fr, values=[l for l, _ in tiers], command=on_think,
                          **menu_kw).pack(fill="x", padx=14, pady=(10, 14))
        fr.winfo_children()[-1].set(cur_think)

        perm_short = [(self._t("perm_full"), "full"),
                      (self._t("perm_approve"), "approve"),
                      (self._t("perm_chat"), "chat")]
        perm_desc = {
            "full": self._t("perm_full_desc"),
            "approve": self._t("perm_approve_desc"),
            "chat": self._t("perm_chat_desc"),
        }
        fr = card(self._t("permission"))
        desc = ctk.CTkLabel(fr, text="", font=F(11), text_color=SUB,
                            wraplength=px(455), justify="left")

        def on_perm(val):
            code = dict(perm_short)[val]
            self.cfg["permission_mode"] = code
            self._save_cfg()
            desc.configure(text=perm_desc[code])

        seg = ctk.CTkSegmentedButton(
            fr, values=[l for l, _ in perm_short], command=on_perm,
            fg_color=PURPLE_TINT, selected_color=CARD,
            selected_hover_color=CARD, unselected_color=PURPLE_TINT,
            unselected_hover_color=PURPLE_LINE, text_color="#EDE9FF",
            corner_radius=10, height=34, font=F(12))
        seg.pack(fill="x", padx=14, pady=(10, 6))
        cur_perm = self.cfg.get("permission_mode", "approve")
        seg.set(dict((c, l) for l, c in perm_short).get(cur_perm, self._t("perm_approve")))
        desc.configure(text=perm_desc.get(cur_perm, ""))
        desc.pack(anchor="w", padx=14, pady=(0, 12))

        cur_label, cur_m = apiswitch.current_label(self.cfg)
        fr = card("API key", self._t("api_key_note") % (cur_label, cur_m))
        api_entry = ctk.CTkEntry(fr, show="\u25cf", height=34, width=px(455),
                                 font=F(12),
                                 placeholder_text=self._t("api_key_hint"),
                                 fg_color=SETTINGS_BG, border_color=PURPLE_LINE,
                                 text_color=TEXT)
        api_entry.pack(fill="x", padx=14, pady=(10, 8))
        api_status = ctk.CTkLabel(fr, text="", font=F(11), text_color=SUB,
                                  wraplength=px(455), justify="left")
        api_row = ctk.CTkFrame(fr, fg_color="transparent")
        api_row.pack(fill="x", padx=14, pady=(0, 4))
        prov_kw = dict(menu_kw, width=260)
        api_prov = ctk.CTkOptionMenu(
            api_row,
            values=[self._t("auto_detect")] + [p["label"]
                                   for p in apiswitch.PROVIDERS.values()],
            **prov_kw)
        api_prov.pack(side="left", padx=(0, 8))
        api_prov.set(self._t("auto_detect"))
        api_btn = ctk.CTkButton(
            api_row, text=self._t("confirm_switch"), font=F(11, True), height=34, width=110,
            fg_color=PURPLE, hover_color=PURPLE_DARK, text_color="#FFFFFF",
            corner_radius=10,
            command=lambda: self._api_switch(
                api_entry.get(), api_prov.get(),
                lambda t: api_status.configure(text=t),
                lambda b: api_btn.configure(
                    state="disabled" if b else "normal",
                    text=self._t("verifying") if b else self._t("confirm_switch"))))
        api_btn.pack(side="left")
        api_status.pack(anchor="w", padx=14, pady=(2, 12))

        _cand_n = len(candidates.list_all())
        fr = card(self._t("candidates"), self._t("candidates_note") % _cand_n)
        ctk.CTkButton(fr, text=self._t("open_review"), font=F(11, True), height=34,
                      fg_color=PURPLE, hover_color=PURPLE_DARK,
                      text_color="#FFFFFF", corner_radius=10,
                      command=self._open_candidates).pack(
                          fill="x", padx=14, pady=(10, 14))

        fr = card(self._t("privacy"),
                  "预算：%s\n%s" % (budget.format_snapshot(self.cfg),
                                      privacy.RETENTION_TEXT))
        act_sw = ctk.CTkSwitch(
            fr, text=self._t("record_activity"),
            font=F(12), text_color=TEXT, progress_color=PURPLE,
            command=lambda: self._set_activity_collection(bool(act_sw.get())))
        if privacy.collection_enabled(self.cfg):
            act_sw.select()
        act_sw.pack(anchor="w", padx=14, pady=(10, 6))
        privacy_status = ctk.CTkLabel(fr, text="", font=F(11), text_color=SUB,
                                      wraplength=px(455), justify="left")
        ctk.CTkButton(
            fr, text=self._t("delete_activity"), font=F(11, True), height=34,
            fg_color="transparent", hover_color="#3A2328", border_width=1,
            border_color="#E5484D", text_color="#FF8A8E", corner_radius=10,
            command=lambda: self._confirm_delete_activity(
                lambda t: privacy_status.configure(text=t))).pack(
                    fill="x", padx=14, pady=(4, 4))
        privacy_status.pack(anchor="w", padx=14, pady=(2, 12))

        fr = card(self._t("autostart"), self._t("autostart_note"))
        sw = ctk.CTkSwitch(fr, text=self._t("autostart_sw"), font=F(12),
                           text_color=TEXT, progress_color=PURPLE,
                           command=lambda: watchdog.set_autostart(bool(sw.get())))
        if watchdog.autostart_enabled():
            sw.select()
        sw.pack(anchor="w", padx=14, pady=(10, 14))

        ctk.CTkLabel(scroll, text=self._t("hotkeys") % (
            self.cfg.get("hotkey", "Ctrl+Alt+Space"), self.voice_hotkey),
            font=F(11), text_color=SUB, wraplength=px(470), justify="left").pack(anchor="w", padx=18,
                                             pady=(10, 2))
        ctk.CTkLabel(scroll, text=self._t("panel_note"),
                     font=F(11), text_color=SUB).pack(anchor="w", padx=18,
                                                      pady=(0, 10))
        ctk.CTkButton(w, text=self._t("quit"), font=F(12, True), height=36,
                      fg_color="transparent", hover_color="#3A2328",
                      border_width=1, border_color="#E5484D",
                      text_color="#FF8A8E", corner_radius=10,
                       command=self._confirm_quit).pack(
                           fill="x", padx=18, pady=(4, 18))

        _wheel_acc = [0.0]

        def _on_wheel(e):
            try:
                x, y = w.winfo_pointerxy()
                if not (w.winfo_rootx() <= x < w.winfo_rootx() + w.winfo_width()
                        and w.winfo_rooty() <= y
                        < w.winfo_rooty() + w.winfo_height()):
                    return
                node = w.winfo_containing(x, y)
                while node is not None:
                    if node.winfo_class() in ("Listbox", "Entry", "Text"):
                        return
                    if isinstance(node, ctk.CTkOptionMenu):
                        return
                    node = getattr(node, "master", None)
                _wheel_acc[0] -= e.delta / 120.0
                steps = int(_wheel_acc[0])
                if steps:
                    _wheel_acc[0] -= steps
                    c = scroll._parent_canvas
                    c.yview_moveto(max(0.0, min(1.0, c.yview()[0] + steps * 0.07)))
            except Exception:
                pass

        w.bind_all("<MouseWheel>", _on_wheel)
        scroll._parent_canvas.bind("<MouseWheel>", _on_wheel)
        scroll.bind("<MouseWheel>", _on_wheel)
        w.bind("<Destroy>", lambda e: w.unbind_all("<MouseWheel>")
               if e.widget is w else None)
        w.update_idletasks()
        sw, sh = w.winfo_screenwidth(), w.winfo_screenheight()
        ww = min(px(520), sw - 16)
        wh = min(px(475), sh - 8)
        wx = max(0, min(self.win.winfo_rootx(), sw - ww - 24))
        wy = max(0, min(self.win.winfo_rooty() + px(TITLE_H) + 8, sh - wh))
        w.geometry("%dx%d+%d+%d" % (ww, wh, wx, wy))
        self._settings_win = w

    def _on_settings_legacy(self):
        """customtkinter 不可用时的旧版设置窗（已删动作视频/空闲微表情两项）。"""
        w = tk.Toplevel(self.root)
        w.title("主机智能体设置")
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.resizable(False, False)
        w.geometry("+%d+%d" % (self.win.winfo_rootx(),
                               self.win.winfo_rooty() + px(TITLE_H) + 8))
        provider, cur_model, opts, tiers = self._settings_data()
        mvar = tk.StringVar(value=cur_model)

        def on_model(val):
            self.cfg["model"] = val
            self._save_cfg()
            try:
                self.brain.llm.model = val
            except Exception:
                pass

        tk.Label(w, text="模型（同一 API 下切换）", bg=BODY, fg=TEXT,
                 font=fnt(10, True)).pack(padx=16, pady=(14, 2), anchor="w")
        tk.OptionMenu(w, mvar, *opts, command=on_model).pack(
            padx=16, pady=(0, 8), anchor="w")
        lab = dict((c, l) for l, c in tiers)
        tvar = tk.StringVar(value=lab.get(self.cfg.get("think_level", "off"),
                                          "关闭"))

        def on_think(val):
            code = dict(tiers)[val]
            self.cfg["think_level"] = code
            self._save_cfg()
            try:
                self.brain.llm.think = code
            except Exception:
                pass

        tk.Label(w, text="思考强度", bg=BODY, fg=TEXT,
                 font=fnt(10, True)).pack(padx=16, pady=(4, 2), anchor="w")
        tk.OptionMenu(w, tvar, *[l for l, _ in tiers],
                      command=on_think).pack(padx=16, pady=(0, 8), anchor="w")
        tk.Label(w, text="权限档位", bg=BODY, fg=TEXT,
                 font=fnt(10, True)).pack(padx=16, pady=(4, 2), anchor="w")
        pvar = tk.StringVar(value=self.cfg.get("permission_mode", "approve"))

        def on_perm():
            self.cfg["permission_mode"] = pvar.get()
            self._save_cfg()

        for label, code in PERMISSION_LABELS:
            tk.Radiobutton(w, text=label, variable=pvar, value=code,
                           command=on_perm, bg=BODY, fg=TEXT, font=fnt(10),
                           activebackground=BODY, selectcolor=CARD).pack(
                               padx=16, pady=(0, 2), anchor="w")
        cur_label, cur_m = apiswitch.current_label(self.cfg)
        tk.Label(w, text="API key（当前：%s · %s）" % (cur_label, cur_m),
                 bg=BODY, fg=TEXT, font=fnt(10, True)).pack(
                     padx=16, pady=(10, 2), anchor="w")
        api_entry = tk.Entry(w, show="\u25cf", bg=CARD, fg=TEXT,
                             insertbackground=TEXT, relief="flat")
        api_entry.pack(fill="x", padx=16, pady=(0, 6))
        api_status = tk.Label(w, text="", bg=BODY, fg=SUB, font=fnt(9),
                              wraplength=px(300), justify="left")
        api_var = tk.StringVar(value="自动识别")
        api_row = tk.Frame(w, bg=BODY)
        api_row.pack(fill="x", padx=16, pady=(0, 2))
        tk.OptionMenu(api_row, api_var, "自动识别",
                      *[p["label"] for p in apiswitch.PROVIDERS.values()]
                      ).pack(side="left")
        api_btn = tk.Button(
            api_row, text="确认更换", font=fnt(10, True), bg=PURPLE,
            fg="#FFFFFF", activebackground=PURPLE_DARK, relief="flat",
            command=lambda: self._api_switch(
                api_entry.get(), api_var.get(),
                lambda t: api_status.configure(text=t),
                lambda b: api_btn.configure(
                    state="disabled" if b else "normal",
                    text="验证中…" if b else "确认更换")))
        api_btn.pack(side="left", padx=(8, 0))
        api_status.pack(anchor="w", padx=16, pady=(2, 6))

        tk.Button(w, text="待审核记忆（%d 条）" % len(candidates.list_all()),
                  font=fnt(10, True), bg=PURPLE, fg="#FFFFFF", relief="flat",
                  activebackground=PURPLE_DARK,
                  command=self._open_candidates).pack(
                      fill="x", padx=16, pady=(10, 4))
        tk.Label(w, text="隐私与请求预算", bg=BODY, fg=TEXT,
                 font=fnt(10, True)).pack(padx=16, pady=(10, 2), anchor="w")
        tk.Label(w, text="预算：%s\n%s" % (
            budget.format_snapshot(self.cfg), privacy.RETENTION_TEXT),
            bg=BODY, fg=SUB, font=fnt(9), wraplength=px(300),
            justify="left").pack(padx=16, pady=(0, 4), anchor="w")
        _act_var = tk.BooleanVar(value=privacy.collection_enabled(self.cfg))
        tk.Checkbutton(
            w, text="记录窗口活动", variable=_act_var, bg=BODY, fg=TEXT,
            selectcolor=CARD, activebackground=BODY, activeforeground=TEXT,
            font=fnt(10),
            command=lambda: self._set_activity_collection(_act_var.get())
            ).pack(padx=16, pady=(2, 0), anchor="w")
        _privacy_status = tk.Label(w, text="", bg=BODY, fg=SUB, font=fnt(9),
                                   wraplength=px(300), justify="left")
        tk.Button(w, text="删除最近活动记录", font=fnt(10, True),
                  bg="#5A2328", fg="#FF9A9E", relief="flat",
                  activebackground="#7A2E34",
                  command=lambda: self._confirm_delete_activity(
                      lambda t: _privacy_status.configure(text=t))).pack(
                          fill="x", padx=16, pady=(6, 2))
        _privacy_status.pack(padx=16, pady=(0, 4), anchor="w")
        _as_var = tk.BooleanVar(value=watchdog.autostart_enabled())
        tk.Checkbutton(w, text="开机自动启动主机智能体", variable=_as_var,
                       bg=BODY, fg=TEXT, selectcolor=CARD,
                       activebackground=BODY, activeforeground=TEXT,
                       font=fnt(10),
                       command=lambda: watchdog.set_autostart(_as_var.get())
                       ).pack(padx=16, pady=(8, 0), anchor="w")
        tk.Label(w, text="热键：%s 唤醒 · %s 语音指挥" % (
            self.cfg.get("hotkey", "Ctrl+Alt+Space"), self.voice_hotkey),
            bg=BODY, fg=SUB, font=fnt(9)).pack(padx=16, pady=(8, 6),
                                               anchor="w")
        tk.Label(w, text="面板固定于屏幕右下角（宽1/4·高80%）", bg=BODY,
                 fg=SUB, font=fnt(9)).pack(padx=16, pady=(0, 10), anchor="w")
        tk.Button(w, text="退出主机智能体", font=fnt(10, True), bg="#5A2328",
                  fg="#FF9A9E", activebackground="#7A2E34",
                  activeforeground="#FFC4C7", relief="flat",
                  command=self._confirm_quit).pack(
                      fill="x", padx=16, pady=(4, 16))
        self._settings_win = w

    # ------------------------------------------------------------ 历史对话
    def _history_path(self):
        return os.path.join(config.AGENT_DIR, "history.jsonl")

    def _append_history(self, q, a):
        # 开机会话存档由 session 模块负责；Brain.ask 里已存，这里只兜底
        pass

    def _open_history(self):
        if getattr(self, "_history_win", None) is not None:
            try:
                if self._history_win.winfo_exists():
                    self._history_win.lift()
                    return
            except Exception:
                pass
        w = tk.Toplevel(self.root)
        w.title("历史对话")
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.geometry("%dx%d+%d+%d" % (px(420), px(560),
                                    self.win.winfo_rootx() - px(440),
                                    self.win.winfo_rooty()))
        tk.Label(w, text="历史对话", bg=BODY, fg=TEXT,
                 font=fnt(12, True)).pack(padx=16, pady=(14, 8), anchor="w")

        # 按日期分栏：今天 / 昨天 / 更久以前（一周内且两天前；更早不进列表）
        today = datetime.date.today()
        groups = [("今天", []), ("昨天", []), ("更久以前", [])]
        for _sid, _path, records in session.list_sessions():
            for r in records:
                d = None
                try:
                    d = datetime.datetime.strptime(
                        str(r.get("ts", ""))[:10], "%Y-%m-%d").date()
                except Exception:
                    pass
                if d == today:
                    groups[0][1].append(r)
                elif d == today - datetime.timedelta(days=1):
                    groups[1][1].append(r)
                elif d is None or (today - datetime.timedelta(days=7)
                                   <= d <= today - datetime.timedelta(days=2)):
                    groups[2][1].append(r)
        for _t, recs in groups:
            recs.sort(key=lambda r: str(r.get("ts", "")))

        # 顶部页签：点击在本页切换对应记录
        tabs = tk.Frame(w, bg=BODY)
        tabs.pack(fill="x", padx=16, pady=(0, 10))
        tab_btns = []
        body = tk.Frame(w, bg=BODY)
        body.pack(fill="both", expand=True, padx=16, pady=(0, 16))
        txt = tk.Text(body, font=fnt(11), bg=CARD, fg=TEXT, relief="flat",
                      wrap="word", padx=px(12), pady=px(10),
                      highlightthickness=0, bd=0, spacing3=px(6), cursor="arrow")
        sb = tk.Scrollbar(body, orient="vertical", command=txt.yview,
                          troughcolor=CARD, bg=LINE, activebackground=ACCENT, bd=0)
        txt.configure(yscrollcommand=sb.set)
        sb.pack(side="right", fill="y")
        txt.pack(side="left", fill="both", expand=True)
        txt.bind("<MouseWheel>",
                 lambda e: (txt.yview_scroll(-1 if e.delta > 0 else 1, "units"), "break")[1])
        txt.tag_configure("ts", foreground=SUB, font=fnt(9))
        txt.tag_configure("q", foreground=PURPLE_DARK, font=fnt(11, True))
        txt.tag_configure("a", foreground=TEXT, font=fnt(11))

        def render(idx):
            for i, b in enumerate(tab_btns):
                if i == idx:
                    b.configure(bg=PURPLE, fg="#FFFFFF",
                                activebackground=PURPLE_DARK, activeforeground="#FFFFFF")
                else:
                    b.configure(bg=PURPLE_TINT, fg="#C4B5FD",
                                activebackground=PURPLE_LINE, activeforeground="#C4B5FD")
            title, recs = groups[idx]
            txt.configure(state="normal")
            txt.delete("1.0", "end")
            if not recs:
                txt.insert("end", "暂无对话\n", "ts")
            for r in recs[-100:]:
                txt.insert("end", "🕒 %s\n" % r.get("ts", ""), "ts")
                txt.insert("end", "我：%s\n" % r.get("q", ""), "q")
                txt.insert("end", "主机智能体：%s\n\n" % r.get("a", ""), "a")
            txt.configure(state="disabled")
            txt.see("1.0")

        for i, (title, recs) in enumerate(groups):
            b = tk.Button(tabs, text="%s（%d）" % (title, len(recs)),
                          font=fnt(10, True), relief="flat", bd=0,
                          padx=px(14), pady=px(6), cursor="hand2",
                          command=lambda i=i: render(i))
            b.pack(side="left", padx=(0, 8))
            tab_btns.append(b)
        render(0)
        self._history_win = w

    # ------------------------------------------------------------ 显示
    def show(self):
        self._shown = True
        self.glass.deiconify()
        _enable_acrylic(self.glass)   # 隐藏再唤醒后 acrylic 会失效，每次重上
        _round_corners(self.glass)
        self.win.deiconify()
        self.win.attributes("-topmost", True)
        _round_corners(self.win)
        self.entry.focus_force()
        self._place_hero()
        self._place_soul()
        if self.l2d is not None:
            self.l2d.set_interval(0)  # 空闲微表情已删除
            self.l2d.set_breath(bool(self.cfg.get("breath_idle", False)))
        # 显式 Z 序：玻璃 < 内容 < 人物
        u = ctypes.windll.user32
        for w in (self.glass, self.win):
            u.SetWindowPos(ctypes.windll.user32.GetParent(w.winfo_id()),
                           -1, 0, 0, 0, 0, 0x0001 | 0x0002 | 0x0010)
        if self.l2d is not None:
            self.l2d.show()
            self.l2d.raise_top()
        elif self.hero is not None:
            self.hero.raise_top()
        if self.soul is not None:
            self.soul.raise_top()
        self.root.after(60, self._sync_bubble_bar)
        self._expr_schedule()
        self._breath_start()

    def _place_hero(self):
        if self._hero_im is None:
            return
        self.win.update_idletasks()
        hx = self.win.winfo_rootx() + px(IMAGE_X)
        hy = self.win.winfo_rooty() + px(IMAGE_TOP)
        self._hero_xy = (hx, hy)
        if self.l2d is not None:
            w = px(IMAGE_W)
            h = int(round(w * self._hero_im.height / self._hero_im.width))
            self.hero.hide()
            self.l2d.move(hx, hy, w, h)
            self.l2d.show()
            return
        self.hero.show_image(self._hero_im, hx, hy)

    def _place_soul(self):
        """把 WebView2 灵魂页精确挂到回复框和输入框之间。"""
        if self.soul is None:
            return
        self.win.update_idletasks()
        hx = self.win.winfo_rootx() + px(20)
        hy = self.win.winfo_rooty() + px(self.motion_top + 5)
        ww = px(W - 40)
        hh = px(self.motion_h - 10)
        self.soul.start_proc(hx, hy, ww, hh)
        hwnd = ctypes.windll.user32.GetParent(self.win.winfo_id())
        if not hwnd:
            hwnd = self.win.winfo_id()
        self.soul.set_parent(hwnd)
        self.soul.move(hx, hy, ww, hh)
        self.soul.show()

    def hide(self):
        if getattr(self, "voice_mode", False):
            self.toggle_voice_mode(False)
        self._shown = False
        if self.soul is not None:
            self.soul.hide()
        self._expr_abort()
        self._breath_stop()
        if self.l2d is not None:
            self.l2d.hide()
        if self.hero is not None:
            self.hero.hide()
        self.glass.withdraw()
        self.win.withdraw()

    def set_status(self, text):
        if getattr(self, "voice_mode", False):
            # 语音新 UI 只显示动效：状态只喂动效，不画顶栏文字
            if self.soul is not None:
                self.soul.set_state(self._motion_state(text))
            return
        if text:
            col, label = ACCENT, text
        else:
            col, label = GREEN, "在线"
        self.cv.itemconfigure(self._dot, fill=col)
        self.cv.delete(self._state)
        self._state = _glass_text(self.cv, 160, 23, label, 10, col)
        if self.soul is not None:
            self.soul.set_state(self._motion_state(text))

    def _motion_state(self, text):
        """把管家文字状态映射到四个视觉状态。"""
        text = (text or "").strip()
        if not text:
            return "idle"
        if any(word in text for word in ("录音", "聆听", "正在听")):
            return "listening"
        if any(word in text for word in
               ("回复中", "播报", "正在输出", "正在回答")):
            return "speaking"
        if "出错" in text:
            return "idle"
        # 大模型推理、工具调用和电脑操作都属于 Agent 工作阶段。
        return "thinking"

    def write(self, text, append=False):
        if getattr(self, "voice_mode", False):
            # 语音新 UI 不弹气泡；文字先存下，退出语音模式再显示
            self._voice_pending_write = text
            return
        if append and self._bubble_text is not None:
            t = self._bubble_text
            t.configure(state="normal")
            t.insert("end", "\n")
            _insert_markdown(t, text)
            t.configure(state="disabled")
            t.see("end")
            self._sync_bubble_bar()
            self.root.after(30, self._sync_bubble_bar)
            return
        self._draw_bubble(text)

    def quit(self):
        watchdog.mark_user_exit()
        if getattr(self, "_voice_engine", None) is not None:
            try:
                self._voice_engine.stop()
            except Exception:
                pass
        if self._reply_after is not None:
            try:
                self.root.after_cancel(self._reply_after)
            except Exception:
                pass
            self._reply_after = None
        self.hide()
        if self.soul is not None:
            self.soul.quit()
        if self.l2d is not None:
            self.l2d.quit()
        self.root.quit()

    # ------------------------------------------------------------ 交互
    def _send(self, text):
        if self.busy or not text.strip():
            return
        if self._reply_after is not None:
            try:
                self.root.after_cancel(self._reply_after)
            except Exception:
                pass
            self._reply_after = None
        self.busy = True
        self._expr_abort()
        self._breath_stop()
        self._pending_q = text
        self._pending_ts = datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S")
        self._draw_bubble("…")
        self.set_status(self._t("thinking"))
        threading.Thread(target=self._run_ask, args=(text,), daemon=True).start()

    def _on_submit(self, _=None):
        if self.busy or self._ph:
            return
        text = self.entry.get().strip()
        if not text:
            return
        self.entry.delete(0, "end")
        self._ph_restore()
        self._send(text)

    def _friendly_error(self, e):
        """原始 JSON/堆栈只进日志，气泡里只给人话。"""
        try:
            import traceback as _tb
            d = os.path.join(os.path.expanduser("~"), ".wbagent")
            os.makedirs(d, exist_ok=True)
            with open(os.path.join(d, "error.log"), "a", encoding="utf-8") as f:
                f.write("%s %s\n" % (datetime.datetime.now().isoformat(timespec="seconds"),
                                      "".join(_tb.format_exception(type(e), e, e.__traceback__))))
        except Exception:
            pass
        friendly = getattr(e, "friendly", None)
        return friendly if friendly else "出错了，稍后再试。"

    def _run_ask(self, text):
        try:
            answer = self.brain.ask(text, on_status=lambda s: self.q.put(("status", s)))
            self.q.put(("answer", answer))
        except Exception as e:
            self.q.put(("error", self._friendly_error(e)))

    def _settle_after_reply(self):
        self._reply_after = None
        if not self.busy:
            self.set_status("")

    # ------------------------------------------------------------ 语音通话
    def _engine(self):
        if self._voice_engine is None:
            self._voice_engine = voicemode.VoiceEngine(
                on_utterance=lambda t: self.q.put(("voice_utterance", t)),
                on_state=lambda s: self.q.put(("voice_state", s)),
                on_level=lambda v: self.q.put(("voice_level", v)),
                on_error=lambda m: self.q.put(("voice_error", m)))
        return self._voice_engine

    def toggle_voice(self):
        if self.voice_mode:
            self.toggle_voice_mode(False)
            return
        """旧热键 Ctrl+Alt+V：唤出面板并进/出语音通话。"""
        self.show()
        self.toggle_voice_mode()

    def toggle_voice_mode(self, enter=None):
        want = (not self.voice_mode) if enter is None else bool(enter)
        if want == self.voice_mode:
            return
        if want:
            ok, msg = self._engine().start()
            if not ok:
                self.write("语音通话不可用：%s" % msg)
                return
            self.voice_mode = True
            self._apply_voice_ui(True)
            self.set_status("正在听")
        else:
            self.voice_mode = False
            self._apply_voice_ui(False)
            self._engine().stop()
            if self.soul is not None:
                self.soul.set_audio_level(None)
            if not self.busy:
                self.set_status("")

    def _voice_x_frac(self):
        c = getattr(self, "_voice_x", None)
        g = getattr(self, "_voice_geo", None)
        if not c or not g:
            return None
        return (c[0] / float(g[2]), c[1] / float(g[3]))

    def _voice_x_hit(self, e, radius):
        f = self._voice_x_frac()
        if not f or not getattr(self, "voice_mode", False):
            return False
        w = max(1, self.cv.winfo_width())
        h = max(1, self.cv.winfo_height())
        dx = (e.x / float(w) - f[0]) * self._voice_geo[2]
        dy = (e.y / float(h) - f[1]) * self._voice_geo[3]
        return dx * dx + dy * dy <= radius ** 2

    def _voice_hover(self, e):
        if not getattr(self, "voice_mode", False):
            return
        near = self._voice_x_hit(e, 44)
        for it in self.cv.find_withtag("voice_x"):
            try:
                self.cv.itemconfigure(it, state="normal" if near else "hidden")
            except Exception:
                pass
        try:
            self.cv.configure(cursor="hand2" if self._voice_x_hit(e, 20) else "")
        except Exception:
            pass

    def _voice_hover_poll(self):
        if not getattr(self, "voice_mode", False):
            return
        try:
            f = self._voice_x_frac()
            near = False
            if f:
                px_ = self.win.winfo_pointerx() - self.win.winfo_rootx()
                py_ = self.win.winfo_pointery() - self.win.winfo_rooty()
                w = max(1, self.win.winfo_width())
                h = max(1, self.win.winfo_height())
                dx = (px_ / float(w) - f[0]) * self._voice_geo[2]
                dy = (py_ / float(h) - f[1]) * self._voice_geo[3]
                near = dx * dx + dy * dy <= 44 ** 2
            for it in self.cv.find_withtag("voice_x"):
                self.cv.itemconfigure(it, state="normal" if near else "hidden")
        except Exception:
            pass
        self.root.after(120, self._voice_hover_poll)

    def _voice_leave(self, _e=None):
        for it in self.cv.find_withtag("voice_x"):
            try:
                self.cv.itemconfigure(it, state="hidden")
            except Exception:
                pass

    def _voice_drag_press(self, e):
        if not getattr(self, "voice_mode", False):
            return
        if self._voice_x_hit(e, 20):
            self._voice_drag = None
            self.toggle_voice_mode(False)
            return
        self._voice_drag = (e.x_root, e.y_root,
                            self.win.winfo_rootx(), self.win.winfo_rooty())

    def _voice_drag_motion(self, e):
        d = getattr(self, "_voice_drag", None)
        if not d or not getattr(self, "voice_mode", False):
            return
        gx2 = d[2] + e.x_root - d[0]
        gy2 = d[3] + e.y_root - d[1]
        _, _, w2, h2 = self._voice_geo
        gx2 = max(0, min(gx2, self.win.winfo_screenwidth() - px(w2)))
        gy2 = max(0, min(gy2, self.win.winfo_screenheight() - px(h2)))
        self._voice_geo = (gx2, gy2, w2, h2)
        self.glass.geometry("%dx%d+%d+%d" % (px(w2), px(h2), gx2, gy2))
        self.win.geometry("%dx%d+%d+%d" % (px(w2), px(h2), gx2, gy2))
        if self.soul is not None:
            sx, sy, sw2, sh2 = self._voice_soul_rect
            self.soul.move(gx2 + px(sx), gy2 + px(sy), px(sw2), px(sh2))
            self.soul.raise_top()

    def _voice_drag_release(self, _e=None):
        if getattr(self, "_voice_drag", None) and getattr(self, "voice_mode", False):
            try:
                gx2, gy2, _, _ = self._voice_geo
                d = os.path.join(os.path.expanduser("~"), ".wbagent")
                os.makedirs(d, exist_ok=True)
                json.dump({"x": gx2, "y": gy2},
                          open(os.path.join(d, "voice_ui_pos.json"), "w"))
            except Exception:
                pass
        self._voice_drag = None

    def _on_win_space(self, _=None):
        # Space enters voice mode; exit is Ctrl+Alt+V / Ctrl+Alt+Space / X.
        if self.voice_mode:
            return "break"
        return None

    def _apply_voice_ui(self, on):
        """语音新 UI：只显示动效，窗口缩为原来 2/3，底部一行小字。"""
        cv = self.cv
        if on:
            self._panel_geo = (self.win.winfo_rootx(), self.win.winfo_rooty())
            gx, gy = self._panel_geo
            w2 = int(round((W - 40) / 2.0)) + 40  # voice square: orb at half size
            h2 = w2      # 2026-12-14 ???????????????=???2/3
            gx2 = gx + px(W) - px(w2)      # 右下角对齐原面板
            gy2 = gy + px(self.H) - px(h2)
            try:    # 2026-12-14 
                _vp = json.load(open(os.path.join(
                    os.path.expanduser("~"), ".wbagent",
                    "voice_ui_pos.json"), encoding="utf-8"))
                gx2 = max(0, min(int(_vp["x"]), self.win.winfo_screenwidth() - px(w2)))
                gy2 = max(0, min(int(_vp["y"]), self.win.winfo_screenheight() - px(h2)))
            except Exception:
                pass
            self._voice_geo = (gx2, gy2, w2, h2)
            self._hidden_items = list(cv.find_all())
            for it in self._hidden_items:
                try:
                    cv.itemconfigure(it, state="hidden")
                except Exception:
                    pass
            cv.configure(width=px(w2), height=px(h2))
            self.glass.geometry("%dx%d+%d+%d" % (px(w2), px(h2), gx2, gy2))
            self.win.geometry("%dx%d+%d+%d" % (px(w2), px(h2), gx2, gy2))
            self.glass.withdraw()  # voice circle: pure black, no acrylic
            _circle_corners(self.win)
            before = set(cv.find_all())
            _oval(cv, 2, 2, w2 - 2, h2 - 2, "#000000",
                  outline=PURPLE_LINE, width=1)
            self._voice_x = (w2 // 2, h2 - 22)
            _xcx, _xcy = self._voice_x
            _oval(cv, _xcx - 13, _xcy - 13, _xcx + 13, _xcy + 13,
                  TOPBAR_BG, outline=PURPLE_LINE, width=1)
            _line(cv, _xcx - 5, _xcy - 5, _xcx + 5, _xcy + 5,
                  fill=TEXT, width=2)
            _line(cv, _xcx - 5, _xcy + 5, _xcx + 5, _xcy - 5,
                  fill=TEXT, width=2)
            for _it in list(cv.find_all()):
                if _it not in before:
                    cv.addtag_withtag("voice_ui", _it)
            _x_items = list(cv.find_all())[-3:]
            for _it in _x_items:
                cv.addtag_withtag("voice_x", _it)
                cv.itemconfigure(_it, state="hidden")
            for it in cv.find_all():
                if it not in before:
                    cv.addtag_withtag("voice_ui", it)
            self.win.update_idletasks()
            if self.soul is not None:
                # ??????????????????????????
                sw2 = w2 - 64
                sh2 = int(round((self.motion_h - 10) * sw2 / float(W - 40)))
                sx2 = (w2 - sw2) // 2
                sy2 = max(0, (h2 - sh2) // 2)
                self._voice_soul_rect = (sx2, sy2, sw2, sh2)
                self.soul.move(gx2 + px(sx2), gy2 + px(sy2),
                               px(sw2), px(sh2))
                self.soul.show()
                self.soul.raise_top()
                try:
                    self.soul.set_black_bg(True)
                except Exception:
                    pass
            cv.bind("<ButtonPress-1>", self._voice_drag_press)
            cv.bind("<B1-Motion>", self._voice_drag_motion)
            cv.bind("<ButtonRelease-1>", self._voice_drag_release)
            cv.bind("<Motion>", self._voice_hover)
            cv.bind("<Leave>", self._voice_leave)
            self.root.after(150, self._voice_hover_poll)
            self.win.focus_force()
        else:
            cv.delete("voice_ui")
            cv.unbind("<Motion>")
            cv.unbind("<Leave>")
            try:
                cv.configure(cursor="")
            except Exception:
                pass
            self._voice_x = None
            gx, gy = self._panel_geo or (self._gx, self._gy)
            cv.configure(width=px(W), height=px(self.H))
            self.glass.deiconify()
            self.glass.geometry("%dx%d+%d+%d" % (px(W), px(self.H), gx, gy))
            self.win.geometry("%dx%d+%d+%d" % (px(W), px(self.H), gx, gy))
            _enable_acrylic(self.glass)
            _round_corners(self.glass)
            _round_corners(self.win)
            for it in self._hidden_items:
                try:
                    cv.itemconfigure(it, state="normal")
                except Exception:
                    pass
            self._hidden_items = []
            self.win.update_idletasks()
            if self.soul is not None:
                try:
                    self.soul.set_black_bg(False)
                except Exception:
                    pass
            self._place_soul()
            try:
                self.entry.focus_force()
            except Exception:
                pass
            if self._voice_pending_write:
                text, self._voice_pending_write = \
                    self._voice_pending_write, None
                self._draw_bubble(text)

    def _voice_ask(self, text):
        """语音一轮：思考 -> 分句播报，不弹文字气泡（记录照常留痕）。"""
        self._voice_busy = True
        self._pending_q = text
        try:
            answer = self.brain.ask(
                text, on_status=lambda s: self.q.put(("status", s)),
                voice_mode=True,
                on_wait=lambda: self.voice_mode and self._engine().speak(
                    "稍等，我这边有点忙。"))
            self.q.put(("voice_answer", answer or ""))
            if self.voice_mode and answer:
                self._engine().speak(answer)
        except Exception as e:
            msg = self._friendly_error(e)
            self.q.put(("voice_llm_error", msg))
            if self.voice_mode:
                try:
                    self._engine().speak(msg)
                except Exception:
                    pass
        finally:
            self._voice_busy = False
            self.q.put(("voice_state", "listening" if self.voice_mode else "off"))

    # ------------------------------------------------------------ 审批
    def approve(self, title, detail):
        """执行类工具的审批门：在工作线程里调用，弹窗等用户点头。"""
        import threading as _th
        ev = _th.Event()
        box = {"ok": False}
        self.q.put(("approve", (title, detail, ev, box)))
        if not ev.wait(300):
            return False
        return bool(box["ok"])

    def _show_approve(self, title, detail, ev, box):
        w = tk.Toplevel(self.root)
        w.title(self._t("approve_title"))
        w.attributes("-topmost", True)
        w.configure(bg=BODY)
        w.resizable(False, False)
        tk.Label(w, text=title, bg=BODY, fg=TEXT,
                 font=fnt(11, True)).pack(padx=16, pady=(14, 4), anchor="w")
        tk.Label(w, text=str(detail)[:600], bg=BODY, fg=SUB, font=fnt(10),
                 wraplength=px(420), justify="left").pack(
                     padx=16, pady=(0, 12), anchor="w")
        row = tk.Frame(w, bg=BODY)
        row.pack(padx=16, pady=(0, 14), anchor="e")

        def decide(ok):
            box["ok"] = ok
            ev.set()
            w.destroy()

        tk.Button(row, text=self._t("approve_no"), font=fnt(10), width=10,
                  command=lambda: decide(False)).pack(side="left", padx=(0, 8))
        tk.Button(row, text=self._t("approve_yes"), font=fnt(10, True), width=12,
                  command=lambda: decide(True)).pack(side="left")
        w.protocol("WM_DELETE_WINDOW", lambda: decide(False))
        w.lift()
        w.focus_force()

    # ------------------------------------------------------------ 事件
    def _poll(self):
        if time.time() - getattr(self, "_hb_ts", 0) > 2:
            self._hb_ts = time.time()
            watchdog.write_heartbeat()
        try:
            while True:
                kind, payload = self.q.get_nowait()
                if kind == "hotkey":
                    if payload == "voice":
                        self.toggle_voice()
                    elif getattr(self, "voice_mode", False):
                        self.toggle_voice_mode(False)
                    elif self.win.state() == "normal":
                        self.hide()
                    else:
                        self.show()
                elif kind == "status":
                    self.set_status(payload)
                elif kind == "voice_utterance":
                    if self.voice_mode and payload:
                        self.set_status(self._t("thinking"))
                        threading.Thread(target=self._voice_ask,
                                         args=(payload,), daemon=True).start()
                elif kind == "voice_answer":
                    self._append_history(getattr(self, "_pending_q", ""),
                                         payload or self._t("no_answer"))
                elif kind == "voice_state":
                    if payload == "listening" and self.voice_mode:
                        self.set_status("正在听")
                    elif payload == "speaking" and self.voice_mode:
                        self.set_status("回复中")
                    elif payload == "off" and not self.busy:
                        self.set_status("")
                elif kind == "voice_level":
                    if self.soul is not None and self.voice_mode:
                        self.soul.set_audio_level(payload)
                elif kind == "voice_llm_error":
                    # 模型临时故障：气泡简短人话，保持语音模式继续聆听
                    self.write(payload)
                    if self.voice_mode:
                        self.set_status("正在听")
                elif kind == "voice_error":
                    self.toggle_voice_mode(False)
                    self.set_status("出错")
                    _msg = str(payload)
                    if "{" in _msg or "HTTP" in _msg or "Traceback" in _msg:
                        _msg = "出错了，稍后再试。"
                    self.write("语音通话出错：%s" % _msg)
                elif kind == "answer":
                    self.busy = False
                    self._expr_schedule()
                    self._breath_start()
                    self.set_status("回复中")
                    self.write(payload or self._t("no_answer"))
                    self._append_history(getattr(self, "_pending_q", ""),
                                         payload or self._t("no_answer"))
                    if self.cfg.get("video_enabled", False) and self.player is not None:
                        self.player.play_random()
                    if self._reply_after is not None:
                        try:
                            self.root.after_cancel(self._reply_after)
                        except Exception:
                            pass
                    self._reply_after = self.root.after(
                        1800, self._settle_after_reply)
                elif kind == "error":
                    self.busy = False
                    self._expr_schedule()
                    self._breath_start()
                    self.set_status("出错")
                    self.write("出错了：%s" % payload)
                elif kind == "approve":
                    self._show_approve(*payload)
                elif kind == "hotkey_error":
                    self.set_status(payload)
                elif kind in ("hook_started", "hook_adopted",
                              "hook_restart", "hook_error"):
                    if not self.busy:
                        self.set_status("")
        except queue.Empty:
            pass
        self.root.after(100, self._poll)

    def run(self):
        self.root.mainloop()
