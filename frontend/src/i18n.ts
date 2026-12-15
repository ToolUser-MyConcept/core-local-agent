// 界面文案中英文资源，与 code/agent/i18n.py 同源语义；
// 语言存 config.language，切换即时生效并持久化。
export type Lang = "zh" | "en";

const STRINGS: Record<string, Record<Lang, string>> = {
  app_name: { zh: "主机智能体", en: "Core" },
  settings: { zh: "设置", en: "Settings" },
  settings_title: { zh: "主机智能体设置", en: "Core Settings" },
  settings_sub: {
    zh: "Core — Local Agent · 改动即时保存",
    en: "Core — Local Agent · changes save instantly",
  },
  language: { zh: "语言", en: "Language" },
  language_note: { zh: "界面语言，切换即时生效", en: "Interface language, applies immediately" },
  model: { zh: "模型", en: "Model" },
  model_note: { zh: "同一 API 下切换", en: "Switch within the same API" },
  think: { zh: "思考强度", en: "Thinking effort" },
  permission: { zh: "权限档位", en: "Permission mode" },
  perm_full: { zh: "完全权限", en: "Full access" },
  perm_approve: { zh: "需审批", en: "Ask first" },
  perm_chat: { zh: "仅聊天", en: "Chat only" },
  perm_full_desc: {
    zh: "执行命令 / 写文件 / MCP 不再逐项确认（硬拦截仍生效）",
    en: "Commands / file writes / MCP run without per-item confirmation (hard blocks still apply)",
  },
  perm_approve_desc: {
    zh: "执行前弹窗确认；读取类工具免确认",
    en: "Confirm in a dialog before executing; read-only tools skip confirmation",
  },
  perm_chat_desc: { zh: "不暴露执行工具，只聊天", en: "No execution tools exposed, chat only" },
  api_key: { zh: "API Key", en: "API Key" },
  api_key_current: { zh: "当前", en: "Current" },
  api_key_none: { zh: "未配置", en: "Not configured" },
  api_key_hint: { zh: "粘贴 API key", en: "Paste API key" },
  api_key_note: {
    zh: "粘贴新 key 自动识别服务商，验证通过才保存；失败不动原配置",
    en: "Provider auto-detected; saved only after verification, failures leave config untouched",
  },
  auto_detect: { zh: "自动识别", en: "Auto-detect" },
  confirm_switch: { zh: "确认更换", en: "Switch key" },
  verifying: { zh: "验证中…", en: "Verifying…" },
  need_provider: { zh: "这个 key 格式多家通用，请选服务商再确认", en: "This key format is shared; pick a provider first" },
  candidates: { zh: "待审核记忆", en: "Memory review" },
  candidates_note: {
    zh: "确认后才进入正式记忆，删除则丢弃",
    en: "Confirmed ones enter long-term memory; discarded ones are dropped",
  },
  confirm: { zh: "确认", en: "Confirm" },
  discard: { zh: "删除", en: "Discard" },
  candidates_empty: { zh: "暂无待审核候选", en: "No pending candidates" },
  candidates_open: { zh: "查看待审核记忆", en: "Review pending memory" },
  candidates_close: { zh: "收起待审核记忆", en: "Hide pending memory" },
  cat_all: { zh: "全部", en: "All" },
  cat_work: { zh: "工作类", en: "Work" },
  cat_game: { zh: "游戏类", en: "Games" },
  cat_interest: { zh: "用户兴趣类", en: "Interests" },
  cat_daily: { zh: "日常类", en: "Daily" },
  cat_other: { zh: "其他", en: "Other" },
  privacy: { zh: "隐私与请求预算", en: "Privacy & request budget" },
  record_activity: { zh: "记录窗口活动（暂停后不采集）", en: "Record window activity (pausing stops collection)" },
  delete_activity: { zh: "删除最近活动记录", en: "Delete recent activity" },
  deleted: { zh: "已删除 %d 项", en: "Deleted %d item(s)" },
  quit: { zh: "退出主机智能体", en: "Quit Core" },
  autostart: { zh: "开机自启", en: "Start on boot" },
  autostart_note: {
    zh: "登录 Windows 后自动启动主机智能体",
    en: "Start Core automatically after signing in to Windows",
  },
  autostart_sw: { zh: "开机自动启动", en: "Start on sign-in" },
  approve_title: { zh: "主机智能体请求执行", en: "Core requests to execute" },
  approve_yes: { zh: "同意执行", en: "Approve" },
  approve_no: { zh: "拒绝", en: "Reject" },
  input_hint: { zh: "Enter 发送 · Ctrl+Alt+V 语音 · Ctrl+Alt+Space 收起", en: "Enter send · Ctrl+Alt+V voice · Ctrl+Alt+Space hide" },
  send: { zh: "发送", en: "Send" },
  thinking: { zh: "思考中…", en: "Thinking…" },
  voice: { zh: "语音通话", en: "Voice call" },
  history: { zh: "历史", en: "History" },
  chat_history: { zh: "聊天记录", en: "Chat history" },
  back: { zh: "返回", en: "Back" },
  hist_today: { zh: "今日", en: "Today" },
  hist_yesterday: { zh: "昨日", en: "Yesterday" },
  hist_earlier: { zh: "两天之前", en: "Earlier" },
  hist_empty: { zh: "这一天没有对话记录", en: "No conversations on this day" },
  hist_readonly: { zh: "历史记录只读，切回「今日」继续对话", en: "History is read-only — switch to Today to chat" },
  service_down: {
    zh: "本地服务未连接：请确认 Core 本地服务已启动（Tauri 壳会自动拉起）",
    en: "Local service unreachable: make sure the Core local service is running (the Tauri shell starts it)",
  },
  no_key_note: {
    zh: "还没配置 API key，去设置里粘贴一个即可开始",
    en: "No API key yet — paste one in Settings to get started",
  },
};

export function t(key: string, lang: Lang): string {
  const entry = STRINGS[key];
  if (!entry) return key;
  return entry[lang] ?? entry.zh ?? key;
}
