"""开机会话：一次开机 = 一段新对话。

- 本次开机的对话存 ~/.wbagent/sessions/<开机时刻>.jsonl，唤醒时注入上下文，
  管家记得这次开机聊过什么。
- 上次及更早开机的对话留在同目录，界面「历史对话」里按开机分组查看，
  不再注入上下文（需要时管家可用 read_file 读）。
- 管家进程重启但没关机：开机时刻不变，仍是同一会话，接着聊。
"""
import ctypes
import datetime
import json
import os
import time

import config

SESSIONS_DIR = os.path.join(config.AGENT_DIR, "sessions")
LEGACY_HISTORY = os.path.join(config.AGENT_DIR, "history.jsonl")


def boot_epoch():
    """本次开机时刻（epoch 秒）。GetTickCount64 是开机以来毫秒数。"""
    try:
        uptime_ms = ctypes.windll.kernel32.GetTickCount64()
        return time.time() - uptime_ms / 1000.0
    except Exception:
        return time.time()


def boot_id(epoch=None):
    dt = datetime.datetime.fromtimestamp(epoch or boot_epoch())
    return dt.strftime("%Y%m%d_%H%M")


def boot_session_id(epoch=None):
    """开机会话判定（与 Rust 脑子同一标记文件 boot_session.json）：
    同一次开机内重启 Core 沿用同一 session_id；电脑重启后开机
    时刻跳变 → 新会话，旧对话只进历史、不注入上下文。"""
    epoch = boot_epoch() if epoch is None else epoch
    marker = os.path.join(config.AGENT_DIR, "boot_session.json")
    try:
        with open(marker, encoding="utf-8") as f:
            v = json.load(f)
        if abs(epoch - float(v["boot_epoch"])) < 180 and v.get("session_id"):
            return str(v["session_id"])
    except Exception:
        pass
    sid = boot_id(epoch)
    try:
        os.makedirs(config.AGENT_DIR, exist_ok=True)
        with open(marker, "w", encoding="utf-8") as f:
            json.dump({"boot_epoch": epoch, "session_id": sid}, f)
    except Exception:
        pass
    return sid


def current_path():
    return os.path.join(SESSIONS_DIR, boot_session_id() + ".jsonl")


def _migrate_legacy():
    """旧 history.jsonl 一次性迁成 legacy 会话，不丢记录。"""
    try:
        if os.path.isfile(LEGACY_HISTORY):
            os.makedirs(SESSIONS_DIR, exist_ok=True)
            dst = os.path.join(SESSIONS_DIR, "legacy.jsonl")
            if not os.path.exists(dst):
                os.replace(LEGACY_HISTORY, dst)
            else:
                os.remove(LEGACY_HISTORY)
    except Exception:
        pass


def append_turn(q, a):
    try:
        _migrate_legacy()
        os.makedirs(SESSIONS_DIR, exist_ok=True)
        rec = {"ts": datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
               "q": q, "a": a}
        with open(current_path(), "a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    except Exception:
        pass


def read_session(path):
    records = []
    try:
        with open(path, encoding="utf-8") as f:
            for line in f:
                try:
                    records.append(json.loads(line))
                except Exception:
                    pass
    except Exception:
        pass
    return records


def current_messages(max_turns=20, max_chars=2000):
    """本次开机对话转成 messages，注入上下文用。"""
    records = read_session(current_path())[-max_turns:]
    msgs = []
    for r in records:
        if r.get("q"):
            msgs.append({"role": "user", "content": str(r["q"])[:max_chars]})
        if r.get("a"):
            msgs.append({"role": "assistant", "content": str(r["a"])[:max_chars]})
    return msgs


def list_sessions():
    """[(session_id, path, records)]，最新在前；当前会话排第一。"""
    _migrate_legacy()
    out = []
    try:
        names = sorted(os.listdir(SESSIONS_DIR), reverse=True)
    except Exception:
        names = []
    cur = os.path.basename(current_path())
    names.sort(key=lambda n: (n != cur, n), reverse=False)
    # 当前会话置顶，其余按名字倒序（新在前）
    rest = sorted([n for n in names if n != cur], reverse=True)
    for name in ([cur] if cur in names else []) + rest:
        if name.endswith(".jsonl"):
            path = os.path.join(SESSIONS_DIR, name)
            out.append((name[:-6], path, read_session(path)))
    return out


def session_label(sid):
    if sid == boot_session_id():
        return "本次开机"
    if sid == "legacy":
        return "更早的历史"
    try:
        dt = datetime.datetime.strptime(sid, "%Y%m%d_%H%M")
        return dt.strftime("%m月%d日 %H:%M 开机")
    except Exception:
        return sid
