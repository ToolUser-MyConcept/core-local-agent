"""统一上下文读取器：汇总本机所有活动痕迹。

设计原则：
  * 只读。不修改任何数据源。
  * 时间深度不设上限——取每个数据源本机实际保留的全部记录，
    由调用方用 --since / --limit 按需截取。
  * 单个数据源失败不影响其他源。

数据源：
  focus      焦点钩子流水（focus_hook.py 写入）
  recent     %APPDATA%\\Microsoft\\Windows\\Recent 下的 .lnk
  jumplist   Recent\\AutomaticDestinations（按程序分组的最近文件）
  userassist 注册表 UserAssist（运行次数 / 停留时长 / 最后运行）
  ps_history PowerShell 历史
  codex      Codex 会话记录（AI 编程会话，相当于"编辑器记录"）
"""
import argparse
import ctypes
import datetime
import json
import os
import re
import struct
import sys
import winreg

APPDATA = os.environ.get("APPDATA", "")
LOCALAPPDATA = os.environ.get("LOCALAPPDATA", "")
USERPROFILE = os.environ.get("USERPROFILE", "")
DATA_DIR = os.path.join(USERPROFILE, ".wbagent", "perception")

STR_PATH = re.compile(r'[A-Za-z]:\\[^\x00-\x1f"<>|]{2,200}')


def extract_paths(data):
    """从二进制里扫出 Windows 路径（UTF-16LE 与 ASCII/UTF-8 两种编码都试）。"""
    found = []
    for off in (0, 1):
        try:
            txt = data[off:].decode("utf-16-le", "ignore")
        except Exception:
            continue
        for m in STR_PATH.finditer(txt):
            found.append(m.group(0))
    try:
        for m in STR_PATH.finditer(data.decode("latin-1")):
            s = m.group(0)
            try:
                s = s.encode("latin-1").decode("utf-8")
            except Exception:
                pass
            found.append(s)
    except Exception:
        pass
    return found


def ts_str(epoch):
    try:
        return datetime.datetime.fromtimestamp(float(epoch)).strftime("%Y-%m-%d %H:%M:%S")
    except Exception:
        return None


def filetime_to_epoch(ft):
    if not ft or ft <= 0:
        return None
    return (ft - 116444736000000000) / 10_000_000


# ---------------------------------------------------------------- focus
FOCUS_RE = re.compile(r"^focus-(\d{4}-\d{2}-\d{2})\.jsonl$")


def focus_files(since_ep=None):
    """列出所有焦点日志文件（新的按天文件 + 旧的 focus.jsonl），新的在前。

    给了 since_ep 时按文件日期剪枝，避免为了查"最近一小时"去扫全部历史。
    """
    if not os.path.isdir(DATA_DIR):
        return []
    files = []
    try:
        names = os.listdir(DATA_DIR)
    except Exception:
        return []
    for n in names:
        if FOCUS_RE.match(n):
            files.append(os.path.join(DATA_DIR, n))
    files.sort(reverse=True)
    if since_ep:
        floor = datetime.datetime.fromtimestamp(since_ep).date() - datetime.timedelta(days=1)
        pruned = []
        for p in files:
            m = FOCUS_RE.match(os.path.basename(p))
            try:
                d = datetime.date.fromisoformat(m.group(1))
            except Exception:
                pruned.append(p)
                continue
            if d >= floor:
                pruned.append(p)
        files = pruned
    legacy = os.path.join(DATA_DIR, "focus.jsonl")
    if os.path.exists(legacy):
        files.append(legacy)
    return files


def read_focus(limit=None, since_ep=None):
    out = []
    files = focus_files(since_ep)
    if not files:
        return out, "未找到焦点日志（%s）" % DATA_DIR
    for p in files:
        try:
            with open(p, "r", encoding="utf-8", errors="replace") as f:
                for line in f:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        r = json.loads(line)
                    except Exception:
                        continue
                    out.append({"src": "focus", "t": r.get("t"), "time": ts_str(r.get("t")),
                                "ev": r.get("ev"), "proc": r.get("proc"),
                                "title": r.get("title"), "exe": r.get("exe")})
        except Exception:
            continue
    out.sort(key=lambda x: x.get("t") or 0, reverse=True)
    if limit:
        out = out[:limit]
    return out, None


