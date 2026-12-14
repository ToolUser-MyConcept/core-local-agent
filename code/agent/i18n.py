# -*- coding: utf-8 -*-
"""界面文案中英文资源。语言存 config.json 的 language 字段（zh|en，默认 zh）。

用法：from i18n import t; t("settings_title", cfg.get("language", "zh"))
缺失的键回退中文，再缺失回退键名本身，绝不抛错。
"""

STRINGS = {
    "app_name":        {"zh": "主机智能体", "en": "Core"},
    "settings_title":  {"zh": "主机智能体设置", "en": "Core Settings"},
    "settings_sub":    {"zh": "Core — Local Agent · 改动即时保存",
                        "en": "Core — Local Agent · changes save instantly"},
    "language":        {"zh": "语言", "en": "Language"},
    "language_note":   {"zh": "界面语言，切换即时生效",
                        "en": "Interface language, applies immediately"},
    "model":           {"zh": "模型", "en": "Model"},
    "model_note":      {"zh": "同一 API 下切换",
                        "en": "Switch within the same API"},
    "think":           {"zh": "思考强度", "en": "Thinking effort"},
    "permission":      {"zh": "权限档位", "en": "Permission mode"},
    "perm_full":       {"zh": "完全权限", "en": "Full access"},
    "perm_approve":    {"zh": "需审批", "en": "Ask first"},
    "perm_chat":       {"zh": "仅聊天", "en": "Chat only"},
    "perm_full_desc":  {"zh": "执行命令 / 写文件 / MCP 不再逐项确认（硬拦截仍生效）",
                        "en": "Commands / file writes / MCP run without per-item confirmation (hard blocks still apply)"},
    "perm_approve_desc": {"zh": "执行前弹窗确认；读取类工具免确认",
                          "en": "Confirm in a dialog before executing; read-only tools skip confirmation"},
    "perm_chat_desc":  {"zh": "不暴露执行工具，只聊天",
                        "en": "No execution tools exposed, chat only"},
    "api_key_note":    {"zh": "当前：%s · %s（粘贴新 key 自动识别服务商，验证通过才保存并自动重启）",
                        "en": "Current: %s · %s (paste a new key; provider auto-detected, saved and restarted only after verification)"},
    "api_key_hint":    {"zh": "粘贴 API key", "en": "Paste API key"},
    "auto_detect":     {"zh": "自动识别", "en": "Auto-detect"},
    "confirm_switch":  {"zh": "确认更换", "en": "Switch key"},
    "verifying":       {"zh": "验证中…", "en": "Verifying…"},
    "candidates":      {"zh": "待审核记忆", "en": "Memory review"},
    "candidates_note": {"zh": "当前 %d 条候选，确认后才进入正式记忆",
                        "en": "%d candidate(s); confirmed ones enter long-term memory"},
    "open_review":     {"zh": "打开审核", "en": "Open review"},
    "privacy":         {"zh": "隐私与请求预算", "en": "Privacy & request budget"},
    "record_activity": {"zh": "记录窗口活动（暂停后不采集）",
                        "en": "Record window activity (pausing stops collection)"},
    "delete_activity": {"zh": "删除最近活动记录", "en": "Delete recent activity"},
    "autostart":       {"zh": "开机自启", "en": "Start on boot"},
    "autostart_note":  {"zh": "登录 Windows 后自动启动，崩溃自动拉起",
                        "en": "Starts after Windows sign-in; auto-restarts on crash"},
    "autostart_sw":    {"zh": "开机自动启动主机智能体", "en": "Start Core on sign-in"},
    "hotkeys":         {"zh": "热键：%s 唤醒 · %s 语音指挥",
                        "en": "Hotkeys: %s summon · %s voice"},
    "panel_note":      {"zh": "面板固定于屏幕右下角（宽1/4·高80%）",
                        "en": "Panel docked bottom-right (1/4 width · 80% height)"},
    "quit":            {"zh": "退出主机智能体", "en": "Quit Core"},
    "approve_title":   {"zh": "主机智能体请求执行", "en": "Core requests to execute"},
    "approve_yes":     {"zh": "同意执行", "en": "Approve"},
    "approve_no":      {"zh": "拒绝", "en": "Reject"},
    "input_hint":      {"zh": "Enter 发送 · Esc 收起 · 空格 语音通话",
                        "en": "Enter send · Esc hide · Space voice call"},
    "thinking":        {"zh": "思考中", "en": "Thinking"},
    "no_answer":       {"zh": "（没有回答）", "en": "(no answer)"},
}

LANGUAGES = [("中文", "zh"), ("English", "en")]


def t(key, lang="zh"):
    entry = STRINGS.get(key)
    if not entry:
        return key
    return entry.get(lang) or entry.get("zh") or key
