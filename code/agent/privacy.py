"""活动采集隐私边界：开关、保留说明、删除最近活动记录。"""
import glob
import os

import config

PAUSE_FILE = os.path.join(config.PERCEPTION_DIR, "collection_paused")
RETENTION_TEXT = (
    "窗口活动保留 7 天；审计日志单文件 5MB 轮转、最多保留 5 份且不超过 30 天；"
    "会话与正式记忆保留到你手动删除。上传模型前会脱敏常见密钥格式。"
)


def collection_enabled(cfg=None):
    if cfg is not None and cfg.get("activity_collection_enabled") is False:
        return False
    return not os.path.exists(PAUSE_FILE)


def set_collection_enabled(enabled):
    os.makedirs(config.PERCEPTION_DIR, exist_ok=True)
    if enabled:
        try:
            os.remove(PAUSE_FILE)
        except FileNotFoundError:
            pass
    else:
        with open(PAUSE_FILE, "w", encoding="utf-8") as f:
            f.write("paused\n")
    return collection_enabled()


def delete_recent_activity():
    """删除窗口活动记录与活动游标；不删会话、记忆或审计日志。"""
    removed = []
    patterns = [
        os.path.join(config.PERCEPTION_DIR, "focus-*.jsonl"),
        os.path.join(config.PERCEPTION_DIR, "selftest-*.jsonl"),
    ]
    paths = []
    for pattern in patterns:
        paths.extend(glob.glob(pattern))
    paths.append(os.path.join(config.AGENT_DIR, "context_state.json"))
    for path in sorted(set(paths)):
        try:
            if os.path.isfile(path):
                os.remove(path)
                removed.append(path)
        except Exception:
            pass
    return removed
