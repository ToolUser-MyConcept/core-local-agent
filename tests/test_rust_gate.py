# -*- coding: utf-8 -*-
"""第二阶段 Rust 门控客户端测试：未启用回退、拒绝透传、不可达拒绝。"""
import json
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import _bootstrap  # noqa: F401
import rust_gate


class RustGateTest(unittest.TestCase):
    def setUp(self):
        self._url, self._token = rust_gate._URL, rust_gate._TOKEN

    def tearDown(self):
        rust_gate._URL, rust_gate._TOKEN = self._url, self._token

    def test_disabled_falls_back(self):
        rust_gate._URL, rust_gate._TOKEN = "", ""
        self.assertIsNone(rust_gate.check("command", command="reg add x"))
        self.assertIsNone(rust_gate.gate_exec("run_command", "t", "d"))
        self.assertIsNone(rust_gate.approve("t", "d"))
        self.assertEqual(rust_gate.scheduler_acquire(), "")

    def test_deny_passthrough_and_unreachable_denies(self):
        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                self.rfile.read(length)
                body = json.dumps({
                    "allowed": False, "decision": "hard-denied:改注册表",
                    "reason": "硬拦截：改注册表。这类操作任何档位都不执行。",
                    "mode": "full"}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            rust_gate._URL = "http://127.0.0.1:%d" % srv.server_address[1]
            rust_gate._TOKEN = "test-token"
            why = rust_gate.check("command", command="reg add HKCU\\X")
            self.assertIn("改注册表", why)
            ok, msg = rust_gate.gate_exec("run_command", "运行命令", "reg add")
            self.assertFalse(ok)
            self.assertIn("硬拦截", msg)
        finally:
            srv.shutdown()
        # 门控不可达：拒绝执行，不静默放行
        rust_gate._URL = "http://127.0.0.1:1"
        why = rust_gate.check("command", command="Get-Date")
        self.assertIn("不可达", why)
        ok, _ = rust_gate.gate_exec("run_command", "运行命令", "Get-Date")
        self.assertFalse(ok)


if __name__ == "__main__":
    unittest.main()
