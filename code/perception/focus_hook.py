"""窗口焦点钩子：记录窗口焦点切换与标题变更的完整流水。

用 SetWinEventHook 订阅系统事件，写入 JSONL。全程只读，不注入任何进程，
不截图，不读取窗口内容——只记录"哪个进程的前台窗口、标题是什么、什么时候"。

存储策略：
  * 按天分文件：focus-YYYY-MM-DD.jsonl，跨零点自动切换
  * 缓冲写入：攒满 BUFFER_RECORDS 条或超过 BUFFER_SECONDS 秒才落盘，
    避免高频标题事件（进度条、下载、导出）造成的磁盘 IO 抖动
  * 自动清理：启动时与每次跨零点时，删除超过 KEEP_DAYS 天的日志

用法:
    python focus_hook.py                 # 常驻记录
    python focus_hook.py --selftest      # 自检：验证钩子链路，不写正式日志
    python focus_hook.py --data-dir DIR  # 指定数据目录
    python focus_hook.py --keep-days 7   # 保留天数，0 表示不清理
"""
import argparse
import ctypes
from ctypes import wintypes
import datetime
import json
import os
import re
import sys
import threading
import time

user32 = ctypes.WinDLL("user32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

EVENT_SYSTEM_FOREGROUND = 0x0003
EVENT_OBJECT_NAMECHANGE = 0x800C
EVENT_OBJECT_CREATE = 0x8000
OBJID_WINDOW = 0
WINEVENT_OUTOFCONTEXT = 0x0000
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000

BUFFER_RECORDS = 20          # 攒满这么多条就落盘
BUFFER_SECONDS = 5.0         # 或者隔这么久落盘一次
KEEP_DAYS = 7                # 默认保留天数

WINEVENTPROC = ctypes.WINFUNCTYPE(
    None, wintypes.HANDLE, wintypes.DWORD, wintypes.HWND,
    wintypes.LONG, wintypes.LONG, wintypes.DWORD, wintypes.DWORD)

user32.SetWinEventHook.restype = wintypes.HANDLE
user32.SetWinEventHook.argtypes = [
    wintypes.DWORD, wintypes.DWORD, wintypes.HMODULE, WINEVENTPROC,
    wintypes.DWORD, wintypes.DWORD, wintypes.DWORD]
user32.UnhookWinEvent.argtypes = [wintypes.HANDLE]
user32.GetWindowThreadProcessId.restype = wintypes.DWORD
user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
user32.GetWindowTextW.restype = ctypes.c_int
user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetClassNameW.restype = ctypes.c_int
user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
user32.GetForegroundWindow.restype = wintypes.HWND
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.PeekMessageW.restype = wintypes.BOOL
user32.PeekMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND,
                               wintypes.UINT, wintypes.UINT]
user32.TranslateMessage.argtypes = [ctypes.POINTER(wintypes.MSG)]
user32.DispatchMessageW.restype = ctypes.c_ssize_t
user32.DispatchMessageW.argtypes = [ctypes.POINTER(wintypes.MSG)]
user32.PostQuitMessage.argtypes = [ctypes.c_int]
user32.GetMessageW.restype = wintypes.BOOL
user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND,
                               wintypes.UINT, wintypes.UINT]
kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.QueryFullProcessImageNameW.restype = wintypes.BOOL
kernel32.QueryFullProcessImageNameW.argtypes = [
    wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)]
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CreateMutexW.restype = wintypes.HANDLE
kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.LPCWSTR]
kernel32.ReleaseMutex.argtypes = [wintypes.HANDLE]

ERROR_ALREADY_EXISTS = 183
MUTEX_NAME = "Local\\WBAgentFocusHook"   # 同一登录会话内只允许一个钩子
HEARTBEAT_FILE = "hook.heartbeat"
HEARTBEAT_SECONDS = 10.0

_pid_cache = {}


def _text(hwnd, fn):
    buf = ctypes.create_unicode_buffer(512)
    fn(hwnd, buf, 512)
    return buf.value


def proc_info(pid):
    """返回 (exe 全路径, 进程名)。失败返回 ('', '')。"""
    if pid in _pid_cache:
        return _pid_cache[pid]
    exe = ""
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if h:
        try:
            buf = ctypes.create_unicode_buffer(1024)
            size = wintypes.DWORD(1024)
            if kernel32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(size)):
                exe = buf.value
        finally:
            kernel32.CloseHandle(h)
    res = (exe, os.path.basename(exe) if exe else "")
    _pid_cache[pid] = res
    return res


def describe(hwnd):
    """采集一个窗口的快照信息。"""
    if not hwnd:
        return None
    pid = wintypes.DWORD(0)
    user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    exe, name = proc_info(pid.value)
    return {
        "hwnd": int(hwnd),
        "pid": int(pid.value),
        "proc": name,
        "exe": exe,
        "title": _text(hwnd, user32.GetWindowTextW),
        "class": _text(hwnd, user32.GetClassNameW),
        "visible": bool(user32.IsWindowVisible(hwnd)),
    }


