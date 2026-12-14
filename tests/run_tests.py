#!/usr/bin/env python3
"""Core 回归测试一键运行：python tests/run_tests.py

覆盖审计 P0（权限/敏感/记忆候选）、P1（MCP 清单/429/预算/游标/隐私）、
P2（输入硬上限/参数校验）。不调用模型、不消耗额度、不碰真实记忆与配置。
退出码 0 = 全过。
"""
import pathlib
import sys
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))


def main():
    suite = unittest.TestLoader().discover(
        start_dir=str(HERE), pattern="test_*.py", top_level_dir=str(HERE))
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    total = result.testsRun
    passed = total - len(result.failures) - len(result.errors)
    print("\nTOTAL %d/%d PASS (%.0f%%)" % (
        passed, total, 100.0 * passed / total if total else 0))
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
