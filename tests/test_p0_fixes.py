"""P0 三项回归（2026-12-15 报告）：删系统目录拦截、七天按天聚合、代理统一。"""
import datetime
import os
import unittest

import _bootstrap as B  # noqa: F401

import context
import executor
import policy
import proxyutil


class DeleteSystem(unittest.TestCase):
    def test_variants_denied(self):
        cmds = [
            r"Remove-Item C:\Windows -Recurse -Force",
            r"rm -r -force 'C:\Windows'",
            r'ri "C:\Program Files\OldApp" -Recurse',
            r"del /s /q C:\Windows\Temp\*",
            r"erase C:\Windows\*.dll",
            r"rd /s /q C:\Program Files (x86)\Old",
            r"rmdir /s C:\Win*",
            r"Remove-Item $env:WINDIR -Recurse",
            r"Remove-Item %SystemRoot%\System32 -Recurse",
            r"cd C:\Windows; Remove-Item .\System32 -Recurse",
            r"cd C:\; Remove-Item Windows -Recurse",
            r"Remove-Item ..\Windows -Recurse",
            r"$p='C:\Windows'; Remove-Item $p -Recurse",
            r"Remove-Item D:\core-v2-installed -Recurse",
            r"Remove-Item C:\ -Recurse",
        ]
        for cmd in cmds:
            self.assertTrue(policy.delete_system_reason(cmd), cmd)
            self.assertTrue(executor.hard_deny_command(cmd), cmd)

    def test_normal_allowed(self):
        for cmd in (r"Remove-Item C:\Temp\old.log",
                    r"Get-ChildItem C:\Windows\System32",
                    r"Remove-Item D:\core-v2-backup\tmp.txt"):
            self.assertIsNone(policy.delete_system_reason(cmd), cmd)


class ActivityByDay(unittest.TestCase):
    def test_seven_days_segmented(self):
        base = datetime.datetime(2026, 12, 15, 20, 0, 0)
        segs = []
        for d in range(7):
            t = (base - datetime.timedelta(days=d, hours=2)).timestamp()
            segs.append({"t": t, "time": "", "proc": "chrome.exe",
                         "title": "页", "dur": 3600, "open": False})
        lines = context._agg_focus_by_day(segs)
        text = "\n".join(lines)
        for d in range(7):
            day = (base - datetime.timedelta(days=d)).strftime("%Y-%m-%d")
            self.assertIn("#### " + day, text)
        self.assertIn("累计 1小时0分", text)


class ProxyUnified(unittest.TestCase):
    def setUp(self):
        self._env = {k: os.environ.get(k) for k in proxyutil._ENV_KEYS}
        self._reg = proxyutil._registry_proxy
        proxyutil._CACHE["at"] = 0.0

    def tearDown(self):
        for k, v in self._env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        proxyutil._registry_proxy = self._reg
        proxyutil._CACHE["at"] = 0.0

    def test_dead_env_port_falls_to_registry(self):
        for k in proxyutil._ENV_KEYS:
            os.environ.pop(k, None)
        # 失效本地端口（报告里的 62310 型残留）
        os.environ["HTTPS_PROXY"] = "http://127.0.0.1:62310"
        proxyutil._registry_proxy = lambda: "http://127.0.0.1:7897"
        alive = proxyutil.proxy_alive
        proxyutil.proxy_alive = lambda p: "7897" in p
        try:
            self.assertEqual(proxyutil.resolved_proxy(),
                             "http://127.0.0.1:7897")
        finally:
            proxyutil.proxy_alive = alive

    def test_no_proxy_localhost(self):
        self.assertIn("127.0.0.1", proxyutil.no_proxy_value())
        self.assertIn("localhost", proxyutil.no_proxy_value())


if __name__ == "__main__":
    unittest.main()