# ---------------------------------------------------------------- recent
def _lnk_target(path):
    try:
        with open(path, "rb") as f:
            data = f.read(262144)
    except Exception:
        return ""
    best = ""
    for s in extract_paths(data):
        s = s.strip()
        if len(s) > len(best):
            best = s
    return best


def read_recent(limit=None, since_ep=None):
    out = []
    d = os.path.join(APPDATA, "Microsoft", "Windows", "Recent")
    if not os.path.isdir(d):
        return out, "目录不存在: %s" % d
    for name in os.listdir(d):
        if not name.lower().endswith(".lnk"):
            continue
        p = os.path.join(d, name)
        try:
            st = os.stat(p)
        except Exception:
            continue
        out.append({"src": "recent", "t": st.st_mtime, "time": ts_str(st.st_mtime),
                    "name": name[:-4], "target": _lnk_target(p)})
    out.sort(key=lambda x: x["t"], reverse=True)
    if limit:
        out = out[:limit]
    return out, None


# ---------------------------------------------------------------- jump lists
JUMPLIST_APPS = {
    "5f7b5f1e01b83767": "explorer.exe", "f01b4d95cf55d32a": "未知(浏览器)",
    "9f5c7755804b850a": "未知", "1c7a9be1b15a03ba": "未知",
}


def read_jumplist(limit=None, since_ep=None):
    out = []
    d = os.path.join(APPDATA, "Microsoft", "Windows", "Recent", "AutomaticDestinations")
    if not os.path.isdir(d):
        return out, "目录不存在: %s" % d
    for name in os.listdir(d):
        p = os.path.join(d, name)
        try:
            st = os.stat(p)
            with open(p, "rb") as f:
                data = f.read(1048576)
        except Exception:
            continue
        appid = name.split(".")[0]
        paths, exes = [], []
        for s in extract_paths(data):
            s = s.strip()
            if len(s) < 6:
                continue
            if s.lower().endswith(".exe"):
                exes.append(s)
            else:
                paths.append(s)
        seen, uniq = set(), []
        for s in paths:
            if s not in seen:
                seen.add(s)
                uniq.append(s)
        out.append({"src": "jumplist", "t": st.st_mtime, "time": ts_str(st.st_mtime),
                    "appid": appid,
                    "app": JUMPLIST_APPS.get(appid, (exes[0].split("\\")[-1] if exes else "未知")),
                    "items": uniq[:20], "count": len(uniq)})
    out.sort(key=lambda x: x["t"], reverse=True)
    if limit:
        out = out[:limit]
    return out, None


# ---------------------------------------------------------------- userassist
def _rot13(s):
    r = []
    for ch in s:
        o = ord(ch)
        if 65 <= o <= 90:
            r.append(chr((o - 65 + 13) % 26 + 65))
        elif 97 <= o <= 122:
            r.append(chr((o - 97 + 13) % 26 + 97))
        else:
            r.append(ch)
    return "".join(r)


def read_userassist(limit=None, since_ep=None):
    out = []
    base = r"Software\Microsoft\Windows\CurrentVersion\Explorer\UserAssist"
    try:
        k = winreg.OpenKey(winreg.HKEY_CURRENT_USER, base)
    except OSError as e:
        return out, "无法打开注册表: %s" % e
    try:
        i = 0
        while True:
            try:
                guid = winreg.EnumKey(k, i)
            except OSError:
                break
            i += 1
            try:
                ck = winreg.OpenKey(k, guid + r"\Count")
            except OSError:
                continue
            j = 0
            while True:
                try:
                    name, data, _ = winreg.EnumValue(ck, j)
                except OSError:
                    break
                j += 1
                rec = {"src": "userassist", "name": _rot13(name), "guid": guid}
                if isinstance(data, bytes) and len(data) >= 68:
                    try:
                        run_count = struct.unpack_from("<I", data, 4)[0]
                        focus_ms = struct.unpack_from("<I", data, 12)[0]
                        ft = struct.unpack_from("<Q", data, 60)[0]
                        ep = filetime_to_epoch(ft)
                        rec.update({"runs": run_count, "focus_ms": focus_ms,
                                    "focus_min": round(focus_ms / 60000.0, 1),
                                    "t": ep, "time": ts_str(ep) if ep else None})
                    except Exception as e:
                        rec["parse_error"] = str(e)
                out.append(rec)
            winreg.CloseKey(ck)
    finally:
        winreg.CloseKey(k)
    out.sort(key=lambda x: x.get("t") or 0, reverse=True)
    if limit:
        out = out[:limit]
    return out, None


