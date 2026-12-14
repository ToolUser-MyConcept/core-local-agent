# -*- coding: utf-8 -*-
"""WebView2 宿主管家灵魂动效，并把 Agent 状态桥接到页面 API。"""
import json
import os
import subprocess
import threading
import time
import datetime
import ctypes
import ctypes.wintypes as wt

HERE = os.path.dirname(os.path.abspath(__file__))
SOUL_DIR = os.path.join(HERE, "assets", "soul")
VIEWER = os.path.join(SOUL_DIR, "computer_soul_voice_ui.html")
HOST_EXE = os.path.join(HERE, "assets", "live2d", "host", "host.exe")

STATES = {"idle", "listening", "thinking", "speaking"}
# 与面板 MAGIC 色键一致：页面以此色为底，宿主窗口色键透掉后露出 acrylic
KEY_COLORREF = 0x332A2A  # RGB #2A2A33 的 COLORREF(BGR)，深色亚克力色键
STATE_PATH = os.path.join(
    os.environ.get("USERPROFILE", os.path.expanduser("~")),
    ".wbagent", "soul_state.txt")


def available():
    return os.path.isfile(HOST_EXE) and os.path.isfile(VIEWER)


class SoulWebHost:
    """一个无边框 WebView2 子窗口，承载原始 Three.js 灵魂页面。"""

    def __init__(self):
        self.proc = None
        self.ready = False
        self._lock = threading.Lock()
        self._state = "idle"
        self._black_bg = False
        self._mic = False
        self._sync_generation = 0
        self._persist_state()

    def start_proc(self, x, y, w, h):
        if self.proc is not None and self.proc.poll() is None:
            return True
        if not available():
            return False
        try:
            subprocess.run(["taskkill", "/IM", "host.exe", "/F"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           creationflags=0x08000000, timeout=5)
        except Exception:
            pass
        try:
            self.proc = subprocess.Popen(
                [HOST_EXE, str(int(x)), str(int(y)), str(int(w)), str(int(h)),
                 VIEWER, VIEWER, "0", "0"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, cwd=os.path.dirname(HOST_EXE),
                creationflags=0x08000000)
        except Exception:
            self.proc = None
            return False
        self.ready = False
        threading.Thread(target=self._pump, daemon=True).start()
        return True

    def _pump(self):
        try:
            for line in self.proc.stdout:
                text = line.decode("utf-8", "replace").strip()
                if text.startswith("READY"):
                    self.ready = True
                    self._persist_state()
                    self._send("start")
                    self._schedule_sync()
                    self._schedule_transparency()
                elif text.startswith("ERR"):
                    print("[soul] %s" % text)
        except Exception:
            pass

    def _send(self, line):
        proc = self.proc
        if proc is None or proc.poll() is not None or proc.stdin is None:
            return
        try:
            with self._lock:
                proc.stdin.write((line + "\n").encode("utf-8"))
                proc.stdin.flush()
        except Exception:
            pass

    def _js(self, code):
        self._send("js " + code.replace("\r", " ").replace("\n", " "))

    def _sync_code(self):
        state = json.dumps(self._state)
        mic = "true" if self._mic else "false"
        bg = ""
        if self._black_bg:
            bg = ("[document.documentElement,document.body,"
                  "document.getElementById('canvas-container')]"
                  ".forEach(e=>{if(e)e.style.setProperty("
                  "'background','#000000','important')});")
        else:
            bg = ("[document.documentElement,document.body,"
                  "document.getElementById('canvas-container')]"
                  ".forEach(e=>{if(e)e.style.removeProperty('background')});")
        tpl = ("(()=>{const a=window.ComputerSoulAgent;if(!a)return;"
               "a.setTransparentMode(%s);" + bg + "a.setState(%s);"
               "if(a.setMicEnabled)a.setMicEnabled(%s);})()")
        return tpl % ("true" if self._black_bg else "false", state, mic)

    def _schedule_sync(self):
        self._sync_generation += 1
        generation = self._sync_generation

        def worker():
            for delay in (0.35, 1.0, 2.2):
                time.sleep(delay)
                if generation != self._sync_generation:
                    return
                if not self.ready or self.proc is None:
                    return
                self._js(self._sync_code())

        threading.Thread(target=worker, daemon=True).start()

    def _apply_transparency(self):
        """给宿主及 WebView 子窗上色键透明；宿主接收拖拽鼠标且不抢焦点。"""
        proc = self.proc
        if proc is None or proc.poll() is not None:
            return
        u = ctypes.windll.user32
        targets = []

        @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
        def collect(hwnd, _lp):
            pid = wt.DWORD()
            u.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            cls = ctypes.create_unicode_buffer(128)
            u.GetClassNameW(hwnd, cls, 128)
            if pid.value == proc.pid and cls.value == "L2DHostWnd":
                targets.append(hwnd)
                kids = []

                @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
                def collect_kid(h, _l):
                    # 只给 D3D 合成窗上色键：Chrome 子窗上 layered 会黑屏，
                    # 且 WebView2 内容本就透不掉，底色与毛玻璃同色融合即可
                    kcls = ctypes.create_unicode_buffer(128)
                    u.GetClassNameW(h, kcls, 128)
                    if kcls.value == "Intermediate D3D Window":
                        kids.append(h)
                    return True

                u.EnumChildWindows(hwnd, collect_kid, 0)
                targets.extend(kids)
            return True

        try:
            u.EnumWindows(collect, 0)
            # 宿主被 SetParent 到面板后不再是顶层窗，再扫一遍子窗
            if not targets:
                tops = []

                @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
                def collect_top(hwnd, _lp):
                    tops.append(hwnd)
                    return True

                u.EnumWindows(collect_top, 0)
                for top in tops:
                    u.EnumChildWindows(top, collect, 0)
                    if targets:
                        break
            for hwnd in targets:
                ex = u.GetWindowLongW(hwnd, -20)
                # 宿主窗去掉鼠标穿透(0x20)让拖拽事件进 WebView，加 NOACTIVATE(0x08000000) 不抢焦点；
                # D3D 子窗保留穿透，事件落到 Chrome widget
                cls = ctypes.create_unicode_buffer(128)
                u.GetClassNameW(hwnd, cls, 128)
                if cls.value == "L2DHostWnd":
                    ex = (ex | 0x00080000 | 0x08000000) & ~0x00000020
                else:
                    ex = ex | 0x00080000 | 0x00000020
                u.SetWindowLongW(hwnd, -20, ex)
                if cls.value == "L2DHostWnd":
                    # 宿主窗不设色键：色键像素点击穿透，拖拽/点击会漏到下层窗口
                    u.SetLayeredWindowAttributes(hwnd, 0, 255, 0x2)
                else:
                    u.SetLayeredWindowAttributes(hwnd, KEY_COLORREF, 255, 0x1)
        except Exception:
            pass

    def _schedule_transparency(self):
        def worker():
            for delay in (0.2, 0.8, 2.0):
                time.sleep(delay)
                self._apply_transparency()

        threading.Thread(target=worker, daemon=True).start()

    def move(self, x, y, w, h):
        if self.proc is None or self.proc.poll() is not None:
            self.start_proc(x, y, w, h)
        else:
            self._send("move %d %d %d %d" % (
                int(x), int(y), int(w), int(h)))

    def set_parent(self, hwnd):
        if self.proc is None or self.proc.poll() is not None:
            return False
        self._send("parent %d" % int(hwnd))
        return True

    def show(self):
        self._send("show")
        self._send("top")
        self._schedule_transparency()
        if self.ready:
            self._js(self._sync_code())

    def hide(self):
        self._send("hide")

    def raise_top(self):
        self._send("top")

    def set_black_bg(self, on):
        self._black_bg = bool(on)
        self._js(self._sync_code())
        self._schedule_sync()

    def set_state(self, state):
        if state not in STATES:
            return
        self._state = state
        self._mic = state == "listening"
        self._persist_state()
        if self.ready:
            self._js(self._sync_code())

    def _persist_state(self):
        try:
            os.makedirs(os.path.dirname(STATE_PATH), exist_ok=True)
            with open(STATE_PATH, "w", encoding="utf-8") as f:
                f.write("state = %s\n" % self._state)
                f.write("mic = %s\n" % ("on" if self._mic else "off"))
                f.write("webview_ready = %s\n" % ("yes" if self.ready else "no"))
                f.write("updated = %s\n" % datetime.datetime.now().strftime(
                    "%Y-%m-%d %H:%M:%S"))
        except Exception:
            pass

    def set_audio_level(self, level):
        if level is None:
            self._js("window.ComputerSoulAgent&&"
                     "window.ComputerSoulAgent.setAudioLevel(null)")
            return
        level = max(0.0, min(1.0, float(level)))
        self._js("window.ComputerSoulAgent&&"
                 "window.ComputerSoulAgent.setAudioLevel(%.4f)" % level)

    def set_mic_enabled(self, enabled):
        self._mic = bool(enabled)
        if self.ready:
            self._js("window.ComputerSoulAgent&&"
                     "window.ComputerSoulAgent.setMicEnabled(%s)"
                     % ("true" if self._mic else "false"))

    def quit(self):
        self._send("quit")
        proc = self.proc
        self.proc = None
        self.ready = False
        if proc is not None:
            try:
                proc.wait(timeout=2)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass
