# -*- coding: utf-8 -*-
"""第三阶段执行层桥接测试：Python 工具改走 Rust 执行引擎接口。

用假 exec_call 替身验证路由与格式化，不碰真实桌面/命令。
"""
import base64
import tempfile
import unittest

import _bootstrap  # noqa: F401
import computer
import executor
import rust_gate
import tools


class ExecBridgeTest(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self._orig = rust_gate.exec_call
        self.tmp = tempfile.mkdtemp()
        _bootstrap.isolate(self.tmp)
        tools.set_context(dict(_bootstrap.CFG), approve=lambda t, d: True)

    def tearDown(self):
        rust_gate.exec_call = self._orig

    def fake(self, responses):
        def _call(route, body, timeout=320):
            self.calls.append((route, body))
            return responses.get(route)
        rust_gate.exec_call = _call

    def test_command_and_write_route_to_rust(self):
        self.fake({
            "/exec/command": {"ok": True, "exit_code": 0, "output": "hello"},
            "/exec/file/write": {"ok": True, "path": "D:\\x.txt", "chars": 3},
        })
        out = executor.run_command("Write-Output hello", dict(_bootstrap.CFG))
        self.assertEqual(out, "exit=0\nhello")
        out = executor.write_file("D:\\x.txt", "abc", dict(_bootstrap.CFG))
        self.assertIn("已写入", out)
        self.assertEqual([c[0] for c in self.calls],
                         ["/exec/command", "/exec/file/write"])
        # 硬拦截在 Python 第二道先拦，不进 Rust
        out = executor.run_command("reg add HKCU\\X", dict(_bootstrap.CFG))
        self.assertIn("硬拦截", out)
        self.assertEqual(len(self.calls), 2)

    def test_read_list_search_route_to_rust(self):
        self.fake({
            "/exec/file/read": {"ok": True, "text": "内容", "truncated": True},
            "/exec/file/list": {"ok": True, "total_scanned": 2, "truncated": False,
                                "entries": [
                                    {"name": "a.txt", "is_dir": False,
                                     "size": 5, "mtime": 0},
                                    {"name": "sub", "is_dir": True,
                                     "size": 0, "mtime": 0}]},
            "/exec/file/search": {"ok": True, "scanned": 9, "truncated": False,
                                  "hits": [{"path": "D:\\a.txt", "size": 5,
                                            "mtime": 0}]},
        })
        self.assertIn("已截断", tools.read_file("D:\\a.txt"))
        listing = tools.list_dir("D:\\")
        self.assertIn("[目录]  sub", listing)
        self.assertIn("a.txt", tools.search_files("D:\\", "*.txt"))

    def test_screenshot_and_input_route_to_rust(self):
        png = b"\x89PNG-fake"
        self.fake({
            "/exec/screenshot": {
                "ok": True,
                "png_base64": base64.b64encode(png).decode(),
                "phys_width": 2560, "phys_height": 1600},
            "/exec/input": {"ok": True, "action": "click"},
        })
        data, phys = computer.screenshot_png(purpose="takeover")
        self.assertEqual(data, png)
        self.assertEqual(phys, (2560, 1600))
        self.assertEqual(self.calls[0][1]["purpose"], "takeover")
        computer._execute("click", {"x": 500, "y": 500})
        self.assertEqual(self.calls[1][0], "/exec/input")

    def test_rust_denial_surfaces(self):
        self.fake({"/exec/command": {"ok": False, "error": "用户拒绝了这次操作。"}})
        out = executor.run_command("Get-Date", dict(_bootstrap.CFG))
        self.assertIn("用户拒绝", out)


if __name__ == "__main__":
    unittest.main()