# ---------------------------------------------------------------- ps history
def read_ps_history(limit=None, since_ep=None):
    out = []
    p = os.path.join(APPDATA, "Microsoft", "Windows", "PowerShell",
                     "PSReadLine", "ConsoleHost_history.txt")
    if not os.path.exists(p):
        return out, "未找到 %s" % p
    try:
        st = os.stat(p)
    except Exception:
        return out, "无法读取"
    lines = []
    with open(p, "r", encoding="utf-8", errors="replace") as f:
        lines = [l.rstrip("\n") for l in f if l.strip()]
    for idx, cmd in enumerate(lines):
        out.append({"src": "ps_history", "t": st.st_mtime, "time": ts_str(st.st_mtime),
                    "seq": idx + 1, "cmd": cmd})
    if limit:
        out = out[-limit:]
    return out, None


# ---------------------------------------------------------------- codex sessions
ROLLOUT_RE = re.compile(r"rollout-(\d{4})-(\d{2})-(\d{2})T(\d{2})-(\d{2})-(\d{2})")
ISO_TS = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}")


def _find_key(obj, key, depth=0):
    if depth > 4 or not isinstance(obj, (dict, list)):
        return None
    if isinstance(obj, dict):
        if key in obj and isinstance(obj[key], str):
            return obj[key]
        for v in obj.values():
            r = _find_key(v, key, depth + 1)
            if r:
                return r
    else:
        for v in obj:
            r = _find_key(v, key, depth + 1)
            if r:
                return r
    return None


def _has_role(obj, role, depth=0):
    if depth > 5 or not isinstance(obj, (dict, list)):
        return False
    if isinstance(obj, dict):
        if obj.get("role") == role:
            return True
        return any(_has_role(v, role, depth + 1) for v in obj.values())
    return any(_has_role(v, role, depth + 1) for v in obj)


def _first_text(obj, depth=0):
    if depth > 6:
        return ""
    if isinstance(obj, str):
        return obj
    if isinstance(obj, dict):
        for k in ("text", "content", "message", "input_text"):
            if k in obj:
                r = _first_text(obj[k], depth + 1)
                if r and len(r.strip()) > 3:
                    return r
        for v in obj.values():
            r = _first_text(v, depth + 1)
            if r and len(r.strip()) > 3:
                return r
    elif isinstance(obj, list):
        for v in obj:
            r = _first_text(v, depth + 1)
            if r and len(r.strip()) > 3:
                return r
    return ""


def read_codex(limit=None, since_ep=None):
    out = []
    d = os.path.join(USERPROFILE, ".codex", "sessions")
    if not os.path.isdir(d):
        return out, "目录不存在: %s" % d
    for root, _, files in os.walk(d):
        for name in files:
            if not name.endswith(".jsonl"):
                continue
            p = os.path.join(root, name)
            m = ROLLOUT_RE.search(name)
            if m:
                y, mo, dd, h, mi, s = (int(x) for x in m.groups())
                dt = datetime.datetime(y, mo, dd, h, mi, s)
                t = dt.timestamp()
            else:
                try:
                    t = os.stat(p).st_mtime
                    dt = datetime.datetime.fromtimestamp(t)
                except Exception:
                    continue
            cwd, first_msg = "", ""
            try:
                with open(p, "r", encoding="utf-8", errors="replace") as f:
                    for n, line in enumerate(f):
                        if n > 200 or (cwd and first_msg):
                            break
                        try:
                            obj = json.loads(line)
                        except Exception:
                            continue
                        if not isinstance(obj, dict):
                            continue
                        pl = obj.get("payload")
                        if not cwd and isinstance(pl, dict):
                            cwd = pl.get("cwd") or _find_key(obj, "cwd") or ""
                        if (not first_msg and isinstance(pl, dict)
                                and pl.get("role") == "user"):
                            c = pl.get("content")
                            if isinstance(c, list):
                                for item in c:
                                    if isinstance(item, dict) and isinstance(item.get("text"), str):
                                        cand = item["text"].strip()
                                        if (len(cand) > 8 and not ISO_TS.match(cand)
                                                and not cand.startswith("<")
                                                and "environment_context" not in cand[:60]):
                                            first_msg = cand[:160]
                                            break
            except Exception:
                pass
            try:
                size = os.path.getsize(p)
            except Exception:
                size = 0
            out.append({"src": "codex", "t": t, "time": ts_str(t), "file": name,
                        "cwd": cwd, "first": first_msg, "kb": round(size / 1024, 1)})
    out.sort(key=lambda x: x["t"], reverse=True)
    if limit:
        out = out[:limit]
    return out, None


