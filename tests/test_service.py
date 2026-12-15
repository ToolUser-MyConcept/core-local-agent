# -*- coding: utf-8 -*-
"""v2 服务桥测试：令牌鉴权、脱敏状态、聊天 job、审批阻塞/决定、
设置白名单、语音桥。假 Brain/语音引擎，不碰真实模型与配置。"""
import json
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

import _bootstrap  # noqa: F401
import service as svc
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class FakeBrain:
    def __init__(self, cfg, approve_fn):
        self.cfg = cfg
        self.approve_fn = approve_fn

    def ask(self, text, on_status=None, voice_mode=False):
        if on_status:
            on_status("思考中…")
        if text == "do-it":
            ok = self.approve_fn("执行命令", "echo hi")
            return "approved" if ok else "rejected"
        return "echo:" + text


class FakeVoice:
    def __init__(self, on_utterance, on_state, on_error):
        self.on_utterance = on_utterance
        self.on_state = on_state
        self.spoken = []

    def start(self):
        self.on_state("listening")

    def stop(self):
        self.on_state("off")

    def speak(self, text):
        self.spoken.append(text)


class ServiceTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        _bootstrap.isolate(self.tmp.name)
        self.saved = []
        self.voice = None

        def voice_factory(on_utt, on_state, on_err):
            self.voice = FakeVoice(on_utt, on_state, on_err)
            return self.voice

        cfg = dict(_bootstrap.CFG, language="zh", think_level="off",
                   activity_collection_enabled=True)
        self.service = svc.CoreService(
            cfg=cfg,
            brain_factory=lambda c, a: FakeBrain(c, a),
            voice_factory=voice_factory,
            save_cfg=lambda c: self.saved.append(dict(c)))
        self.httpd, self.token = svc.serve(port=0, token="test-token",
                                           service=self.service)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever,
                                       daemon=True)
        self.thread.start()

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.tmp.cleanup()

    def call(self, method, path, body=None, token="test-token"):
        req = urllib.request.Request(
            "http://127.0.0.1:%d%s" % (self.port, path),
            method=method,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Content-Type": "application/json",
                     "X-Core-Token": token})
        try:
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.status, json.loads(r.read().decode())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read().decode() or "{}")

    def wait_job(self, job_id):
        for _ in range(100):
            _, rec = self.call("GET", "/job?id=" + job_id)
            if rec["status"] != "running":
                return rec
            time.sleep(0.05)
        self.fail("job did not finish")

    def test_auth_required(self):
        code, _ = self.call("GET", "/state", token="wrong")
        self.assertEqual(code, 401)

    def test_state_never_leaks_key(self):
        code, state = self.call("GET", "/state")
        self.assertEqual(code, 200)
        self.assertTrue(state["has_key"])
        self.assertNotIn("api_key", state)
        self.assertNotIn("fake", json.dumps(state))

    def test_chat_job_and_events(self):
        _, r = self.call("POST", "/chat", {"text": "你好"})
        rec = self.wait_job(r["job"])
        self.assertEqual(rec["status"], "done")
        self.assertEqual(rec["answer"], "echo:你好")
        _, ev = self.call("GET", "/events?since=0")
        types = [e["type"] for e in ev["events"]]
        self.assertIn("status", types)
        self.assertIn("chat_done", types)

    def test_approval_blocks_until_decided(self):
        _, r = self.call("POST", "/chat", {"text": "do-it"})
        approval = None
        for _ in range(100):
            _, ev = self.call("GET", "/events?since=0")
            approval = next((e for e in ev["events"]
                             if e["type"] == "approval"), None)
            if approval:
                break
            time.sleep(0.05)
        self.assertIsNotNone(approval)
        _, rec = self.call("GET", "/job?id=" + r["job"])
        self.assertEqual(rec["status"], "running")   # 决定前阻塞
        code, _ = self.call("POST", "/approve",
                            {"id": approval["id"], "approved": False})
        self.assertEqual(code, 200)
        rec = self.wait_job(r["job"])
        self.assertEqual(rec["answer"], "rejected")

    def test_settings_whitelist(self):
        code, state = self.call("POST", "/settings",
                                {"language": "en",
                                 "permission_mode": "chat",
                                 "api_key": "should-not-stick"})
        self.assertEqual(code, 200)
        self.assertEqual(state["language"], "en")
        self.assertEqual(state["permission_mode"], "chat")
        self.assertNotEqual(self.saved[-1].get("api_key"),
                            "should-not-stick")
        code, _ = self.call("POST", "/settings",
                            {"permission_mode": "god"})
        self.assertEqual(code, 400)

    def test_voice_bridge(self):
        code, state = self.call("POST", "/voice/start", {})
        self.assertEqual(code, 200)
        self.assertEqual(state["voice_state"], "listening")
        self.voice.on_utterance("你好")
        for _ in range(100):
            if self.voice.spoken:
                break
            time.sleep(0.05)
        self.assertEqual(self.voice.spoken, ["echo:你好"])
        _, state = self.call("POST", "/voice/stop", {})
        self.assertEqual(state["voice_state"], "off")


