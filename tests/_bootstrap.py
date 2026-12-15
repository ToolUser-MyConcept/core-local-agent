"""测试引导：定位 Core 源码、注入假活动读取器、隔离真实数据。

测试绝不碰真实 config / 记忆 / 审计日志：所有落盘路径在各测试里
重定向到临时目录。CORE_SRC 环境变量可覆盖源码位置（本地调试用）。
"""
import datetime
import os
import pathlib
import sys
import types

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC = pathlib.Path(os.environ.get("CORE_SRC", ROOT / "code" / "agent"))
if str(SRC) not in sys.path:
    sys.path.insert(0, str(SRC))

NOW = datetime.datetime(2026, 12, 14, 20, 0, 0)
EP = NOW.timestamp()
FAKE_SECRET = "sk-" + "1234567890abcdef1234"

fake_reader = types.ModuleType("context_reader")
fake_reader.read_focus = lambda limit=None, since_ep=0: ([{
    "ev": "focus", "t": EP - 60, "time": "2026-12-14 19:59:00",
    "proc": "Code.exe", "title": "api_key=" + FAKE_SECRET,
}], None)
fake_reader.read_recent = lambda limit=None: ([{
    "t": EP - 50, "time": "2026-12-14 19:59:10",
    "target": r"D:\x\password=hunter2secret.txt",
}], None)
fake_reader.read_codex = lambda limit=None: ([{
    "t": EP - 40, "time": "2026-12-14 19:59:20", "cwd": r"D:\work",
    "first": "Bearer " + "abcdefghijklmnopqrstuvwxyz",
}], None)
fake_reader.read_ps_history = lambda limit=None: ([{
    "t": EP - 30, "cmd": "curl https://x.test/?token=" + "supersecretvalue",
}], None)
sys.modules.setdefault("context_reader", fake_reader)

# computer.py 顶层取 ctypes.windll（Windows 专有）；非 Windows 上给个空壳，
# 让纯逻辑测试能导入。PC 上走真实 windll。
import ctypes as _ctypes
if not hasattr(_ctypes, "windll"):
    class _FakeDLL:
        def __getattr__(self, name):
            return lambda *a, **k: 0
    _ctypes.windll = types.SimpleNamespace(user32=_FakeDLL(),
                                           kernel32=_FakeDLL())
    _ctypes.WINFUNCTYPE = _ctypes.CFUNCTYPE

CFG = {"permission_mode": "approve", "provider": "compatible",
       "api_key": "fake", "model": "m",
       "base_url": "https://example.invalid/v1"}


def isolate(tmpdir):
    """把审计/预算/候选/采集暂停等落盘路径指到临时目录。"""
    import budget
    import candidates
    import executor
    import privacy
    import service as _service
    tmp = pathlib.Path(tmpdir)
    executor.AUDIT_PATH = str(tmp / "audit.log")
    budget.STATE_PATH = str(tmp / "budget.json")
    candidates.CANDIDATE_DIR = str(tmp / "待审核")
    candidates.CANDIDATE_PATH = str(tmp / "待审核" / "candidates.jsonl")
    privacy.PAUSE_FILE = str(tmp / "collection_paused")
    _service.VOICE_LOG_PATH = str(tmp / "voice.log")
    return tmp