SOURCES = [
    ("focus", read_focus), ("recent", read_recent), ("jumplist", read_jumplist),
    ("userassist", read_userassist), ("ps_history", read_ps_history),
    ("codex", read_codex),
]


def collect(since=None, limit=None):
    since_ep = None
    if since:
        try:
            since_ep = datetime.datetime.fromisoformat(since).timestamp()
        except Exception:
            print("  [warn] --since 格式无效，忽略: %s" % since, file=sys.stderr)
    result, errors = {}, {}
    for name, fn in SOURCES:
        try:
            rows, err = fn(limit=None, since_ep=since_ep)
            if err:
                errors[name] = err
            if since_ep:
                rows = [r for r in rows if (r.get("t") or 0) >= since_ep]
            result[name] = rows
        except Exception as ex:
            errors[name] = "%s: %s" % (type(ex).__name__, ex)
            result[name] = []
    if limit:
        for k in result:
            result[k] = result[k][:limit]
    return result, errors


def summary(result):
    print("=" * 72)
    print("本机活动痕迹汇总")
    print("=" * 72)
    for name, _ in SOURCES:
        rows = result.get(name, [])
        times = [r.get("t") for r in rows if r.get("t")]
        if rows:
            rng = ""
            if times:
                rng = "  %s -> %s" % (ts_str(min(times)), ts_str(max(times)))
            print("  %-11s %6d 条%s" % (name, len(rows), rng))
        else:
            print("  %-11s      0 条" % name)
    print("-" * 72)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--since", help="只取该时间之后，格式 2026-12-12T10:00:00")
    ap.add_argument("--limit", type=int, help="每个数据源最多返回多少条")
    ap.add_argument("--json", help="把完整结果写入该 JSON 文件")
    ap.add_argument("--show", type=int, default=8, help="每个源在终端预览多少条")
    a = ap.parse_args()

    result, errors = collect(a.since, a.limit)
    summary(result)

    for name, _ in SOURCES:
        rows = result.get(name, [])
        if not rows:
            continue
        print("\n[%s] 最近 %d 条" % (name, min(a.show, len(rows))))
        for r in rows[:a.show]:
            if name == "focus":
                print("  %s  %-6s %-18s %s" % (r["time"], r.get("ev"), (r.get("proc") or "")[:18],
                                               (r.get("title") or "")[:48]))
            elif name == "recent":
                print("  %s  %s" % (r["time"], (r.get("target") or r.get("name"))[:64]))
            elif name == "jumplist":
                print("  %s  %-14s %d 项  %s" % (r["time"], r.get("app")[:14], r["count"],
                                                 (r["items"][0][:44] if r["items"] else "")))
            elif name == "userassist":
                print("  %s  runs=%-5s focus=%-7s %s" % (
                    r.get("time") or "-", r.get("runs"), r.get("focus_min"),
                    (r.get("name") or "")[:44]))
            elif name == "ps_history":
                print("  #%-3s %s" % (r["seq"], r["cmd"][:64]))
            elif name == "codex":
                print("  %s  %-34s %s" % (r["time"], (r.get("cwd") or "")[-34:],
                                           (r.get("first") or "")[:40]))

    if errors:
        print("\n" + "-" * 72)
        print("数据源问题：")
        for k, v in errors.items():
            print("  %-11s %s" % (k, v))

    if a.json:
        payload = {"generated": ts_str(datetime.datetime.now().timestamp()),
                   "since": a.since, "errors": errors, "sources": result}
        with open(a.json, "w", encoding="utf-8") as f:
            json.dump(payload, f, ensure_ascii=False, indent=1)
        print("\n已写入: %s" % a.json)


if __name__ == "__main__":
    main()
