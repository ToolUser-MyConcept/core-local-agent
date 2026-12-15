"""长期记忆候选制（2026-12-14 P0-03 审计修复）。

模型 append_memory 与自动提炼 distill 都只能写候选，
落 Core\\记忆\\待审核\\candidates.jsonl，带来源/时间/证据摘要；
用户在设置里确认后才写入正式记忆，删除则丢弃。
候选不进系统提示索引，外部内容注入无法直接污染长期记忆。
"""
import datetime
import json
import os
import threading
import uuid

import config

CANDIDATE_DIR = os.path.join(config.MEMORY_DIR, "待审核")
CANDIDATE_PATH = os.path.join(CANDIDATE_DIR, "candidates.jsonl")
_LOCK = threading.Lock()
_ALLOWED_TARGETS = ("MEMORY.md", "profile.md", "projects.md", "machine.md")
CATEGORIES = ("工作类", "游戏类", "用户兴趣类", "日常类", "其他")


def normalize_category(category):
    category = str(category or "").strip()
    return category if category in CATEGORIES else "其他"


def _now():
    return datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S")


def add(target, text, source, evidence="", category="其他"):
    """写一条候选。target 为正式记忆文件名或 daily/YYYY-MM-DD.md。"""
    target = str(target or "").replace("\\", "/").strip()
    text = str(text or "").strip()
    if not text:
        return None
    if target not in _ALLOWED_TARGETS and not (
            target.startswith("daily/") and target.endswith(".md")):
        target = "MEMORY.md"
    rec = {
        "id": uuid.uuid4().hex[:12],
        "ts": _now(),
        "target": target,
        "text": text[:2000],
        "source": str(source or "未知来源")[:200],
        "evidence": str(evidence or "")[:500],
        "category": normalize_category(category),
    }
    with _LOCK:
        os.makedirs(CANDIDATE_DIR, exist_ok=True)
        with open(CANDIDATE_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    return rec


def list_all():
    out = []
    try:
        with open(CANDIDATE_PATH, encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                    if isinstance(rec, dict):
                        rec["category"] = normalize_category(rec.get("category"))
                        out.append(rec)
                except Exception:
                    continue
    except FileNotFoundError:
        pass
    return out


def _rewrite(records):
    with _LOCK:
        os.makedirs(CANDIDATE_DIR, exist_ok=True)
        tmp = CANDIDATE_PATH + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            for r in records:
                f.write(json.dumps(r, ensure_ascii=False) + "\n")
        os.replace(tmp, CANDIDATE_PATH)


def confirm(cid):
    """用户确认：写入正式记忆并移除候选。返回 (ok, 说明)。"""
    records = list_all()
    rec = next((r for r in records if r.get("id") == cid), None)
    if not rec:
        return False, "候选不存在（可能已处理）"
    target = str(rec.get("target") or "MEMORY.md").replace("\\", "/")
    path = os.path.join(config.MEMORY_DIR, target)
    real = os.path.realpath(path)
    root = os.path.realpath(config.MEMORY_DIR)
    if os.path.commonpath([real, root]) != root:
        return False, "目标路径不合法，已拒绝"
    today = datetime.date.today().isoformat()
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        is_new = not os.path.exists(path) or os.path.getsize(path) == 0
        with open(path, "a", encoding="utf-8") as f:
            if target.startswith("daily/") and is_new:
                f.write("# %s\n" % today)
            f.write("\n- [%s] %s\n" % (today, str(rec.get("text", "")).strip()))
    except Exception as e:
        return False, "写入正式记忆失败: %s" % e
    _rewrite([r for r in records if r.get("id") != cid])
    return True, "已写入 %s" % target


def discard(cid):
    records = list_all()
    kept = [r for r in records if r.get("id") != cid]
    if len(kept) == len(records):
        return False, "候选不存在（可能已处理）"
    _rewrite(kept)
    return True, "已删除候选"
