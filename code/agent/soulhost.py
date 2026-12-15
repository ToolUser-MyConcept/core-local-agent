# -*- coding: utf-8 -*-
"""旧 C# WebView2 动效宿主已退役（v2 第三阶段）。

能量球动效已在 Tauri 窗口内以 iframe 嵌入（frontend/public/orb），
不再需要独立 host.exe。本模块保留同名无操作桩，仅为 v1 tkinter UI
的导入兼容；所有方法均为 no-op。
"""
STATES = {"idle", "listening", "thinking", "speaking"}


def available():
    return False


class SoulWebHost:
    """退役桩：不启动任何进程。"""

    def __init__(self):
        self.proc = None
        self.ready = False

    def start_proc(self, x, y, w, h):
        return False

    def set_parent(self, hwnd):
        pass

    def move(self, x, y, w, h):
        pass

    def show(self):
        pass

    def hide(self):
        pass

    def raise_top(self):
        pass

    def set_state(self, state):
        pass

    def set_black_bg(self, on):
        pass

    def set_audio_level(self, level):
        pass

    def quit(self):
        pass
