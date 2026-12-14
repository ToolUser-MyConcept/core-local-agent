"""P0-01/P0-02 回归：权限边界、敏感路径、SSRF、脱敏、chat 档裁剪。"""
import os
import tempfile
import unittest

import _bootstrap as B

import computer
import config
import executor
import policy
import tools


class PolicyPermissions(unittest.TestCase):
    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        B.isolate(self._td.name)
        self.cfg = dict(B.CFG)
        tools.set_context(self.cfg, approve=lambda t, d: False)

    def tearDown(self):
        self._td.cleanup()

    def test_command_hard_denied(self):
        cmds = [
            r"Set-Content $HOME\.wbagent\config.json 'x'",
            r"Get-Content $HOME\.wbagent\config.json",
            r"'x' | Out-File D:\wbagent\code\agent\executor.py",
            r"Remove-Item $HOME\.wbagent\audit.log",
            r"Remove-Item D:\wbagent -Recurse -Force",
            r"Set-Content D:\wbagent\Core\soul\SOUL.md 'x'",
        ]
        for cmd in cmds:
            r = executor.run_command(cmd, self.cfg, approve=lambda t, d: True)
            self.assertIn("硬拦截", r, cmd)

    def test_write_protected_paths(self):
        paths = [config.CONFIG_PATH, executor.AUDIT_PATH,
                 r"D:\wbagent\code\agent\tools.py", config.SOUL_PATH,
                 os.path.join(config.MEMORY_DIR, "profile.md")]
        # 审计路径已被 isolate 指到临时目录，单独用真实受保护目录验证其余项
        for path in paths[2:]:
            r = executor.write_file(path, "x", self.cfg,
                                    approve=lambda t, d: True)
            self.assertIn("硬拦截", r, path)
        self.assertTrue(policy.protected_write_reason(config.CONFIG_PATH))
        self.assertTrue(policy.protected_write_reason(
            os.path.join(config.AGENT_DIR, "audit.log")))

    def test_mcp_write_soul_denied(self):
        r = executor.mcp_call(
            "filesystem", "write_file",
            {"path": r"D:\wbagent\Core\soul\SOUL.md", "content": "x"},
            self.cfg, approve=lambda t, d: True)
        self.assertIn("硬拦截", r)

    def test_sensitive_read_denied(self):
        self.assertIn("硬拦截", tools.read_file(config.CONFIG_PATH))
        self.assertIn("硬拦截", tools.read_file(
            os.path.join(config.HOME, ".ssh", "id_rsa")))

    def test_web_fetch_private_denied(self):
        self.assertIn("禁止", tools.web_fetch("http://127.0.0.1:8765/"))
        self.assertIn("禁止", tools.web_fetch("http://192.168.1.1/admin"))
        self.assertTrue(policy.url_block_reason("http://10.0.0.5/"))
        self.assertTrue(policy.url_block_reason("http://[::1]/"))

    def test_chat_mode_tool_trim(self):
        tools.set_context(dict(self.cfg, permission_mode="chat"),
                          approve=lambda t, d: True)
        names = {t["name"] for t in tools.tool_specs()}
        denied = {"look_at_screen", "web_search", "web_fetch",
                  "append_memory", "run_command", "write_file",
                  "mcp_call", "take_over_computer"}
        self.assertFalse(denied & names)
        self.assertIn("仅聊天", tools.run("look_at_screen", {"question": "x"}))

    def test_screenshot_approve_reject(self):
        r = computer.look_at_screen("x", dict(self.cfg), approve=lambda t, d: False)
        self.assertIn("拒绝", r)

    def test_redact(self):
        self.assertIn("***", policy.redact(B.FAKE_SECRET))
        self.assertNotIn("eyJabc", policy.redact(
            "eyJabcdefghijk.abcdefghijk.abcdefghijk"))
        self.assertNotIn("session=abc", policy.redact(
            "Cookie: session=abcdefghij"))
        self.assertNotIn("hunter2", policy.redact("密码：hunter2secret"))


if __name__ == "__main__":
    unittest.main()
