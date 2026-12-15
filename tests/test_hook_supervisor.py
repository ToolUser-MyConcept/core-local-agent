# -*- coding: utf-8 -*-
"""活动采集托管回归（2026-12-15）：v2 桥启动拉起 focus_hook，
心跳新鲜不重复拉，隐私暂停文件按 cfg 同步。"""
import pathlib
import tempfile
import time
import unittest

import _bootstrap


class _Proc:
    def __init__(self, alive=True):
        self._alive = alive

    def poll(self):
        return None if self._alive else 3


class HookSupervisorTest(unittest.TestCase):
    def _setup(self, tmp):
        import service as svc
        _bootstrap.isolate(tmp)
        svc.HOOK_HEARTBEAT = str(pathlib.Path(tmp) / "hook.heartbeat")
        svc.HOOK_LOG = str(pathlib.Path(tmp) / "hook_supervisor.log")
        return svc

    def test_stale_heartbeat_spawns_hook(self):
        with tempfile.TemporaryDirectory() as tmp:
            svc = self._setup(tmp)
            pathlib.Path(svc.HOOK_HEARTBEAT).write_text(
                str(time.time() - 3600), encoding="utf-8")
            calls = []
            svc._hook_supervisor_loop(
                cfg={}, spawn=lambda: calls.append(1) or _Proc(),
                interval=0, iterations=1)
            self.assertEqual(len(calls), 1)

    def test_fresh_heartbeat_no_spawn(self):
        with tempfile.TemporaryDirectory() as tmp:
            svc = self._setup(tmp)
            pathlib.Path(svc.HOOK_HEARTBEAT).write_text(
                str(time.time()), encoding="utf-8")
            svc._hook_supervisor_loop(
                cfg={}, spawn=lambda: self.fail("不该重复拉钩子"),
                interval=0, iterations=1)

    def test_privacy_pause_synced_from_cfg(self):
        import privacy
        with tempfile.TemporaryDirectory() as tmp:
            svc = self._setup(tmp)
            pathlib.Path(svc.HOOK_HEARTBEAT).write_text(
                str(time.time()), encoding="utf-8")
            svc._hook_supervisor_loop(
                cfg={"activity_collection_enabled": False},
                spawn=lambda: _Proc(), interval=0, iterations=1)
            self.assertTrue(pathlib.Path(privacy.PAUSE_FILE).exists())
            svc._hook_supervisor_loop(
                cfg={"activity_collection_enabled": True},
                spawn=lambda: _Proc(), interval=0, iterations=1)
            self.assertFalse(pathlib.Path(privacy.PAUSE_FILE).exists())


if __name__ == "__main__":
    unittest.main()