class Recorder:
    """按天分文件 + 缓冲写入 + 过期清理。

    写入和落盘可能分别发生在钩子回调线程与刷盘线程，用一把锁串行化。
    """

    def __init__(self, data_dir, prefix="focus", keep_days=KEEP_DAYS):
        self.data_dir = data_dir
        self.prefix = prefix
        self.keep_days = keep_days
        self.lock = threading.Lock()
        self.fh = None
        self.day = None
        self.path = None
        self.buf = []
        self.last_flush = 0.0
        self.last = None
        self.count = 0
        self.dropped = 0
        self.purged = 0
        self._pause_checked_at = 0.0
        self._paused = False
        os.makedirs(data_dir, exist_ok=True)
        self._rotate_if_needed()
        self.purge_old()

    # ------------------------------------------------------------ 存储
    def _path_for(self, day):
        return os.path.join(self.data_dir, "%s-%s.jsonl" % (self.prefix, day))

    def _rotate_if_needed(self):
        day = datetime.date.today().isoformat()
        if self.fh is not None and self.day == day:
            return False
        # 跨零点：先把缓冲里属于昨天的刷掉，再切文件
        if self.fh is not None:
            self._flush_to(self.fh)
            try:
                self.fh.close()
            except Exception:
                pass
        self.day = day
        self.path = self._path_for(day)
        self.fh = open(self.path, "a", encoding="utf-8")
        if self.last_flush:
            self.purge_old()   # 跨零点时顺手清理过期文件
        return True

    def _flush_to(self, fh):
        if not self.buf:
            return
        try:
            fh.write("\n".join(self.buf) + "\n")
            fh.flush()
        except Exception:
            pass
        self.buf = []

    def flush(self):
        with self.lock:
            self._rotate_if_needed()
            self._flush_to(self.fh)
            self.last_flush = time.time()

    def tick(self):
        """由刷盘线程定期调用，保证低频事件也能及时落盘。"""
        try:
            self.flush()
        except Exception:
            pass

    def purge_old(self):
        """删除超过 keep_days 天的日志文件。"""
        if self.keep_days <= 0:
            return
        cutoff = datetime.date.today() - datetime.timedelta(days=self.keep_days)
        pat = re.compile(r"^%s-(\d{4}-\d{2}-\d{2})\.jsonl$" % re.escape(self.prefix))
        try:
            names = os.listdir(self.data_dir)
        except Exception:
            return
        for n in names:
            m = pat.match(n)
            if not m:
                continue
            try:
                d = datetime.date.fromisoformat(m.group(1))
            except Exception:
                continue
            if d < cutoff:
                try:
                    os.remove(os.path.join(self.data_dir, n))
                    self.purged += 1
                except Exception:
                    pass

    # ------------------------------------------------------------ 写入
    def _collection_paused(self):
        now = time.time()
        if now - self._pause_checked_at >= 2.0:
            self._pause_checked_at = now
            self._paused = os.path.exists(
                os.path.join(self.data_dir, "collection_paused"))
        return self._paused

    def write(self, kind, info, extra=None):
        if not info or self._collection_paused():
            if info:
                self.dropped += 1
            return
        rec = {"t": round(time.time(), 3),
               "iso": datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
               "ev": kind}
        rec.update(info)
        if extra:
            rec.update(extra)
        with self.lock:
            self.buf.append(json.dumps(rec, ensure_ascii=False))
            self.count += 1
            need_flush = len(self.buf) >= BUFFER_RECORDS
        if need_flush:
            self.flush()

    # ------------------------------------------------------------ 事件
    def on_foreground(self, hwnd):
        info = describe(hwnd)
        if not info:
            return
        if not info["visible"] and not info["title"]:
            self.dropped += 1
            return
        key = (info["hwnd"], info["title"])
        if key == self.last:
            return
        self.last = key
        self.write("focus", info)

    def on_namechange(self, hwnd):
        info = describe(hwnd)
        if not info or not info["title"]:
            return
        fg = user32.GetForegroundWindow()
        if int(hwnd) != int(fg):
            return
        key = (info["hwnd"], info["title"])
        if key == self.last:
            return
        self.last = key
        self.write("title", info)

    def on_create(self, hwnd):
        info = describe(hwnd)
        if info:
            self.write("create", info)

    def close(self):
        try:
            self.flush()
        except Exception:
            pass
        try:
            if self.fh:
                self.fh.close()
        except Exception:
            pass


def _acquire_single_instance():
    """抢命名互斥量。已被占用说明另一个钩子在跑，返回 None。"""
    h = kernel32.CreateMutexW(None, True, MUTEX_NAME)
    if not h:
        return None
    if ctypes.get_last_error() == ERROR_ALREADY_EXISTS:
        kernel32.CloseHandle(h)
        return None
    return h


