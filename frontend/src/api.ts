// 本地服务桥客户端：Tauri 壳拉起 Rust 脑子服务并经 service_info
// 命令转交 {port, token}；浏览器单独调试时用 ?port=&token= 参数。
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

export interface CoreState {
  provider_label: string;
  provider: string;
  model: string;
  has_key: boolean;
  ready: boolean;
  language: "zh" | "en";
  permission_mode: "full" | "approve" | "chat";
  sandbox_mode: "readonly" | "workspace" | "unrestricted";
  approval_policy: "always" | "on_escalation" | "never";
  approval_cache: string[];
  hard_allowlist: string[];
  think_level: "off" | "low" | "medium" | "high";
  running_apps_enabled: boolean;
  desktop_awareness_enabled: boolean;
  activity_collection_enabled: boolean;
  candidates: number;
  voice_state: string;
  tts_engine: "edge" | "matcha" | "sapi";
  tts_voice: string;
  tts_offline_voice: "standard" | "deep" | "bright";
  hotkey: string;
  voice_hotkey: string;
  budget: Record<string, unknown>;
  retention_text: string;
  perception?: string;
  perception_suggestions?: string[];
  reply_suggestions?: string[];
  batteries?: {
    mouse: { percent: number | null; name: string; status?: string } | null;
    keyboard: { percent: number | null; name: string; status?: string } | null;
  };
  version?: string;
  build_time?: number;
  build_hash?: string;
}

export interface CoreEvent {
  seq: number;
  type: string;
  [k: string]: unknown;
}

export interface Candidate {
  id: string;
  ts: string;
  target: string;
  text: string;
  source: string;
  evidence: string;
  category?: string;
}

let base = "";
let token = "";
let gateBase = "";
let gateToken = "";
let initPromise: Promise<void> | null = null;

export function initApi(): Promise<void> {
  // 单例：三个窗口/轮询共用同一次初始化，未就绪时所有 call 等它，
  // 避免 base 为空时相对路径请求打到 tauri.localhost 拿到 HTML 假成功
  // （2026-12-15 面板空白根因：/state 返回 index.html 被当成空状态，
  // 随后 /history 的 messages 为 undefined，渲染 .map 崩掉整个面板）。
  if (!initPromise) {
    initPromise = doInitApi().catch((e) => {
      initPromise = null; // 失败不钉死，下次调用重试
      throw e;
    });
  }
  return initPromise;
}

async function doInitApi(): Promise<void> {
  const params = new URLSearchParams(location.search);
  if (params.get("port")) {
    base = `http://127.0.0.1:${params.get("port")}`;
    token = params.get("token") ?? "";
    return;
  }
  // 壳 setup 拉起 Rust 服务需要时间，界面可能先加载：重试等就绪
  let lastErr: unknown = null;
  for (let i = 0; i < 60; i++) {
    try {
      const info = await invoke<{ port: number; token: string }>(
        "service_info",
      );
      base = `http://127.0.0.1:${info.port}`;
      token = info.token;
      // 第二阶段：Rust 核心门控（审批注册表在 Rust）
      try {
        const gate = await invoke<{ port: number; token: string }>("gate_info");
        gateBase = `http://127.0.0.1:${gate.port}`;
        gateToken = gate.token;
      } catch {
        gateBase = "";
      }
      return;
    } catch (e) {
      lastErr = e;
      await new Promise((r) => setTimeout(r, 500));
    }
  }
  throw lastErr instanceof Error ? lastErr : new Error(String(lastErr));
}

