"""记忆提炼：把上次开机的对话和活动，沉淀成 daily 记录和长期记忆。

设计约束（用户 2026-12-14 定）：
- 没有云电脑：全部本机触发，关机就停，不依赖定时任务。
- 不拖慢开机：管家启动 60 秒后在后台线程跑，每次开机最多一次，
  失败不阻塞、留标记下次开机补。
- 隐私：活动日志先在本机聚合成 top 概览再发模型，不发原始流水；
  对话原文在聊天时本就发过模型，提炼时只取问答文本并限长。
- 额度：一次提炼 = 一次模型请求。
"""
import datetime
import json
import os
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)
PERCEPTION = os.path.join(os.path.dirname(HERE), "perception")
if PERCEPTION not in sys.path:
    sys.path.insert(0, PERCEPTION)

import candidates  # noqa: E402
import policy  # noqa: E402
import privacy  # noqa: E402
import config  # noqa: E402
import session  # noqa: E402

STATE_PATH = os.path.join(config.AGENT_DIR, "distill_state.json")
LOG_PATH = os.path.join(config.AGENT_DIR, "distill.log")
MAX_INPUT = 6000


def _log(msg):
    try:
        os.makedirs(config.AGENT_DIR, exist_ok=True)
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write("%s  %s\n" % (
                datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"), msg))
    except Exception:
        pass


def _load_state():
    try:
        with open(STATE_PATH, encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return {}


def _save_state(st):
    try:
        os.makedirs(config.AGENT_DIR, exist_ok=True)
        with open(STATE_PATH, "w", encoding="utf-8") as f:
            json.dump(st, f, ensure_ascii=False)
    except Exception:
        pass


def _pending_sessions(state):
    """上次提炼之后、且不是当前开机的会话。"""
    done = set(state.get("distilled") or [])
    cur = session.boot_id()
    out = []
    for sid, path, records in session.list_sessions():
        if sid == cur or sid in done or not records:
            continue
        out.append((sid, records))
    return out


def _activity_digest(days=2, cfg=None):
    """本机聚合最近活动：top 应用与窗口标题累计时长，不发原始流水。"""
    if not privacy.collection_enabled(cfg):
        return "（活动采集已暂停）"
    try:
        import context as ctx
        import context_reader as cr
        since = time.time() - days * 86400
        rows, _ = cr.read_focus(limit=None, since_ep=since)
        rows = [r for r in rows if r.get("ev") in ("focus", "title", "start")]
        rows.sort(key=lambda x: x.get("t") or 0)
        segs = ctx.focus_segments(rows)
        lines = ctx._agg_focus(segs)
        return policy.redact("\n".join(lines)) if lines else "（无活动记录）"
    except Exception as e:
        return "（活动聚合失败: %s）" % e


def _build_input(pending, cfg=None):
    parts = []
    for sid, records in pending:
        parts.append("## 会话 %s（%d 轮）" % (session.session_label(sid), len(records)))
        for r in records[-30:]:
            parts.append("用户：%s" % str(r.get("q", ""))[:300])
            parts.append("管家：%s" % str(r.get("a", ""))[:300])
    parts.append("## 最近活动概览（本机聚合）")
    parts.append(_activity_digest(cfg=cfg))
    return policy.redact("\n".join(parts))[:MAX_INPUT]


PROMPT = """你是记忆整理员。下面是用户上次开机和管家的对话记录与活动概览。
提炼成 JSON，只输出 JSON，不要解释：
{"daily": "一段 100 字以内的当日小结：用户主要在做什么、有什么进展或卡点",
 "facts": [{"file": "profile.md 或 projects.md 或 machine.md",
            "text": "一条长期有价值的事实（偏好/项目状态/常用路径），一句话"}]}
规则：facts 最多 5 条，只记确定事实，不猜测；没有就给空数组。
profile.md=用户偏好习惯，projects.md=项目状态，machine.md=电脑与工具配置。"""


def _apply(result):
    """P0-03：提炼结果只写待审核候选，不直接进正式记忆/daily。"""
    today = datetime.date.today().isoformat()
    added = 0
    daily = str(result.get("daily", "")).strip()
    if daily:
        if candidates.add("daily/%s.md" % today, daily,
                          source="自动提炼 distill",
                          evidence="上次开机对话与活动概览提炼"):
            added += 1
    for fact in result.get("facts") or []:
        name = str(fact.get("file", ""))
        text = str(fact.get("text", "")).strip()
        if name not in ("profile.md", "projects.md", "machine.md") or not text:
            continue
        # 去重：正式记忆或已有候选里已有核心片段就不重复记
        core = text[:24]
        existing = ""
        path = os.path.join(config.MEMORY_DIR, name)
        if os.path.isfile(path):
            with open(path, encoding="utf-8", errors="replace") as f:
                existing = f.read()
        if core and (core in existing or any(
                core in str(c.get("text", "")) for c in candidates.list_all())):
            continue
        if candidates.add(name, text, source="自动提炼 distill",
                          evidence="上次开机对话与活动概览提炼"):
            added += 1
    return added


def maybe_run(cfg, llm, force=False):
    """每开机最多一次。返回状态字符串，方便测试与日志。"""
    state = _load_state()
    cur = session.boot_id()
    if not force and state.get("last_boot") == cur:
        return "skip: 本次开机已提炼"
    pending = _pending_sessions(state)
    if not pending:
        state["last_boot"] = cur
        _save_state(state)
        return "skip: 没有待提炼会话"
    try:
        resp = llm.complete(
            PROMPT,
            [{"role": "user", "content": _build_input(pending, cfg)}],
            purpose="background")
        text = (resp.get("text") or "").strip()
        if text.startswith("```"):
            text = text.strip("`")
            if text.startswith("json"):
                text = text[4:]
        result = json.loads(text)
        added = _apply(result)
    except Exception as e:
        _log("提炼失败，下次开机补: %s: %s" % (type(e).__name__, e))
        return "fail: %s" % e
    done = set(state.get("distilled") or [])
    done.update(sid for sid, _ in pending)
    state["distilled"] = sorted(done)[-60:]
    state["last_boot"] = cur
    state["last_ts"] = datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    _save_state(state)
    _log("提炼完成: %d 个会话，新增待审核候选 %d 条" % (len(pending), added))
    return "ok: %d sessions, %d facts" % (len(pending), added)


def schedule(cfg, llm, delay=60):
    """管家启动后调用：延迟后台跑，不拖开机、不阻塞界面。"""
    def _run():
        time.sleep(delay)
        try:
            _log("后台提炼: " + maybe_run(cfg, llm))
        except Exception as e:
            _log("后台提炼异常: %s" % e)
    threading.Thread(target=_run, daemon=True, name="distill").start()
