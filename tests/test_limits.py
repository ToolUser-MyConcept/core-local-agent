"""P2 回归：输入硬上限与参数校验，模型参数调不高。"""
import os
import pathlib
import tempfile
import types
import unittest
from unittest import mock

import _bootstrap as B

import computer
import executor
import tools


class Limits(unittest.TestCase):
    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.tmp = B.isolate(self._td.name)
        tools.set_context(dict(B.CFG), approve=lambda t, d: True)

    def tearDown(self):
        self._td.cleanup()

    def test_read_file_clamp_and_truncate(self):
        p = self.tmp / "big.txt"
        p.write_text("x" * 50000, encoding="utf-8")
        out = tools.read_file(str(p), max_chars=10 ** 9)
        self.assertLessEqual(len(out), tools.MAX_READ_CHARS + 40)
        self.assertIn("已截断", out)
        out2 = tools.read_file(str(p), max_chars="not-a-number")
        self.assertLessEqual(len(out2), tools.MAX_READ_CHARS + 40)

    def test_list_dir_scan_cap(self):
        d = self.tmp / "many"
        d.mkdir()
        for i in range(30):
            (d / ("f%02d.txt" % i)).write_text("x")
        with mock.patch.object(tools, "MAX_LIST_SCAN", 10):
            out = tools.list_dir(str(d))
        self.assertIn("扫描已达上限", out)

    def test_search_scan_and_pattern(self):
        d = self.tmp / "tree"
        (d / "sub").mkdir(parents=True)
        for i in range(20):
            (d / "sub" / ("a%02d.log" % i)).write_text("x")
        with mock.patch.object(tools, "MAX_SEARCH_SCAN", 5):
            out = tools.search_files(str(d), "*.log", limit=100)
        self.assertIn("已达上限", out)
        self.assertIn("模式不合法", tools.search_files(str(d), "../*.log"))
        self.assertIn("模式不合法", tools.search_files(str(d), "x" * 500))

    def test_http_get_chunked_cap(self):
        body = b"y" * (tools.MAX_FETCH_BYTES + 500000)

        class FakeResp:
            headers = types.SimpleNamespace(
                get_content_charset=lambda: "utf-8")

            def __init__(self):
                self.pos = 0
                self.reads = 0

            def read(self, n=-1):
                self.reads += 1
                chunk = body[self.pos:self.pos + n]
                self.pos += len(chunk)
                return chunk

            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

        resp = FakeResp()
        fake_opener = types.SimpleNamespace(open=lambda req, timeout=0: resp)
        with mock.patch("urllib.request.build_opener",
                        return_value=fake_opener):
            data, _ = tools._http_get("https://example.com/",
                                      max_bytes=10 ** 9)
        self.assertEqual(len(data), tools.MAX_FETCH_BYTES)
        self.assertLess(resp.pos, len(body))  # 没把整个响应读完

    def test_web_fetch_url_and_chars_cap(self):
        self.assertIn("URL 过长",
                      tools.web_fetch("https://example.com/" + "a" * 3000))

    def test_validate_args(self):
        clean, err = tools._validate_args(
            "read_file", {"path": "D:\\x.txt", "max_chars": 10 ** 9})
        self.assertEqual(err, "")
        self.assertEqual(clean["max_chars"], 20000)
        _, err = tools._validate_args("read_file", {"max_chars": 5})
        self.assertIn("必填", err)
        _, err = tools._validate_args(
            "read_file", {"path": 123, "max_chars": 5})
        self.assertIn("字符串", err)
        _, err = tools._validate_args(
            "get_activity", {"minutes": True})
        self.assertIn("整数", err)
        _, err = tools._validate_args(
            "run_command", {"command": "x" * 9000})
        self.assertIn("过长", err)
        _, err = tools._validate_args("mcp_call", {
            "server": "s", "tool": "t",
            "arguments": {"blob": "x" * 70000}})
        self.assertIn("过大", err)
        self.assertIn("参数不合法",
                      tools.run("read_file", {"path": None}))

    def test_tool_output_cap(self):
        with mock.patch.dict(tools._DISPATCH,
                             {"list_dir": lambda a: "z" * 50000}):
            out = tools.run("list_dir", {"path": str(self.tmp)})
        self.assertLessEqual(len(out), tools.MAX_TOOL_OUTPUT + 40)
        self.assertIn("已截断", out)

    def test_command_and_write_length_cap(self):
        r = executor.run_command("x" * (executor.MAX_CMD_CHARS + 1),
                                 dict(B.CFG), approve=lambda t, d: True)
        self.assertIn("命令过长", r)
        r = executor.write_file(str(self.tmp / "a.txt"),
                                "x" * (executor.MAX_WRITE_CHARS + 1),
                                dict(B.CFG), approve=lambda t, d: True)
        self.assertIn("内容过长", r)

    def test_screenshot_width_and_bytes_cap(self):
        # 假 PIL：2560x1600 噪声图，PNG 必超上限，验证缩放循环收敛
        try:
            from PIL import Image
        except ImportError:
            self.skipTest("no PIL")
        import random
        random.seed(1)
        img = Image.frombytes(
            "RGB", (2560, 1600),
            bytes(random.getrandbits(8) for _ in range(2560 * 1600 * 3)))
        fake_grab = types.SimpleNamespace(grab=lambda: img.copy())
        with mock.patch.dict("sys.modules", {"PIL.ImageGrab": fake_grab}):
            import PIL
            old = getattr(PIL, "ImageGrab", None)
            PIL.ImageGrab = fake_grab
            try:
                data, phys = computer.screenshot_png(width=99999)
            finally:
                if old is not None:
                    PIL.ImageGrab = old
        self.assertEqual(phys, (2560, 1600))
        self.assertLessEqual(len(data), computer.MAX_SHOT_BYTES)


if __name__ == "__main__":
    unittest.main()
