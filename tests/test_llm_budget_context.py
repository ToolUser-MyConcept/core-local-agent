"""P1-02/P1-03 回归：429 分类、预算、活动游标、脱敏、采集开关、审计轮转。"""
import json
import pathlib
import tempfile
import unittest

import _bootstrap as B

import budget
import context
import executor
import llm
import privacy


class LlmBudgetContext(unittest.TestCase):
    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.tmp = B.isolate(self._td.name)
        self.cfg = dict(B.CFG, llm_budget_per_minute=10,
                        llm_budget_per_day=10,
                        llm_background_budget_per_day=1,
                        llm_user_reserve_per_day=2)
        self._old_post = llm._post

    def tearDown(self):
        llm._post = self._old_post
        self._td.cleanup()

    def test_429_classification(self):
        self.assertEqual(
            llm._classify_429("quota GenerateRequestsPerDayPerProject")[0],
            "daily_quota")
        self.assertEqual(
            llm._classify_429("quota GenerateRequestsPerMinutePerProject",
                              {"Retry-After": "7"}),
            ("minute_rate_limit", 7.0, True))
        self.assertFalse(llm._classify_429("RESOURCE_EXHAUSTED")[2])
        self.assertEqual(
            llm.LLMError("x", status=403, kind="permission").kind, "permission")

    def test_daily_quota_one_attempt(self):
        calls = {"n": 0}

        def daily_post(*a, **k):
            calls["n"] += 1
            raise llm.LLMError("HTTP 429", status=429, kind="daily_quota",
                               retryable=False, detail="PerDay")
        llm._post = daily_post
        with self.assertRaises(llm.LLMError) as cm:
            llm.LLM(self.cfg).complete("s", [{"role": "user", "content": "x"}])
        self.assertEqual(calls["n"], 1)
        self.assertTrue(cm.exception.next_retry_at)
        self.assertEqual(budget.snapshot(self.cfg)["cooldown_kind"],
                         "daily_quota")

    def test_minute_limit_bounded_retry(self):
        budget.STATE_PATH = str(self.tmp / "budget2.json")
        calls = {"n": 0}
        sleeps = []
        old_sleep = llm.time.sleep
        llm.time.sleep = lambda s: sleeps.append(s)

        def minute_post(*a, **k):
            calls["n"] += 1
            if calls["n"] == 1:
                raise llm.LLMError("HTTP 429", status=429,
                                   kind="minute_rate_limit",
                                   retryable=True, retry_after=7)
            return {"choices": [{"message": {"content": "ok"},
                                 "finish_reason": "stop"}]}
        llm._post = minute_post
        try:
            result = llm.LLM(self.cfg).complete(
                "s", [{"role": "user", "content": "x"}])
        finally:
            llm.time.sleep = old_sleep
        self.assertEqual(result["text"], "ok")
        self.assertEqual(calls["n"], 2)
        self.assertEqual(sleeps, [7.0])

    def test_background_budget_cap(self):
        budget.STATE_PATH = str(self.tmp / "budget3.json")
        ok1, _, _ = budget.check_and_record(self.cfg, "background", now=B.EP)
        ok2, reason2, _ = budget.check_and_record(
            self.cfg, "background", now=B.EP + 1)
        self.assertTrue(ok1)
        self.assertFalse(ok2)
        self.assertEqual(reason2, "background_budget")

    def test_cursor_and_redaction_and_pause(self):
        state = self.tmp / "context_state.json"
        state.write_text(json.dumps({"last_ep": B.EP - 3600}),
                         encoding="utf-8")
        text = context.build_context(60, now=B.NOW, state_path=str(state),
                                     commit=False, cfg=self.cfg)
        for secret in ("sk-123", "hunter2secret",
                       "abcdefghijklmnopqrstuvwxyz", "supersecretvalue"):
            self.assertNotIn(secret, text)
        self.assertEqual(json.loads(state.read_text())["last_ep"],
                         B.EP - 3600)
        text2 = context.build_context(60, now=B.NOW, state_path=str(state),
                                      commit=False, cfg=self.cfg)
        self.assertIn("新窗口活动", text2)
        context.commit_cursor(str(state), context.pending_cursor())
        self.assertEqual(json.loads(state.read_text())["last_ep"], B.EP)
        privacy.set_collection_enabled(False)
        paused = context.build_context(60, now=B.NOW, state_path=str(state),
                                       commit=False, cfg=self.cfg)
        self.assertIn("活动采集已暂停", paused)
        self.assertNotIn("Code.exe", paused)
        privacy.set_collection_enabled(True)

    def test_delete_recent_activity_scope(self):
        perception = self.tmp / "perception"
        perception.mkdir()
        (perception / "focus-2026-12-14.jsonl").write_text("x")
        (perception / "keep.txt").write_text("x")
        (self.tmp / "context_state.json").write_text("{}")
        old = (privacy.config.PERCEPTION_DIR, privacy.config.AGENT_DIR)
        privacy.config.PERCEPTION_DIR = str(perception)
        privacy.config.AGENT_DIR = str(self.tmp)
        try:
            removed = privacy.delete_recent_activity()
        finally:
            privacy.config.PERCEPTION_DIR, privacy.config.AGENT_DIR = old
        self.assertEqual(len(removed), 2)
        self.assertTrue((perception / "keep.txt").exists())

    def test_audit_rotate_and_redact(self):
        executor.AUDIT_MAX_BYTES = 10
        pathlib.Path(executor.AUDIT_PATH).write_text("x" * 20)
        executor.audit("test", "api_key=" + B.FAKE_SECRET, "approve", "done")
        self.assertTrue(pathlib.Path(executor.AUDIT_PATH + ".1").exists())
        self.assertNotIn("sk-123",
                         pathlib.Path(executor.AUDIT_PATH).read_text())


if __name__ == "__main__":
    unittest.main()
