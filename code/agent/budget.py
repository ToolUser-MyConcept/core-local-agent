"""持久化模型请求预算与熔断状态。

只记录请求时间、用途和冷却截止时间，不记录提示词或密钥。所有实际 HTTP
尝试（包括重试）都计数；后台任务有独立上限且保留用户任务额度。
"""
import datetime
import json
import os
import threading
import time

import config

STATE_PATH = os.path.join(config.AGENT_DIR, "llm_budget.json")
_lock = threading.RLock()


def _limits(cfg):
    cfg = cfg or {}
    return {
        "minute": max(1, int(cfg.get("llm_budget_per_minute", 15))),
        "day": max(1, int(cfg.get("llm_budget_per_day", 450))),
        "background_day": max(0, int(cfg.get("llm_background_budget_per_day", 20))),
        "reserve": max(0, int(cfg.get("llm_user_reserve_per_day", 50))),
    }


def _load(path=None):
    try:
        with open(path or STATE_PATH, encoding="utf-8") as f:
            data = json.load(f) or {}
    except Exception:
        data = {}
    if not isinstance(data, dict):
        data = {}
    data.setdefault("requests", [])
    data.setdefault("cooldown_until", 0)
    data.setdefault("cooldown_kind", "")
    return data


def _save(data, path=None):
    path = path or STATE_PATH
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(data, f, ensure_ascii=False, indent=2)
    os.replace(tmp, path)


def _prune(data, now):
    cutoff = now - 86400
    reqs = []
    for item in data.get("requests") or []:
        try:
            ts = float(item.get("ts", 0))
        except Exception:
            continue
        if ts >= cutoff:
            reqs.append({"ts": ts, "purpose": str(item.get("purpose") or "user")})
    data["requests"] = reqs
    if float(data.get("cooldown_until") or 0) <= now:
        data["cooldown_until"] = 0
        data["cooldown_kind"] = ""
    return data


def snapshot(cfg=None, now=None, path=None):
    now = time.time() if now is None else float(now)
    limits = _limits(cfg)
    with _lock:
        data = _prune(_load(path), now)
        _save(data, path)
    reqs = data["requests"]
    minute_used = sum(1 for r in reqs if r["ts"] >= now - 60)
    day_used = len(reqs)
    background_used = sum(1 for r in reqs if r["purpose"] == "background")
    cooldown_until = float(data.get("cooldown_until") or 0)
    return {
        "minute_used": minute_used,
        "minute_limit": limits["minute"],
        "day_used": day_used,
        "day_limit": limits["day"],
        "background_used": background_used,
        "background_limit": limits["background_day"],
        "reserve": limits["reserve"],
        "cooldown_until": cooldown_until,
        "cooldown_kind": data.get("cooldown_kind") or "",
        "next_retry_at": cooldown_until if cooldown_until > now else None,
    }


def check_and_record(cfg=None, purpose="user", now=None, path=None):
    """请求发出前计数。返回 (allowed, reason, snapshot)。"""
    now = time.time() if now is None else float(now)
    purpose = "background" if purpose == "background" else "user"
    limits = _limits(cfg)
    with _lock:
        data = _prune(_load(path), now)
        reqs = data["requests"]
        minute_used = sum(1 for r in reqs if r["ts"] >= now - 60)
        day_used = len(reqs)
        background_used = sum(1 for r in reqs if r["purpose"] == "background")
        cooldown_until = float(data.get("cooldown_until") or 0)
        reason = ""
        if cooldown_until > now:
            reason = "cooldown"
        elif minute_used >= limits["minute"]:
            reason = "minute_budget"
            data["cooldown_until"] = min(r["ts"] for r in reqs if r["ts"] >= now - 60) + 60
            data["cooldown_kind"] = reason
        elif day_used >= limits["day"]:
            reason = "daily_budget"
            data["cooldown_until"] = min(r["ts"] for r in reqs) + 86400 if reqs else now + 3600
            data["cooldown_kind"] = reason
        elif purpose == "background" and (
                background_used >= limits["background_day"]
                or day_used >= max(0, limits["day"] - limits["reserve"])):
            reason = "background_budget"
        if reason:
            _save(data, path)
            return False, reason, snapshot(cfg, now, path)
        reqs.append({"ts": now, "purpose": purpose})
        _save(data, path)
    return True, "", snapshot(cfg, now, path)


def set_cooldown(seconds, kind, now=None, path=None):
    now = time.time() if now is None else float(now)
    until = now + max(0.0, float(seconds or 0))
    with _lock:
        data = _prune(_load(path), now)
        if until > float(data.get("cooldown_until") or 0):
            data["cooldown_until"] = until
            data["cooldown_kind"] = str(kind or "rate_limit")
            _save(data, path)
    return until


def format_snapshot(cfg=None):
    s = snapshot(cfg)
    text = "本分钟 %d/%d · 今日 %d/%d（后台 %d/%d）" % (
        s["minute_used"], s["minute_limit"], s["day_used"], s["day_limit"],
        s["background_used"], s["background_limit"])
    if s["next_retry_at"]:
        when = datetime.datetime.fromtimestamp(s["next_retry_at"]).strftime("%H:%M:%S")
        text += " · 熔断至 %s" % when
    return text
