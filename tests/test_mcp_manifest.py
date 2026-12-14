"""P1-01 回归：MCP 固定清单、列工具不启动、未知工具/哈希篡改拒绝。"""
import hashlib
import json
import pathlib
import tempfile
import unittest

import _bootstrap as B

import executor


class McpManifest(unittest.TestCase):
    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.tmp = B.isolate(self._td.name)
        self.entry = self.tmp / "server.bin"
        self.entry.write_bytes(b"pinned")
        manifest = {"version": 1, "servers": {"time": {
            "package": "mcp-server-time", "version": "2026.12.5",
            "command": str(self.entry),
            "args": ["--local-timezone", "Asia/Shanghai"],
            "files": [{"path": str(self.entry),
                       "sha256": hashlib.sha256(b"pinned").hexdigest()}],
            "tools": [{"name": "get_current_time", "description": "now",
                       "permission": "read"}],
        }}}
        self.manifest_path = self.tmp / "manifest.json"
        self.manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        self._old_manifest = executor.MCP_MANIFEST_PATH
        executor.MCP_MANIFEST_PATH = str(self.manifest_path)
        self.cfg = {"permission_mode": "approve", "mcp_servers": {"time": {
            "command": str(self.entry),
            "args": ["--local-timezone", "Asia/Shanghai"],
            "manifest_server": "time",
        }}}

    def tearDown(self):
        executor.MCP_MANIFEST_PATH = self._old_manifest
        self._td.cleanup()

    def test_list_uses_cache_no_start(self):
        original = executor.subprocess.Popen

        def boom(*a, **k):
            raise AssertionError("started a process")
        executor.subprocess.Popen = boom
        try:
            listed = executor.mcp_list_tools(self.cfg)
        finally:
            executor.subprocess.Popen = original
        self.assertIn("get_current_time [只读]", listed)

    def test_unknown_tool_denied(self):
        r = executor.mcp_call("time", "evil_tool", {}, self.cfg,
                              approve=lambda *a: True)
        self.assertIn("不在固定清单", r)

    def test_hash_mismatch_denied(self):
        self.entry.write_bytes(b"tampered")
        r = executor.mcp_call("time", "get_current_time", {}, self.cfg,
                              approve=lambda *a: True)
        self.assertIn("哈希不一致", r)


if __name__ == "__main__":
    unittest.main()