class BrainBridgeTest(unittest.TestCase):
    """换脑子第一阶段：语音委托 Rust 脑子、接管桥内部端点。"""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        _bootstrap.isolate(self.tmp.name)
        self.brain_calls = []
        outer = self

        class BrainHandler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def _reply(self, obj):
                body = json.dumps(obj).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                outer.brain_calls.append((self.path, body))
                if self.path == "/chat":
                    self._reply({"job": "job1"})
                else:
                    self._reply({"ok": True})

            def do_GET(self):
                outer.brain_calls.append((self.path, None))
                self._reply({"status": "done", "answer": "脑子答复",
                             "error": ""})

        self.brain_httpd = ThreadingHTTPServer(("127.0.0.1", 0),
                                               BrainHandler)
        threading.Thread(target=self.brain_httpd.serve_forever,
                         daemon=True).start()
        self.voice = None

        def voice_factory(on_utt, on_state, on_err):
            self.voice = FakeVoice(on_utt, on_state, on_err)
            return self.voice

        cfg = dict(_bootstrap.CFG, language="zh", think_level="off",
                   activity_collection_enabled=True)
        self.service = svc.CoreService(
            cfg=cfg,
            brain_factory=lambda c, a: FakeBrain(c, a),
            voice_factory=voice_factory,
            save_cfg=lambda c: None,
            brain_url="http://127.0.0.1:%d"
                      % self.brain_httpd.server_address[1],
            brain_token="brain-token")
        self.httpd, self.token = svc.serve(port=0, token="test-token",
                                           service=self.service)
        self.port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever,
                         daemon=True).start()

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.brain_httpd.shutdown()
        self.brain_httpd.server_close()
        self.tmp.cleanup()

    def test_utterance_delegates_to_rust_brain(self):
        self.service.voice_start()
        self.voice.on_utterance("你好")
        for _ in range(100):
            if self.voice.spoken:
                break
            time.sleep(0.05)
        self.assertEqual(self.voice.spoken, ["脑子答复"])
        chat = [c for c in self.brain_calls if c[0] == "/chat"]
        self.assertEqual(chat[0][1], {"text": "你好", "voice_mode": True})

    def test_internal_computer_endpoint(self):
        self.service.computer_look = lambda q: "看到:" + q
        req = urllib.request.Request(
            "http://127.0.0.1:%d/internal/computer/look" % self.port,
            method="POST",
            data=json.dumps({"question": "屏幕上有什么"}).encode(),
            headers={"Content-Type": "application/json",
                     "X-Core-Token": "test-token"})
        with urllib.request.urlopen(req, timeout=5) as r:
            data = json.loads(r.read().decode())
        self.assertEqual(data["result"], "看到:屏幕上有什么")


if __name__ == "__main__":
    unittest.main()
