"""管家 AI 的配置。

API key 等敏感信息只存在本机 %USERPROFILE%\\.wbagent\\config.json，不上传任何地方。
"""
import json
import os

HOME = os.environ.get("USERPROFILE", os.path.expanduser("~"))
AGENT_DIR = os.path.join(HOME, ".wbagent")
CONFIG_PATH = os.path.join(AGENT_DIR, "config.json")
PERCEPTION_DIR = os.path.join(AGENT_DIR, "perception")
# 仓库根目录：默认按本文件位置推导（code/agent/config.py -> 上两级），
# 可用环境变量 CORE_HOME 覆盖，便于把程序装到任意位置。
REPO_ROOT = os.environ.get(
    "CORE_HOME",
    os.path.dirname(os.path.dirname(os.path.dirname(
        os.path.abspath(__file__)))))
CORE_DIR = os.path.join(REPO_ROOT, "Core")
MEMORY_DIR = os.path.join(CORE_DIR, "记忆")
SOUL_PATH = os.path.join(CORE_DIR, "soul", "SOUL.md")

DEFAULTS = {
    "provider": "deepseek",      # deepseek | anthropic | openai | compatible
    "api_key": "",
    "model": "",
    "base_url": "",
    "hotkey": "Ctrl+Alt+Space",  # 唤醒管家
    "voice_hotkey": "Ctrl+Alt+V",  # 语音指挥：按一下开始说，再按一下结束
    "asr_endpoint": "https://api.deepseek.com/v1/tools/asr",
    "context_minutes": 60,       # 唤醒时注入多少分钟内的详细焦点流水
    "max_tool_rounds": 6,
    "max_tokens": 4096,
    "think_level": "off",        # 思考强度 off/low/medium/high
    "video_enabled": False,      # 思考完成后是否播放动作视频（默认关）
    "expr_idle": True,           # 空闲微表情：唤出后每 expr_interval 秒随机一次
    "expr_interval": 10,
    "breath_idle": True,         # 待机呼吸感（头/身分层微伸缩）
    "anim_fps": 30,              # 微表情交叉淡化帧率
    "live2d_tex": 1024,          # 预留：Live2D 贴图预算 1024p
    "live2d_fps": 30,            # 预留：Live2D 帧率
    # 权限三档：full=完全权限（免审批） approve=需审批 chat=仅聊天
    "permission_mode": "approve",
    "write_roots": [],   # 空=仓库根目录（resolve 时填充）   # 写文件默认范围，范围外审批时特别标注
    "command_timeout": 60,            # 跑命令默认超时（秒）
    "mcp_servers": {},                # {"名字": {"command": "...", "args": [...], "env": {}}}
    "language": "zh",   # 界面语言 zh | en（设置里可切换）
    "activity_collection_enabled": True,  # 窗口活动采集开关（设置里可暂停）
    "activity_retention_days": 7,         # 窗口活动保留天数
    "llm_budget_per_minute": 15,          # 本机请求预算熔断（实际 HTTP 尝试计数）
    "llm_budget_per_day": 450,
    "llm_background_budget_per_day": 50,  # 后台提炼上限，不挤占用户任务
    "llm_user_reserve_per_day": 50,
}

# 2026-12 核实的各家默认模型
PROVIDER_MODELS = {
    "deepseek": "deepseek-flash",      # DeepSeek-V4.1-Flash，便宜、支持工具调用
    "anthropic": "claude-sonnet-5-5",
    "openai": "gpt-6.2-sol",
    "compatible": "deepseek-flash",
}

PROVIDER_BASE = {
    # 注意：DeepSeek 的 base_url 结尾没有 /v1
    "deepseek": "https://api.deepseek.com",
    "anthropic": "https://api.anthropic.com",
    "openai": "https://api.openai.com/v1",
    "compatible": "",   # 用兼容接口时必须自己填 base_url
}


def load():
    cfg = dict(DEFAULTS)
    try:
        with open(CONFIG_PATH, "r", encoding="utf-8") as f:
            cfg.update(json.load(f) or {})
    except FileNotFoundError:
        pass
    except Exception as e:
        print("[config] 读取失败，用默认值: %s" % e)
    return resolve(cfg)


def resolve(cfg):
    p = cfg.get("provider", "anthropic")
    if not cfg.get("model"):
        cfg["model"] = PROVIDER_MODELS.get(p, "")
    if not cfg.get("write_roots"):
        cfg["write_roots"] = [REPO_ROOT]
    if cfg.get("language") not in ("zh", "en"):
        cfg["language"] = "zh"
    if not cfg.get("base_url"):
        cfg["base_url"] = PROVIDER_BASE.get(p, "")
    return cfg


def save(cfg):
    os.makedirs(AGENT_DIR, exist_ok=True)
    with open(CONFIG_PATH, "w", encoding="utf-8") as f:
        json.dump(cfg, f, ensure_ascii=False, indent=2)
    return CONFIG_PATH


def is_ready(cfg):
    return bool(cfg.get("api_key")) and bool(cfg.get("model")) and bool(cfg.get("base_url"))


if __name__ == "__main__":
    c = load()
    print("配置文件: %s" % CONFIG_PATH)
    for k, v in c.items():
        if k == "api_key":
            v = ("已设置，长度 %d" % len(v)) if v else "未设置"
        print("  %-16s %s" % (k, v))
    print("状态: %s" % ("可用" if is_ready(c) else "未配置 API key"))