def _write_heartbeat(data_dir):
    """写心跳时间戳，外部靠它判断钩子是否真的还活着（比 pid 可靠）。"""
    try:
        p = os.path.join(data_dir, HEARTBEAT_FILE)
        with open(p, "w", encoding="utf-8") as f:
            f.write("%.0f" % time.time())
    except Exception:
        pass


def run(data_dir, selftest=False, keep_days=KEEP_DAYS):
    os.makedirs(data_dir, exist_ok=True)
    pid_file = os.path.join(data_dir, "hook.pid")
    mutex = None
    if not selftest:
        mutex = _acquire_single_instance()
        if mutex is None:
            print("[hook] 已有钩子在运行，本次退出", flush=True)
            sys.exit(3)
        try:
            with open(pid_file, "w", encoding="utf-8") as f:
                f.write(str(os.getpid()))
        except Exception:
            pass
        _write_heartbeat(data_dir)
    rec = Recorder(data_dir, prefix="selftest" if selftest else "focus",
                   keep_days=keep_days)

    hooks = []
    callbacks = []  # 必须持有引用，否则 WINEVENTPROC 会被 GC，钩子静默失效

    def make_cb(kind):
        def cb(hWinEventHook, event, hwnd, idObject, idChild, idThread, dwms):
            try:
                if kind == "focus":
                    rec.on_foreground(hwnd)
                elif kind == "title":
                    if idObject == OBJID_WINDOW and idChild == 0:
                        rec.on_namechange(hwnd)
                elif kind == "create":
                    if idObject == OBJID_WINDOW and idChild == 0:
                        rec.on_create(hwnd)
            except Exception as ex:
                rec.write("error", {"hwnd": int(hwnd or 0)},
                          {"err": "%s: %s" % (type(ex).__name__, ex)})
        return WINEVENTPROC(cb)

    events = [(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, "focus"),
              (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, "title")]
    if selftest:
        events.append((EVENT_OBJECT_CREATE, EVENT_OBJECT_CREATE, "create"))

    for lo, hi, kind in events:
        cb = make_cb(kind)
        callbacks.append(cb)
        h = user32.SetWinEventHook(lo, hi, None, cb, 0, 0, WINEVENT_OUTOFCONTEXT)
        if not h:
            raise ctypes.WinError(ctypes.get_last_error())
        hooks.append(h)

    start = describe(user32.GetForegroundWindow())
    rec.write("start", start or {"hwnd": 0}, {"pid_self": os.getpid()})
    rec.flush()   # 启动记录立即落盘，方便外部确认钩子活着

    print("[hook] 已启动 pid=%d" % os.getpid(), flush=True)
    print("[hook] 日志: %s" % rec.path, flush=True)
    print("[hook] 策略: 按天分文件 | 缓冲 %d 条或 %.0f 秒 | 保留 %d 天" % (
        BUFFER_RECORDS, BUFFER_SECONDS, keep_days), flush=True)
    print("[hook] 启动时前台窗口: %s | %s" % (
        (start or {}).get("proc", "?"), (start or {}).get("title", "")[:60]), flush=True)
    print("[hook] 已订阅事件: %s" % ", ".join(k for _, _, k in events), flush=True)
    if rec.purged:
        print("[hook] 已清理过期日志 %d 个" % rec.purged, flush=True)

    msg = wintypes.MSG()
    stop = threading.Event()

    def flusher():
        """刷盘线程：每 BUFFER_SECONDS 秒把缓冲区落盘一次。

        注意：不能改用 MsgWaitForMultipleObjects + PeekMessage 的循环，
        实测那样会收不到 WinEvent 回调（OUTOFCONTEXT 依赖 GetMessage）。
        """
        last_hb = 0.0
        while not stop.wait(BUFFER_SECONDS):
            rec.tick()
            if not selftest and (time.time() - last_hb) >= HEARTBEAT_SECONDS:
                _write_heartbeat(data_dir)
                last_hb = time.time()

    th = threading.Thread(target=flusher, name="flusher", daemon=True)
    th.start()

    try:
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            pass
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
        for h in hooks:
            user32.UnhookWinEvent(h)
        rec.close()
        if not selftest:
            try:
                if os.path.exists(pid_file):
                    os.remove(pid_file)
            except Exception:
                pass
            if mutex:
                kernel32.ReleaseMutex(mutex)
                kernel32.CloseHandle(mutex)
        print("[hook] 退出，已记录 %d 条" % rec.count, flush=True)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir", default=os.path.expandvars(r"%USERPROFILE%\.wbagent\perception"))
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--keep-days", type=int, default=KEEP_DAYS,
                    help="保留多少天的日志，0 表示不清理（默认 7）")
    a = ap.parse_args()
    run(a.data_dir, a.selftest, a.keep_days)