async function call<T>(method: string, path: string, body?: unknown): Promise<T> {
  if (!base) await initApi();
  const resp = await fetch(base + path, {
    method,
    headers: { "Content-Type": "application/json", "X-Core-Token": token },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  // 严格 JSON：非 JSON 响应（如误打到静态页返回的 HTML）直接报错，
  // 不许当成空对象假成功塞给界面。
  const text = await resp.text();
  let data: (T & { error?: string }) | null = null;
  try {
    data = JSON.parse(text) as T & { error?: string };
  } catch {
    throw new Error(`本地服务返回非 JSON（HTTP ${resp.status}）`);
  }
  if (!resp.ok) throw new Error(data?.error ?? `HTTP ${resp.status}`);
  return data as T;
}

export const api = {
  state: () => call<CoreState>("GET", "/state"),
  history: () =>
    call<{
      messages: { role: string; content: string }[];
      groups?: Record<
        "today" | "yesterday" | "earlier",
        { role: string; content: string; ts?: string; date?: string }[]
      >;
    }>("GET", "/history"),
  events: (since: number) =>
    call<{ events: CoreEvent[]; seq: number }>("GET", `/events?since=${since}`),
  chat: (text: string) => call<{ job: string }>("POST", "/chat", { text }),
  cancelChat: (job: string) => call<{ ok: boolean }>("POST", "/chat/cancel", { job }),
  job: (id: string) =>
    call<import("./TaskProgress").Progress & { status: string; answer: string; error: string }>(
      "GET",
      `/job?id=${encodeURIComponent(id)}`,
    ),
  approve: async (id: string, approved: boolean, remember = false, taskOnly = false) => {
    // Rust 审批注册表优先（Tauri command 直连）；HTTP 审批兜底
    try {
      const ok = await invoke<boolean>("approval_decide", { id, approved, remember, taskOnly });
      if (ok) return { ok: true };
    } catch {
      /* 继续兜底 */
    }
    if (gateBase) {
      const resp = await fetch(gateBase + "/approval/decide", {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-Core-Token": gateToken },
        body: JSON.stringify({ id, approved, remember, taskOnly }),
      });
      if (resp.ok) return { ok: true };
    }
    return call<{ ok: boolean }>("POST", "/approve", { id, approved, remember, taskOnly });
  },
  gatePending: async (): Promise<
    { id: string; title: string; detail: string; cacheable?: boolean; voice_once?: boolean; task_scope?: string }[]
  > => {
    try {
      return await invoke<
        { id: string; title: string; detail: string; cacheable?: boolean; voice_once?: boolean; task_scope?: string }[]
      >("approval_pending");
    } catch {
      /* 继续 HTTP 兜底 */
    }
    if (!gateBase) return [];
    const resp = await fetch(gateBase + "/approval/pending", {
      headers: { "X-Core-Token": gateToken },
    });
    if (!resp.ok) return [];
    const data = (await resp.json()) as {
      pending: { id: string; title: string; detail: string; cacheable?: boolean; voice_once?: boolean; task_scope?: string }[];
    };
    return data.pending ?? [];
  },
  settings: (patch: Record<string, unknown>) =>
    call<CoreState>("POST", "/settings", patch),
  apiKey: (key: string, provider?: string) =>
    call<{
      ok: boolean;
      error?: string;
      need_provider?: boolean;
      options?: string[];
      restarting?: boolean;
      state?: CoreState;
    }>("POST", "/api-key", { key, provider }),
  candidates: () => call<{ candidates: Candidate[] }>("GET", "/candidates"),
  decideCandidate: (id: string, confirm: boolean) =>
    call<{ ok: boolean; message: string; candidates: number }>(
      "POST",
      "/candidates/decide",
      { id, confirm },
    ),
  suggestions: (kind: "perception" | "reply") =>
    call<{ kind: string; suggestions: string[]; source: string }>(
      "POST",
      "/suggestions",
      { kind },
    ),
  deleteActivity: () =>
    call<{ ok: boolean; removed: number }>("POST", "/activity/delete", {}),
  voiceStart: () => call<CoreState>("POST", "/voice/start", { source: "frontend" }),
  voiceStop: () => call<CoreState>("POST", "/voice/stop", { source: "frontend" }),
  voicePreview: (sel: Record<string, unknown>) =>
    call<{ ok: boolean }>("POST", "/voice/preview", sel),
};

/** Tauri 窗口控制（浏览器调试时静默跳过）。 */
export async function showWindow(label: string): Promise<void> {
  try {
    await invoke("show_window", { label });
  } catch {
    location.hash = label === "main" ? "#/" : `#/${label}`;
  }
}

/** 语音窗拖动手柄：按住拖动整个窗口（拖球本身仍转球）。 */
export async function startDragSelf(): Promise<void> {
  try {
    await getCurrentWindow().startDragging();
  } catch {
    /* 浏览器调试无窗口可拖 */
  }
}

export async function hideSelf(): Promise<void> {
  try {
    await invoke("hide_self");
  } catch {
    /* 浏览器调试无窗口可收 */
  }
}

export async function quitApp(): Promise<void> {
  try {
    await invoke("quit_app");
  } catch {
    /* 浏览器调试无进程可退 */
  }
}

/** 开机自启（第三阶段：Rust 核心管注册表 Run 键）。 */
export async function autostartStatus(): Promise<boolean> {
  return await invoke<boolean>("autostart_status");
}

export async function autostartSet(on: boolean): Promise<boolean> {
  return await invoke<boolean>("autostart_set", { on });
}
