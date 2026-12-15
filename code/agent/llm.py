"""LLM 客户端：只依赖标准库 urllib，支持 Anthropic / OpenAI / OpenAI 兼容接口。

对外统一成一种返回结构：
    text        模型本轮输出的文字
    calls       本轮要调用的工具 [{"id","name","input"}]
    assistant   需要原样回灌给对话历史的 assistant 消息（各家格式不同）
"""
import datetime
import email.utils
import json
import os
import re
import time
import urllib.error
import urllib.request

import budget
import proxyutil

RETRYABLE = {408, 425, 500, 502, 503, 504}
RETRY_DELAYS = (2, 5, 10)  # 非 429 临时错误退避重试 3 次


class LLMError(RuntimeError):
    """带状态码与人话提示的模型错误；原始细节只进日志，不给用户看。"""

    def __init__(self, message, status=None, detail="", retryable=False,
                 kind="", retry_after=None, next_retry_at=None):
        super().__init__(message)
        self.status = status
        self.detail = detail
        self.retryable = retryable
        self.kind = kind
        self.retry_after = retry_after
        self.next_retry_at = next_retry_at

    @property
    def friendly(self):
        if self.status in (500, 502, 503, 504):
            return "模型正忙，稍后再试。"
        if self.kind in ("daily_quota", "daily_budget"):
            base = "今天的模型额度已用完，已停止自动重试。"
        elif self.kind == "background_budget":
            return "后台任务已达到今日预算上限，已让出额度给你的主动任务。"
        elif self.kind in ("minute_rate_limit", "minute_budget", "cooldown"):
            base = "模型请求太频繁，已暂停自动重试。"
        elif self.status == 429:
            base = "模型额度受限，已停止自动重试。"
        else:
            base = None
        if base:
            if self.next_retry_at:
                when = datetime.datetime.fromtimestamp(
                    self.next_retry_at).strftime("%m-%d %H:%M:%S")
                base += "下次可重试时间约 %s。" % when
            return base
        if self.status == 408 or self.status is None:
            return "网络不太顺，稍后再试。"
        if self.status in (401, 403):
            return "API key 或权限有问题，去设置里检查一下。"
        if self.status == 400:
            return "请求被模型拒绝了，换个说法再试。"
        return "模型服务出错（HTTP %s），稍后再试。" % self.status


def _parse_retry_after(headers, body=""):
    value = None
    try:
        value = headers.get("Retry-After") if headers else None
    except Exception:
        value = None
    if value:
        try:
            return max(0.0, float(value))
        except Exception:
            try:
                when = email.utils.parsedate_to_datetime(str(value))
                if when.tzinfo is None:
                    when = when.replace(tzinfo=datetime.timezone.utc)
                return max(0.0, when.timestamp() - time.time())
            except Exception:
                pass
    # Gemini 详情里常见 retryDelay: "37s" / retry_delay { seconds: 37 }
    m = re.search(r"retry(?:Delay|_delay)[^0-9]{0,30}([0-9]+(?:\.[0-9]+)?)\s*s?",
                  str(body or ""), re.I)
    return float(m.group(1)) if m else None


def _classify_429(body, headers=None):
    text = str(body or "")
    low = text.lower()
    retry_after = _parse_retry_after(headers, text)
    # 必须有明确 daily/per day 字样才判每日耗尽，避免误判分钟限流。
    explicit_daily = any(x in low for x in (
        "perday", "per day", "daily", "requestsperday",
        "generatecontentrequestsperday", "per_day", "day limit"))
    explicit_minute = any(x in low for x in (
        "perminute", "per minute", "per_minute", "requestsperminute",
        "generatecontentrequestsperminute", "rpm", "minute limit"))
    if explicit_daily and not explicit_minute:
        return "daily_quota", retry_after, False
    if explicit_minute:
        return "minute_rate_limit", retry_after, True
    if retry_after is not None and retry_after <= 120:
        return "minute_rate_limit", retry_after, True
    if retry_after is not None and retry_after > 3600:
        return "daily_quota", retry_after, False
    return "quota_unknown", retry_after, False


def _log(msg):
    try:
        d = os.path.join(os.path.expanduser("~"), ".wbagent")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "llm.log"), "a", encoding="utf-8") as f:
            f.write("%s %s\n" % (datetime.datetime.now().isoformat(timespec="seconds"), msg))
    except Exception:
        pass


