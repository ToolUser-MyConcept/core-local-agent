"""唤醒时的上下文构建：把本机活动痕迹整理成一段紧凑的文字。

目标是让管家开口就知道"你刚才在干什么、卡在哪"，同时控制 token 消耗。
"""
import datetime
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
PERCEPTION = os.path.join(os.path.dirname(HERE), "perception")
if PERCEPTION not in sys.path:
    sys.path.insert(0, PERCEPTION)

import context_reader as cr  # noqa: E402
import policy  # noqa: E402
import privacy  # noqa: E402

_LAST_PENDING_EP = 0.0


def _fmt_dur(sec):
    sec = int(max(0, sec))
    if sec < 60:
        return "%d秒" % sec
    if sec < 3600:
        return "%d分" % (sec // 60)
    return "%d小时%d分" % (sec // 3600, (sec % 3600) // 60)


def focus_segments(rows):
    """把焦点事件还原成带时长的片段。rows 需按时间升序。"""
    segs = []
    for i, r in enumerate(rows):
        t = r.get("t") or 0
        nxt = rows[i + 1].get("t") if i + 1 < len(rows) else None
        dur = (nxt - t) if nxt else 0
        segs.append({"t": t, "time": r.get("time"), "proc": r.get("proc"),
                     "title": r.get("title"), "dur": dur, "open": nxt is None})
    return segs


def _load_state(path):
    try:
        import json
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return {}


def _save_state(path, st):
    try:
        import json
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            json.dump(st, f)
    except Exception:
        pass


def _agg_focus(segs, take=8):
    """把焦点片段按 进程|标题 聚合成累计时长，少量行概括整窗活动。"""
    tot = {}
    for s in segs:
        key = ((s["proc"] or "?")[:24],
               ((s["title"] or "").replace("\n", " "))[:40])
        tot[key] = tot.get(key, 0) + (s["dur"] or 0)
    items = sorted(tot.items(), key=lambda kv: -kv[1])[:take]
    return ["- %s | %s  累计 %s" % (k[0], k[1], _fmt_dur(v)) for k, v in items]


def _agg_focus_by_day(segs):
    """长周期按天分段聚合（P0 七天追踪）：每天 top5，日期升序。"""
    days = {}
    for s in segs:
        day = datetime.datetime.fromtimestamp(s["t"] or 0).strftime("%Y-%m-%d")
        days.setdefault(day, []).append(s)
    out = []
    for day in sorted(days):
        out.append("#### %s" % day)
        out.extend(_agg_focus(days[day], take=5) or ["- 无窗口切换记录"])
    return out


def build_context(minutes=30, now=None, state_path=None, commit=True,
                  cfg=None):
    """增量注入（方案③）：聚合概览常驻 + 只列上次注入之后的新事件。

    state_path 记录上次注入时间；连续多轮不再重复送整窗流水，token 大幅下降。
    """
    global _LAST_PENDING_EP
    if not privacy.collection_enabled(cfg):
        _LAST_PENDING_EP = None
        return "## 本机活动上下文\n- 活动采集已暂停，未读取窗口、文件或命令记录。"
    now = now or datetime.datetime.now()
    _LAST_PENDING_EP = now.timestamp()
    since = now - datetime.timedelta(minutes=minutes)
    since_ep = since.timestamp()
    day_start = now.replace(hour=0, minute=0, second=0, microsecond=0).timestamp()
    last_ep = float(_load_state(state_path).get("last_ep", 0) or 0) if state_path else 0

    out = []
    out.append("## 本机活动上下文（截至 %s）" % now.strftime("%Y-%m-%d %H:%M"))

    rows, err = cr.read_focus(limit=None, since_ep=since_ep)
    rows = [r for r in rows if r.get("ev") in ("focus", "title", "start")
            and (r.get("t") or 0) >= since_ep]
    rows.sort(key=lambda x: x.get("t") or 0)
    segs = focus_segments(rows) if rows else []
    out.append("\n### 最近 %d 分钟活动概览（聚合）" % minutes)
    out.extend(_agg_focus(segs) or ["- 没有窗口切换记录%s" % (
        ("（%s）" % err) if err else "")])
    if minutes > 1440:
        out.append("\n### 按天分段活动（最近 %d 天，每天 top5）"
                   % ((minutes + 1439) // 1440))
        out.extend(_agg_focus_by_day(segs) or ["- 无窗口切换记录"])

    new = [s for s in segs if (s["t"] or 0) > last_ep]
    out.append("\n### 自上次对话以来的新窗口活动")
    if new:
        for s in new[-20:]:
            tail = "（当前停留）" if s["open"] else "（停留 %s）" % _fmt_dur(s["dur"])
            out.append("- %s  %s | %s  %s" % (
                (s["time"] or "")[11:], (s["proc"] or "?")[:24],
                ((s["title"] or "").replace("\n", " "))[:60], tail))
    else:
        out.append("- 无新增")

    rec, _ = cr.read_recent(limit=None)
    rec = [r for r in rec if (r.get("t") or 0) >= day_start]
    new_rec = [r for r in rec if (r.get("t") or 0) > last_ep]
    out.append("\n### 今天打开过的文件（共 %d 个，下列为新增）" % len(rec))
    for r in new_rec[:10]:
        out.append("- %s  %s" % ((r.get("time") or "")[11:],
                                 (r.get("target") or r.get("name") or "")[:90]))
    if not new_rec:
        out.append("- 无新增")

    cx, _ = cr.read_codex(limit=None)
    cx = [r for r in cx if (r.get("t") or 0) >= day_start]
    new_cx = [r for r in cx if (r.get("t") or 0) > last_ep]
    out.append("\n### 今天的 Codex 会话（共 %d 个，下列为新增）" % len(cx))
    for r in new_cx[:5]:
        out.append("- %s  %s  %s" % ((r.get("time") or "")[11:],
                                     (r.get("cwd") or "")[-40:],
                                     (r.get("first") or "")[:80]))
    if not new_cx:
        out.append("- 无新增")

    ps, _ = cr.read_ps_history(limit=None)
    has_t = any(r.get("t") for r in ps)
    if has_t:
        new_ps = [r for r in ps if (r.get("t") or 0) > last_ep]
    else:
        new_ps = ps[-8:] if last_ep == 0 else []
    out.append("\n### 自上次对话以来的新命令")
    for r in new_ps[-8:]:
        out.append("- %s" % (r.get("cmd") or "")[:100])
    if not new_ps:
        out.append("- 无新增")

    if state_path and commit:
        _save_state(state_path, {"last_ep": now.timestamp()})
    # 窗口标题、文件名、Codex 片段、命令在上传模型前统一脱敏。
    return policy.redact("\n".join(out))



def pending_cursor(now=None):
    """本次上下文对应的待提交游标；模型成功处理后才 commit_cursor。"""
    if now is not None:
        return now.timestamp()
    return _LAST_PENDING_EP


def commit_cursor(state_path, cursor):
    if state_path and cursor:
        _save_state(state_path, {"last_ep": float(cursor)})


if __name__ == "__main__":
    print(build_context(30))
