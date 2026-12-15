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
    cur = session.boot_session_id()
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
{"items": [{"category": "工作类/游戏类/用户兴趣类/日常类/其他 之一",
            "file": "profile.md 或 projects.md 或 machine.md 或 daily",
            "text": "一条有明确证据的事实或进展，一句话"}]}
分类：工作类=学习/工作/项目进展与卡点；游戏类=游戏相关；用户兴趣类=长期偏好与兴趣；
日常类=日常事务与生活安排；其他=以上都不贴合。
规则（严格）：
- 最多 8 条，按类别分点；没有证据的类别不要硬凑，宁缺毋滥，没有就给空数组。
- 只记记录里明确出现的内容，不猜测、不补全；地点、天气、时间、人物以记录原文为准，
  记录没写就不要写，绝不脑补（例如没写城市就不要写任何城市名）。
- 活动概览只有应用与窗口标题时，只能概括到该证据能支撑的程度，不推断具体做了什么。
- 长期偏好/习惯进 profile.md，项目状态进 projects.md，电脑与工具配置进 machine.md，
  当日小结类进 daily。"""


def _apply(result):
    """P0-03：提炼结果只写待审核候选，不直接进正式记忆/daily。

    新格式 items（带 category）；兼容旧格式 daily + facts（无类别归其他，
    daily 归日常类）。"""
    today = datetime.date.today().isoformat()
    added = 0
    items = []
    for it in result.get("items") or []:
        if isinstance(it, dict):
            items.append((it.get("file"), it.get("text"), it.get("category")))
    daily = str(result.get("daily", "")).strip()
    if daily:
        items.append(("daily", daily, "日常类"))
    for fact in result.get("facts") or []:
        if isinstance(fact, dict):
            items.append((fact.get("file"), fact.get("text"),
                          fact.get("category")))
    for name, raw_text, category in items[:8]:
        text = str(raw_text or "").strip()
        name = str(name or "").strip()
        if name == "daily":
            name = "daily/%s.md" % today
        if name not in ("profile.md", "projects.md", "machine.md") and not (
                name.startswith("daily/") and name.endswith(".md")):
            continue
        if not text:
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
                          evidence="上次开机对话与活动概览提炼",
                          category=category):
            added += 1
    return added

def maybe_run(cfg, llm, force=False):
    """每开机最多一次。返回状态字符串，方便测试与日志。"""
    state = _load_state()
    cur = session.boot_session_id()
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
