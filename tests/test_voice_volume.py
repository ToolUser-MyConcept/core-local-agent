# -*- coding: utf-8 -*-
"""系统音量回归（2026-12-15 用户规则，晚间修订）：

音量申请窗已关闭：进/出语音都不弹申请、不调系统音量，只读
记录；没指令绝不碰。adjust_audio 仅保留给未来显式用户指令，
且必须先经 confirm_always 审批（门控本身不动）。
"""
import pathlib
import tempfile
import unittest
from unittest import mock

import _bootstrap

ROOT = pathlib.Path(__file__).resolve().parent.parent
MUTED = {"render": {"mute": True, "vol": 0.0},
         "capture": {"mute": False, "vol": 1.0}}


class VoiceVolumeTest(unittest.TestCase):
    def test_volume_writes_only_in_adjust_audio(self):
        src = (ROOT / "code" / "agent" / "voicemode.py").read_text(
            encoding="utf-8")
        self.assertIn("def audio_state():", src)
        self.assertNotIn("def ensure_audio", src)
        self.assertNotIn("ensure_audio()", src)
        # 写方法 vtable 14=SetMute, 7=SetMasterVolumeScalar 只许出现在
        # adjust_audio（审批通过后唯一入口）里
        adjust = src[src.index("def adjust_audio"):]
        before = src[:src.index("def adjust_audio")]
        self.assertNotIn("vt(vol, 14", before)
        self.assertNotIn("vt(vol, 7", before)
        self.assertIn("vt(vol, 14", adjust)
        self.assertIn("vt(vol, 7", adjust)
        # 语音进出绝不调用 adjust_audio、不弹申请窗
        self.assertEqual(src.count("adjust_audio("), 1)  # 仅定义，无调用方
        self.assertNotIn("_request_volume_adjustment", src)
        self.assertNotIn("volume_approver", src)
        self.assertNotIn("请求调整系统音量", src)
        self.assertIn("confirm_always", src)  # 显式指令审批门保留

    def test_plan_and_detail(self):
        import voicemode
        plan = voicemode.volume_adjustment_plan(MUTED)
        self.assertEqual(plan, {"render": {"unmute": True, "vol": 0.35}})
        ok = {"render": {"mute": False, "vol": 0.5},
              "capture": {"mute": False, "vol": 0.9}}
        self.assertEqual(voicemode.volume_adjustment_plan(ok), {})

    def test_muted_start_stop_never_requests_or_adjusts(self):
        import voicemode
        engine = voicemode.VoiceEngine(lambda text: None)
        engine._run = lambda: None  # 不开麦、不发声
        with mock.patch.object(voicemode, "models_ready", return_value=True), \
                mock.patch.object(voicemode, "audio_state",
                                  return_value=dict(MUTED)) as state, \
                mock.patch.object(voicemode, "adjust_audio") as adjust:
            ok, _ = engine.start()
            self.assertTrue(ok)
            engine.stop()
            adjust.assert_not_called()
            self.assertEqual(state.call_count, 2)  # 进/出各只读记录一次

    def test_voice_start_stop_source_logged(self):
        import service as svc

        class FakeVoice:
            def __init__(self, on_utt, on_state, on_err):
                self.on_state = on_state

            def start(self):
                self.on_state("listening")
                return True, ""

            def stop(self):
                self.on_state("off")

        with tempfile.TemporaryDirectory() as tmp:
            _bootstrap.isolate(tmp)
            service = svc.CoreService(
                cfg=dict(_bootstrap.CFG),
                brain_factory=lambda c, a: None,
                voice_factory=lambda u, s, e: FakeVoice(u, s, e),
                save_cfg=lambda c: None)
            service.voice_start(source="hotkey")
            service.voice_stop(source="frontend")
            service.voice_start(source="bogus")
            log = pathlib.Path(svc.VOICE_LOG_PATH).read_text(
                encoding="utf-8")
            self.assertIn("voice_start requested source=hotkey", log)
            self.assertIn("voice_stop requested source=frontend", log)
            self.assertIn("voice_start requested source=unknown", log)


if __name__ == "__main__":
    unittest.main()
