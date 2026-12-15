# -*- coding: utf-8 -*-
"""系统音量回归（2026-12-15 用户规则）：

进了语音也不许 Core 碰系统音量，除非先弹请求窗口经他同意；
拒绝/超时/已退出语音，一律不动。旧逻辑每次语音启动自动解除
静音并抬音量，已移除。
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
        # adjust_audio 只许被审批流调用
        self.assertEqual(src.count("adjust_audio("), 2)  # 定义 + 审批后调用
        self.assertIn("confirm_always", src)

    def test_plan_and_detail(self):
        import voicemode
        plan = voicemode.volume_adjustment_plan(MUTED)
        self.assertEqual(plan, {"render": {"unmute": True, "vol": 0.35}})
        detail = voicemode.volume_request_detail(MUTED, plan)
        self.assertIn("扬声器", detail)
        self.assertIn("解除静音", detail)
        self.assertIn("0% → 35%", detail)
        ok = {"render": {"mute": False, "vol": 0.5},
              "capture": {"mute": False, "vol": 0.9}}
        self.assertEqual(voicemode.volume_adjustment_plan(ok), {})

    def _engine(self, approver):
        import voicemode
        engine = voicemode.VoiceEngine(
            lambda text: None, volume_approver=approver)
        engine._run = lambda: None  # 不开麦、不发声
        return voicemode, engine

    def test_rejected_approval_never_touches_volume(self):
        seen = []
        voicemode, engine = self._engine(
            lambda title, detail: seen.append((title, detail)) or False)
        with mock.patch.object(voicemode, "models_ready", return_value=True), \
                mock.patch.object(voicemode, "audio_state",
                                  return_value=dict(MUTED)), \
                mock.patch.object(voicemode, "adjust_audio") as adjust:
            ok, _ = engine.start()
            self.assertTrue(ok)
            engine._volume_thread.join(timeout=5)
            adjust.assert_not_called()
        self.assertEqual(seen[0][0], "请求调整系统音量")
        self.assertIn("解除静音", seen[0][1])

    def test_approved_adjusts_once(self):
        voicemode, engine = self._engine(lambda title, detail: True)
        with mock.patch.object(voicemode, "models_ready", return_value=True), \
                mock.patch.object(voicemode, "audio_state",
                                  return_value=dict(MUTED)), \
                mock.patch.object(voicemode, "adjust_audio",
                                  return_value={}) as adjust:
            engine.start()
            engine._volume_thread.join(timeout=5)
            adjust.assert_called_once_with(
                {"render": {"unmute": True, "vol": 0.35}})

    def test_approved_after_exit_is_skipped(self):
        holder = {}

        def approve_after_exit(title, detail):
            holder["engine"].active = False  # 审批回来前已退出语音
            return True

        voicemode, engine = self._engine(approve_after_exit)
        holder["engine"] = engine
        with mock.patch.object(voicemode, "models_ready", return_value=True), \
                mock.patch.object(voicemode, "audio_state",
                                  return_value=dict(MUTED)), \
                mock.patch.object(voicemode, "adjust_audio") as adjust:
            engine.start()
            engine._volume_thread.join(timeout=5)
            adjust.assert_not_called()

    def test_no_approval_needed_when_volume_ok(self):
        voicemode, engine = self._engine(
            lambda title, detail: self.fail("不该弹窗"))
        ok_state = {"render": {"mute": False, "vol": 0.5},
                    "capture": {"mute": False, "vol": 0.9}}
        with mock.patch.object(voicemode, "models_ready", return_value=True), \
                mock.patch.object(voicemode, "audio_state",
                                  return_value=ok_state):
            engine.start()
            self.assertIsNone(engine._volume_thread)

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