def _post(url, headers, payload, timeout=180):
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with proxyutil.opener().open(req, timeout=timeout) as r:
            return json.loads(r.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = ""
        try:
            body = e.read().decode("utf-8", "replace")[:4000]
        except Exception:
            pass
        if e.code == 429:
            kind, retry_after, retryable = _classify_429(body, e.headers)
            raise LLMError("HTTP 429", status=429, detail=body,
                           retryable=retryable, kind=kind,
                           retry_after=retry_after) from e
        raise LLMError("HTTP %s" % e.code, status=e.code, detail=body,
                       retryable=e.code in RETRYABLE,
                       kind="permission" if e.code in (401, 403) else "") from e
    except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
        raise LLMError("网络错误: %s" % e, status=None, detail=repr(e),
                       retryable=True) from e


class LLM:
    def __init__(self, cfg):
        self.cfg = cfg or {}
        self.provider = cfg.get("provider", "anthropic")
        self.key = cfg.get("api_key", "")
        self.model = cfg.get("model", "")
        self.base = (cfg.get("base_url") or "").rstrip("/")
        self.max_tokens = int(cfg.get("max_tokens", 4096))
        self.think = cfg.get("think_level", "off")
        if self.provider == "anthropic":
            self.kind = "anthropic"
        else:
            # openai 与 compatible 都走 Chat Completions
            self.kind = "openai"

    # ------------------------------------------------------------ 对外
    def complete(self, system, messages, tools=None, on_retry=None,
                 purpose="user"):
        """预算熔断 + 分类重试。

        429 每日额度/未知配额不重试；明确分钟限流才按 Retry-After
        有限重试。每次实际 HTTP 尝试都计入持久预算。
        """
        attempt = 0
        rate_retries = 0
        while True:
            allowed, reason, snap = budget.check_and_record(self.cfg, purpose)
            if not allowed:
                raise LLMError(
                    "本地请求预算熔断", status=429, detail=reason,
                    retryable=False, kind=reason,
                    next_retry_at=snap.get("next_retry_at"))
            try:
                if self.kind == "anthropic":
                    return self._anthropic(system, messages, tools)
                return self._openai(system, messages, tools)
            except LLMError as e:
                _log("complete failed status=%s kind=%s retryable=%s attempt=%d detail=%s"
                     % (e.status, e.kind, e.retryable, attempt,
                        (e.detail or "")[:600]))
                if e.status == 429:
                    if e.kind == "daily_quota":
                        cooldown = e.retry_after or 3600
                        e.next_retry_at = budget.set_cooldown(
                            cooldown, e.kind)
                        raise
                    if e.kind != "minute_rate_limit" or rate_retries >= 2:
                        cooldown = e.retry_after or 300
                        e.next_retry_at = budget.set_cooldown(
                            min(cooldown, 3600), e.kind or "quota_unknown")
                        raise
                    delay = e.retry_after
                    if delay is None:
                        delay = 60
                    if delay > 120:
                        e.next_retry_at = budget.set_cooldown(delay, e.kind)
                        raise
                    delay = max(1.0, min(float(delay), 120.0))
                    rate_retries += 1
                    attempt += 1
                else:
                    if not e.retryable or attempt >= len(RETRY_DELAYS):
                        raise
                    delay = RETRY_DELAYS[attempt]
                    attempt += 1
                if on_retry:
                    try:
                        on_retry(attempt, delay, e)
                    except Exception:
                        pass
                time.sleep(delay)

    def append_tool_results(self, messages, assistant, calls, results):
        """把工具执行结果接回对话历史。"""
        if self.kind == "anthropic":
            messages.append(assistant)
            messages.append({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": c["id"], "content": r}
                for c, r in zip(calls, results)]})
        else:
            messages.append(assistant)
            for c, r in zip(calls, results):
                messages.append({"role": "tool", "tool_call_id": c["id"], "content": r})

    # ------------------------------------------------------------ Anthropic
    def _anthropic(self, system, messages, tools):
        payload = {"model": self.model, "max_tokens": self.max_tokens,
                   "system": system, "messages": messages}
        if self.think not in ("off", ""):
            budget = {"minimal": 1024, "low": 2048, "medium": 8192,
                      "high": 16384, "on": 8192}.get(self.think, 8192)
            payload["thinking"] = {"type": "enabled", "budget_tokens": budget}
            payload["max_tokens"] = max(self.max_tokens, budget + 1024)
        if tools:
            payload["tools"] = [{"name": t["name"], "description": t["description"],
                                 "input_schema": t["schema"]} for t in tools]
        headers = {"x-api-key": self.key, "anthropic-version": "2023-06-01",
                   "content-type": "application/json"}
        data = _post(self.base + "/v1/messages", headers, payload)
        blocks = data.get("content", []) or []
        text = "".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        calls = [{"id": b.get("id"), "name": b.get("name"), "input": b.get("input") or {}}
                 for b in blocks if b.get("type") == "tool_use"]
        return {"text": text, "calls": calls,
                "assistant": {"role": "assistant", "content": blocks},
                "stop": data.get("stop_reason")}

    # ------------------------------------------------------------ OpenAI / 兼容
    def _openai(self, system, messages, tools):
        msgs = [{"role": "system", "content": system}] + messages
        payload = {"model": self.model, "messages": msgs, "max_tokens": self.max_tokens}
        if self.provider == "deepseek":
            # DeepSeek 只有开/关两档
            payload["thinking"] = {
                "type": "disabled" if self.think in ("off", "") else "enabled"}
        elif self.think not in ("off", "", "on"):
            # Gemini/OpenAI 兼容接口：minimal/low/medium/high
            payload["reasoning_effort"] = self.think
        if tools:
            payload["tools"] = [{"type": "function", "function": {
                "name": t["name"], "description": t["description"],
                "parameters": t["schema"]}} for t in tools]
        headers = {"Authorization": "Bearer " + self.key,
                   "content-type": "application/json"}
        data = _post(self.base + "/chat/completions", headers, payload)
        choices = data.get("choices") or [{}]
        m = choices[0].get("message") or {}
        text = m.get("content") or ""
        calls = []
        for tc in (m.get("tool_calls") or []):
            fn = tc.get("function") or {}
            try:
                args = json.loads(fn.get("arguments") or "{}")
            except Exception:
                args = {}
            calls.append({"id": tc.get("id"), "name": fn.get("name"), "input": args})
        return {"text": text, "calls": calls, "assistant": m,
                "stop": choices[0].get("finish_reason")}
